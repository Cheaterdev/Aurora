//! Automation rules, saved through the rule view and acted on by the workflow
//! engine: the condition grammar, saving rules, firing, exactly-once delivery,
//! loop prevention, the policies a rule is held to, the log, replay and backups.

use rusqlite::{Connection, Transaction};
use serde_json::{Value, json};

use crate::auth::{Principal, Role, Scope};
use crate::automations::{self, Limits, NewRule, RulePatch, Trigger};
use crate::events::{self, Event, EventFilter};
use crate::invariants;
use crate::links::LinkKind;
use crate::migrations::MIGRATIONS;
use crate::projects::Rejection;
use crate::replay;
use crate::runs;
use crate::snapshot;
use crate::tests_support::issues::{self, IssuePatch, MoveTarget, NewIssue};
use crate::tests_support::{links, projects, test_actor};
use crate::workflow_engine::{self as engine, NodeStarter, StartNode};
use crate::workflows::rule_view as rules;
use crate::{OpenOptions, Store, StoreError};

fn owner() -> Principal {
    Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

fn member() -> Principal {
    Principal {
        user_id: 2,
        role: Role::Member,
        scope: Scope::Write,
    }
}

fn bot() -> Principal {
    Principal {
        user_id: 3,
        role: Role::Agent,
        scope: Scope::Write,
    }
}

fn rejection(err: StoreError) -> Rejection {
    match err {
        StoreError::Rejected(r) => r,
        other => panic!("expected a rejection, got {other}"),
    }
}

struct World {
    store: Store,
    dir: tempfile::TempDir,
    todo: i64,
    progress: i64,
    done: i64,
    label: i64,
    other_label: i64,
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let ids = store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                     (1, 'owner', 'human', 'owner'),
                     (2, 'member', 'human', 'member'),
                     (3, 'bot', 'agent', 'agent');",
            )?;
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_issue_type(tx, 1, "TRK", "Task")?;
            let label = crate::projects::create_label(tx, 1, &owner(), "TRK", "urgent", "#ff0000")?;
            let other = crate::projects::create_label(tx, 1, &owner(), "TRK", "seen", "#00ff00")?;
            let col = |name: &str| -> Result<i64, StoreError> {
                Ok(
                    tx.query_row("SELECT id FROM \"column\" WHERE name = ?1", [name], |r| {
                        r.get(0)
                    })?,
                )
            };
            engine::register_consumer(tx, 2)?;
            Ok((
                col("Todo")?,
                col("In Progress")?,
                col("Done")?,
                label.id,
                other.id,
            ))
        })
        .await
        .unwrap();
    World {
        dir,
        store,
        todo: ids.0,
        progress: ids.1,
        done: ids.2,
        label: ids.3,
        other_label: ids.4,
    }
}

fn rule(name: &str, trigger: &str, condition: Value, actions: Vec<Value>) -> NewRule {
    NewRule {
        name: name.into(),
        trigger: Trigger {
            event: trigger.into(),
        },
        condition: Some(condition),
        actions,
        enabled: None,
    }
}

async fn add_rule(w: &World, new: NewRule) -> automations::Rule {
    w.store
        .write(move |tx| rules::create_rule(tx, 10, &member(), "TRK", new))
        .await
        .unwrap()
}

async fn add_rule_err(w: &World, new: NewRule) -> Rejection {
    rejection(
        w.store
            .write(move |tx| rules::create_rule(tx, 10, &member(), "TRK", new))
            .await
            .unwrap_err(),
    )
}

async fn new_issue(w: &World, title: &str) -> i64 {
    let title = title.to_string();
    w.store
        .write(move |tx| {
            issues::create_issue(
                tx,
                20,
                "TRK",
                NewIssue {
                    title,
                    ..NewIssue::default()
                },
            )
            .map(|d| d.issue.number)
        })
        .await
        .unwrap()
}

async fn move_to(w: &World, number: i64, column: i64) {
    w.store
        .write(move |tx| {
            issues::move_issue(
                tx,
                30,
                "TRK",
                number,
                MoveTarget {
                    column_id: column,
                    ..MoveTarget::default()
                },
            )
        })
        .await
        .unwrap();
}

/// A server that runs no agents: `start_agent` is refused.
struct NoAgents;

impl NodeStarter for NoAgents {
    fn start_node(
        &self,
        _tx: &Transaction<'_>,
        _now: i64,
        _request: &StartNode<'_>,
    ) -> Result<runs::Created, StoreError> {
        Err(crate::projects::conflict("this server cannot start agents"))
    }
}

/// One transaction of the engine. Rules are action blocks, so they act with the
/// agent steps off.
fn step(
    tx: &Transaction<'_>,
    now: i64,
    limits: Limits,
    starter: &dyn NodeStarter,
) -> Result<engine::Step, StoreError> {
    let settings = engine::Settings {
        agent_steps: false,
        rule_limits: limits,
    };
    engine::step_with(tx, now, settings, starter)
}

/// Runs the engine until it has nothing more to do.
async fn pump(w: &World, limits: Limits, now: i64) -> usize {
    let mut handled = 0;
    loop {
        let more = w
            .store
            .write(move |tx| step(tx, now, limits, &NoAgents))
            .await
            .unwrap()
            .more;
        if !more {
            return handled;
        }
        handled += 1;
        assert!(handled < 200, "the engine does not settle");
    }
}

async fn engine_cursor(w: &World) -> events::Cursor {
    w.store
        .read(|c| events::get_cursor(c, engine::CONSUMER))
        .await
        .unwrap()
}

async fn firings(w: &World) -> Vec<automations::Firing> {
    let mut list = w
        .store
        .read(|c| automations::list_firings(c, "TRK", None, None, Some(200)))
        .await
        .unwrap();
    list.reverse();
    list
}

async fn comments_of(w: &World, number: i64) -> Vec<String> {
    w.store
        .read(move |c| {
            let mut stmt = c.prepare(
                "SELECT c.body FROM comment c JOIN issue i ON i.id = c.issue_id
                 WHERE i.number = ?1 ORDER BY c.id",
            )?;
            Ok(stmt
                .query_map([number], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .unwrap()
}

async fn issue_of(w: &World, number: i64) -> crate::issues::IssueDetail {
    w.store
        .read(move |c| crate::issues::get_issue(c, "TRK", number))
        .await
        .unwrap()
}

async fn all_events(store: &Store) -> Vec<Event> {
    store
        .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
}

async fn checks_green(store: &Store) {
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
    let log = all_events(store).await;
    let from_log = replay::replay(&log).unwrap();
    let from_tables = store.read(replay::table_snapshot).await.unwrap();
    assert_eq!(replay::diff(&from_log, &from_tables), Vec::<String>::new());
}

mod part2;
mod part3;

// ---- the grammar ----

#[tokio::test]
async fn a_condition_that_breaks_the_grammar_is_refused_with_a_reason() {
    let w = world().await;
    let comment = json!({"kind": "comment", "text": "hi"});
    let bad = |condition: Value| {
        add_rule_err(
            &w,
            rule("r", "issue.moved", condition, vec![comment.clone()]),
        )
    };
    let cases = [
        (
            json!({"field": "nope", "op": "eq", "value": 1}),
            "unknown field",
        ),
        (
            json!({"field": "column_id", "op": "like", "value": 1}),
            "\"op\"",
        ),
        (json!({"field": "column_id", "op": "eq"}), "\"value\""),
        (
            json!({"field": "column_id", "op": "in", "value": 3}),
            "\"in\" takes a list",
        ),
        (
            json!({"field": "column_id", "op": "in", "value": (0..21).collect::<Vec<_>>()}),
            "at most 20",
        ),
        (
            json!({"field": "column_id", "op": "eq", "value": [1]}),
            "number, text",
        ),
        (json!({"all": [], "any": []}), "only key"),
        (json!({"all": 3}), "list of conditions"),
        (json!({"colour": "red"}), "unknown key"),
        (json!("text"), "an object"),
        (
            json!({"field": "payload.a.b.c.d.e.f", "op": "eq", "value": 1}),
            "bad payload path",
        ),
    ];
    for (condition, expected) in cases {
        let Rejection::Invalid(why) = bad(condition.clone()).await else {
            panic!("{condition} should be invalid");
        };
        assert!(why.contains(expected), "{condition}: {why}");
    }
    // Depth and size are capped.
    let mut deep = json!({"field": "column_id", "op": "eq", "value": 1});
    for _ in 0..4 {
        deep = json!({"not": deep});
    }
    let Rejection::Invalid(why) = bad(deep).await else {
        panic!("too deep");
    };
    assert!(why.contains("deeper"), "{why}");
    let leaf = json!({"field": "column_id", "op": "eq", "value": 1});
    let wide =
        json!({"all": (0..4).map(|_| json!({"any": vec![leaf.clone(); 8]})).collect::<Vec<_>>()});
    let Rejection::Invalid(why) = bad(wide).await else {
        panic!("too wide");
    };
    assert!(why.contains("more than"), "{why}");
}

// ---- saving ----

#[tokio::test]
async fn saving_checks_the_trigger_the_actions_and_the_project() {
    let w = world().await;
    let comment = json!({"kind": "comment", "text": "hi"});
    let case =
        |name: &str, trigger: &str, actions: Vec<Value>| rule(name, trigger, json!({}), actions);
    let invalid = |r: Rejection| match r {
        Rejection::Invalid(why) => why,
        other => panic!("expected invalid, got {other:?}"),
    };
    assert!(
        invalid(add_rule_err(&w, case("a", "run.created", vec![comment.clone()])).await)
            .contains("cannot trigger on")
    );
    assert!(
        invalid(add_rule_err(&w, case("a", "automation.fired", vec![comment.clone()])).await)
            .contains("cannot trigger on")
    );
    assert!(invalid(add_rule_err(&w, case("a", "issue.created", vec![])).await).contains("1 to 5"));
    assert!(
        invalid(add_rule_err(&w, case("a", "issue.created", vec![comment.clone(); 6])).await)
            .contains("1 to 5")
    );
    assert!(
        invalid(add_rule_err(&w, case("", "issue.created", vec![comment.clone()])).await)
            .contains("rule name")
    );
    for (action, expected) in [
        (json!({"kind": "move", "column_id": 9999}), "not a column"),
        (
            json!({"kind": "add_label", "label_id": 9999}),
            "not a label",
        ),
        (json!({"kind": "assign", "assignee_id": 9999}), "not a user"),
        (json!({"kind": "assign"}), "needs assignee_id"),
        (json!({"kind": "comment", "text": "  "}), "comment text"),
        (json!({"kind": "shell", "command": "rm"}), "action 1"),
        (
            json!({"kind": "comment", "text": "x", "extra": 1}),
            "action 1",
        ),
    ] {
        let why = invalid(add_rule_err(&w, case("a", "issue.created", vec![action.clone()])).await);
        assert!(why.contains(expected), "{action}: {why}");
    }
    // Detected statically: no condition and an action writes the trigger kind.
    let why = invalid(
        add_rule_err(
            &w,
            case(
                "again",
                "issue.updated",
                vec![json!({"kind": "add_label", "label_id": w.label})],
            ),
        )
        .await,
    );
    assert!(why.contains("trigger itself"), "{why}");
    // With a condition it is allowed; the run-time checks catch the rest.
    add_rule(
        &w,
        rule(
            "once",
            "issue.updated",
            json!({"not": {"field": "labels", "op": "contains", "value": w.label}}),
            vec![json!({"kind": "add_label", "label_id": w.label})],
        ),
    )
    .await;
    // Names are unique within a project, ignoring case.
    let dup = add_rule_err(&w, case("ONCE", "issue.created", vec![comment.clone()])).await;
    assert!(matches!(dup, Rejection::Conflict(_)));
    // Agents may not manage rules; members and the owner may.
    let denied = w
        .store
        .write(move |tx| {
            rules::create_rule(
                tx,
                10,
                &bot(),
                "TRK",
                case("b", "issue.created", vec![comment]),
            )
        })
        .await
        .unwrap_err();
    assert!(matches!(rejection(denied), Rejection::Forbidden(_)));
    let unknown = rejection(
        w.store
            .write(|tx| {
                rules::create_rule(
                    tx,
                    10,
                    &owner(),
                    "NOPE",
                    rule(
                        "x",
                        "issue.created",
                        json!({}),
                        vec![json!({"kind": "comment", "text": "x"})],
                    ),
                )
            })
            .await
            .unwrap_err(),
    );
    assert!(matches!(unknown, Rejection::NotFound(_)));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn rules_can_be_updated_turned_off_and_deleted() {
    let w = world().await;
    let made = add_rule(
        &w,
        rule(
            "greet",
            "issue.created",
            json!({}),
            vec![json!({"kind": "comment", "text": "hello"})],
        ),
    )
    .await;
    assert!(made.enabled && made.last_firing.is_none());
    let id = made.id;
    let updated = w
        .store
        .write(move |tx| {
            rules::update_rule(
                tx,
                11,
                &member(),
                "TRK",
                id,
                RulePatch {
                    name: Some("welcome".into()),
                    actions: Some(vec![json!({"kind": "comment", "text": "welcome"})]),
                    ..RulePatch::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(updated.name, "welcome");
    assert_eq!(updated.trigger.event, "issue.created");
    let off = w
        .store
        .write(move |tx| rules::set_enabled(tx, 12, &member(), "TRK", id, false))
        .await
        .unwrap();
    assert!(!off.enabled);
    // No change, no event.
    let before = all_events(&w.store).await.len();
    w.store
        .write(move |tx| rules::set_enabled(tx, 13, &member(), "TRK", id, false))
        .await
        .unwrap();
    assert_eq!(all_events(&w.store).await.len(), before);
    let kinds: Vec<String> = all_events(&w.store)
        .await
        .into_iter()
        .map(|e| e.kind)
        .filter(|k| k.starts_with("workflow."))
        .collect();
    assert_eq!(
        kinds,
        [
            "workflow.created",
            "workflow.enabled",
            "workflow.updated",
            "workflow.disabled"
        ]
    );
    checks_green(&w.store).await;
    w.store
        .write(move |tx| rules::delete_rule(tx, 14, &member(), "TRK", id))
        .await
        .unwrap();
    let gone = w
        .store
        .read(move |c| rules::get_rule(c, "TRK", id))
        .await
        .unwrap_err();
    assert!(matches!(rejection(gone), Rejection::NotFound(_)));
    checks_green(&w.store).await;
}

// ---- firing ----

#[tokio::test]
async fn a_rule_fires_when_its_event_and_condition_match_and_logs_it() {
    let w = world().await;
    add_rule(
        &w,
        rule(
            "done-note",
            "issue.moved",
            json!({"all": [
                {"field": "to_state_type", "op": "eq", "value": "completed"},
                {"field": "from_state_type", "op": "ne", "value": "completed"},
            ]}),
            vec![json!({"kind": "comment", "text": "{issue} \"{title}\" is done, moved by {actor} ({rule})"})],
        ),
    )
    .await;
    let n = new_issue(&w, "ship it").await;
    move_to(&w, n, w.progress).await;
    pump(&w, Limits::default(), 100).await;
    assert!(comments_of(&w, n).await.is_empty(), "not completed yet");
    assert!(
        firings(&w).await.is_empty(),
        "a condition that fails logs nothing"
    );
    move_to(&w, n, w.done).await;
    pump(&w, Limits::default(), 101).await;
    assert_eq!(
        comments_of(&w, n).await,
        ["TRK-1 \"ship it\" is done, moved by test actor (done-note)"]
    );
    let log = firings(&w).await;
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].outcome, "fired");
    assert_eq!(log[0].rule_name, "done-note");
    assert_eq!(log[0].depth, 1);
    // The comment is written by the automation user.
    let author: String = w
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT u.name FROM comment c JOIN user u ON u.id = c.author_id",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(author, "automation");
    let listed = w.store.read(|c| rules::list_rules(c, "TRK")).await.unwrap();
    assert_eq!(
        listed[0].last_firing.as_ref().map(|f| f.outcome.as_str()),
        Some("fired")
    );
    checks_green(&w.store).await;
}

#[tokio::test]
async fn every_action_kind_works() {
    let w = world().await;
    let (label, other) = (w.label, w.other_label);
    add_rule(
        &w,
        rule(
            "triage",
            "issue.created",
            json!({"field": "title", "op": "contains", "value": "BUG"}),
            vec![
                json!({"kind": "add_label", "label_id": label}),
                json!({"kind": "add_label", "label_id": other}),
                json!({"kind": "remove_label", "label_id": other}),
                json!({"kind": "assign", "assignee_id": 2}),
                json!({"kind": "move", "column_id": w.progress}),
                json!({"kind": "comment", "text": "triaged"}),
            ][..5]
                .to_vec(),
        ),
    )
    .await;
    add_rule(
        &w,
        rule(
            "unassign",
            "issue.moved",
            json!({"field": "assignee_id", "op": "eq", "value": 2}),
            vec![json!({"kind": "assign", "assignee_id": null})],
        ),
    )
    .await;
    let quiet = new_issue(&w, "a feature").await;
    let bug = new_issue(&w, "a bug in login").await;
    pump(&w, Limits::default(), 100).await;
    let quiet = issue_of(&w, quiet).await;
    assert_eq!(quiet.issue.labels, Vec::<i64>::new());
    let bug = issue_of(&w, bug).await;
    assert_eq!(bug.issue.labels, vec![label]);
    assert_eq!(bug.issue.column_id, w.progress);
    // "unassign" saw the move that "triage" caused and cleared the assignee.
    assert_eq!(bug.issue.assignee_id, None);
    assert!(firings(&w).await.iter().all(|f| f.outcome == "fired"));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn handling_an_event_twice_fires_a_rule_once() {
    let w = world().await;
    add_rule(
        &w,
        rule(
            "c",
            "issue.created",
            json!({}),
            vec![json!({"kind": "comment", "text": "hi"})],
        ),
    )
    .await;
    let before = engine_cursor(&w).await.last_event_id;
    new_issue(&w, "one").await;
    pump(&w, Limits::default(), 50).await;
    // Delivered again, as after a lost acknowledgement.
    w.store
        .write(move |tx| {
            tx.execute(
                "UPDATE consumer_cursor SET last_event_id = ?1 WHERE name = ?2",
                rusqlite::params![before, engine::CONSUMER],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    pump(&w, Limits::default(), 51).await;
    assert_eq!(comments_of(&w, 1).await, ["hi"]);
    assert_eq!(firings(&w).await.len(), 1);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn an_uncommitted_firing_leaves_nothing_and_fires_once_after_a_retry() {
    let w = world().await;
    add_rule(
        &w,
        rule(
            "c",
            "issue.created",
            json!({}),
            vec![json!({"kind": "comment", "text": "hi"})],
        ),
    )
    .await;
    new_issue(&w, "one").await;
    // A step that fails rolls everything back: first the one that reads the
    // event, cursor included, then the one that acts on it.
    let fail_a_step = || {
        w.store.write(|tx| {
            step(tx, 60, Limits::default(), &NoAgents)?;
            Err::<(), _>(StoreError::Panicked)
        })
    };
    let cursor_before = engine_cursor(&w).await;
    assert!(fail_a_step().await.is_err());
    assert_eq!(engine_cursor(&w).await, cursor_before);
    w.store
        .write(|tx| step(tx, 60, Limits::default(), &NoAgents))
        .await
        .unwrap();
    assert!(fail_a_step().await.is_err());
    assert!(comments_of(&w, 1).await.is_empty());
    assert!(firings(&w).await.is_empty());
    pump(&w, Limits::default(), 61).await;
    assert_eq!(comments_of(&w, 1).await, ["hi"]);
    assert_eq!(firings(&w).await.len(), 1);
}

#[tokio::test]
async fn a_rule_that_is_off_does_not_fire_and_is_not_replayed_when_turned_on() {
    let w = world().await;
    let made = add_rule(
        &w,
        rule(
            "c",
            "issue.created",
            json!({}),
            vec![json!({"kind": "comment", "text": "hi"})],
        ),
    )
    .await;
    let id = made.id;
    w.store
        .write(move |tx| rules::set_enabled(tx, 11, &member(), "TRK", id, false))
        .await
        .unwrap();
    let first = new_issue(&w, "while off").await;
    pump(&w, Limits::default(), 100).await;
    assert!(comments_of(&w, first).await.is_empty());
    // An event that happened while it was off, still waiting for the consumer
    // when the rule is turned on, is not delivered to it.
    let second = new_issue(&w, "waiting").await;
    w.store
        .write(move |tx| rules::set_enabled(tx, 12, &member(), "TRK", id, true))
        .await
        .unwrap();
    pump(&w, Limits::default(), 101).await;
    assert!(comments_of(&w, second).await.is_empty());
    let third = new_issue(&w, "after").await;
    pump(&w, Limits::default(), 102).await;
    assert_eq!(comments_of(&w, third).await, ["hi"]);
    assert_eq!(firings(&w).await.len(), 1);
}

#[tokio::test]
async fn a_rule_made_after_an_event_does_not_see_it() {
    let w = world().await;
    new_issue(&w, "early").await;
    add_rule(
        &w,
        rule(
            "c",
            "issue.created",
            json!({}),
            vec![json!({"kind": "comment", "text": "hi"})],
        ),
    )
    .await;
    pump(&w, Limits::default(), 100).await;
    assert!(comments_of(&w, 1).await.is_empty());
}

#[tokio::test]
async fn the_consumer_skips_ahead_when_no_rule_is_on() {
    let w = world().await;
    new_issue(&w, "one").await;
    new_issue(&w, "two").await;
    assert_eq!(pump(&w, Limits::default(), 100).await, 0);
    let latest = w.store.read(events::latest_event_id).await.unwrap();
    assert_eq!(engine_cursor(&w).await.last_event_id, latest);
}

// ---- loops ----

fn ping_pong(w: &World) -> (NewRule, NewRule) {
    (
        rule(
            "to-progress",
            "issue.moved",
            json!({"field": "to_column_id", "op": "eq", "value": w.todo}),
            vec![json!({"kind": "move", "column_id": w.progress})],
        ),
        rule(
            "to-todo",
            "issue.moved",
            json!({"field": "to_column_id", "op": "eq", "value": w.progress}),
            vec![json!({"kind": "move", "column_id": w.todo})],
        ),
    )
}

#[tokio::test]
async fn a_cycle_of_two_rules_is_stopped_and_the_refusal_is_logged() {
    let w = world().await;
    let (a, b) = ping_pong(&w);
    add_rule(&w, a).await;
    add_rule(&w, b).await;
    let n = new_issue(&w, "ping").await;
    move_to(&w, n, w.todo).await;
    pump(&w, Limits::default(), 100).await;
    let log = firings(&w).await;
    let outcomes: Vec<(&str, &str)> = log
        .iter()
        .map(|f| (f.rule_name.as_str(), f.outcome.as_str()))
        .collect();
    assert_eq!(
        outcomes,
        [
            ("to-progress", "fired"),
            ("to-todo", "fired"),
            ("to-progress", "refused"),
        ]
    );
    assert!(log[2].reason.starts_with("loop:"), "{}", log[2].reason);
    assert_eq!(log.iter().map(|f| f.depth).collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(issue_of(&w, n).await.issue.column_id, w.todo);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_chain_is_cut_at_the_depth_limit() {
    let w = world().await;
    let (a, b) = ping_pong(&w);
    add_rule(&w, a).await;
    add_rule(&w, b).await;
    let n = new_issue(&w, "ping").await;
    move_to(&w, n, w.todo).await;
    let limits = Limits {
        max_depth: 1,
        per_minute: 30,
    };
    pump(&w, limits, 100).await;
    let log = firings(&w).await;
    assert_eq!(log.len(), 2);
    assert_eq!(log[0].outcome, "fired");
    assert_eq!(log[1].outcome, "refused");
    assert!(log[1].reason.contains("deep"), "{}", log[1].reason);
}

#[tokio::test]
async fn a_rule_that_fires_too_often_is_refused_with_one_warning_a_minute() {
    let w = world().await;
    add_rule(
        &w,
        rule(
            "c",
            "issue.created",
            json!({}),
            vec![json!({"kind": "comment", "text": "hi"})],
        ),
    )
    .await;
    let limits = Limits {
        max_depth: 5,
        per_minute: 2,
    };
    for n in 0..5 {
        new_issue(&w, &format!("issue {n}")).await;
    }
    pump(&w, limits, 100).await;
    let outcomes: Vec<String> = firings(&w).await.into_iter().map(|f| f.outcome).collect();
    assert_eq!(
        outcomes,
        ["fired", "fired", "refused", "refused", "refused"]
    );
    let warnings = all_events(&w.store)
        .await
        .iter()
        .filter(|e| e.kind == "automation.rate_limited")
        .count();
    assert_eq!(warnings, 1);
    // A minute later it fires again.
    new_issue(&w, "later").await;
    pump(&w, limits, 100 + 61_000).await;
    assert_eq!(firings(&w).await.last().unwrap().outcome, "fired");
    checks_green(&w.store).await;
}

// ---- policies ----

#[tokio::test]
async fn a_move_to_done_is_held_to_the_completion_policy_and_a_refusal_is_logged() {
    let w = world().await;
    w.store
        .write(|tx| {
            crate::completion::set_policy(
                tx,
                5,
                &test_actor(tx),
                "TRK",
                crate::completion::PolicyPatch {
                    require_blockers_done: Some(true),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    add_rule(
        &w,
        rule(
            "auto-done",
            "issue.moved",
            json!({"field": "to_column_id", "op": "eq", "value": w.progress}),
            vec![
                json!({"kind": "add_label", "label_id": w.label}),
                json!({"kind": "move", "column_id": w.done}),
            ],
        ),
    )
    .await;
    let blocker = new_issue(&w, "blocker").await;
    let blocked = new_issue(&w, "blocked").await;
    w.store
        .write(move |tx| {
            links::add_link(tx, 25, "TRK", blocker, blocked, LinkKind::Blocks).map(|_| ())
        })
        .await
        .unwrap();
    move_to(&w, blocked, w.progress).await;
    pump(&w, Limits::default(), 100).await;
    let log = firings(&w).await;
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].outcome, "refused");
    assert!(
        log[0].reason.contains("completion refused"),
        "{}",
        log[0].reason
    );
    // The label of the first action was rolled back with the rest.
    let after = issue_of(&w, blocked).await;
    assert_eq!(after.issue.column_id, w.progress);
    assert!(after.issue.labels.is_empty());
    // Once the blocker is done the same rule goes through.
    move_to(&w, blocker, w.done).await;
    let other = new_issue(&w, "free").await;
    move_to(&w, other, w.progress).await;
    pump(&w, Limits::default(), 101).await;
    assert_eq!(issue_of(&w, other).await.issue.column_id, w.done);
    assert_eq!(firings(&w).await.last().unwrap().outcome, "fired");
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_rule_whose_target_is_gone_fails_without_stopping_the_consumer() {
    let w = world().await;
    let extra = w
        .store
        .write(|tx| {
            projects::create_column(tx, 3, "TRK", "Review", crate::projects::StateType::Started)
        })
        .await
        .unwrap();
    add_rule(
        &w,
        rule(
            "to-review",
            "issue.created",
            json!({}),
            vec![json!({"kind": "move", "column_id": extra.id})],
        ),
    )
    .await;
    w.store
        .write(move |tx| projects::delete_column(tx, 4, "TRK", extra.id))
        .await
        .unwrap();
    new_issue(&w, "one").await;
    new_issue(&w, "two").await;
    pump(&w, Limits::default(), 100).await;
    let log = firings(&w).await;
    assert_eq!(log.len(), 2);
    assert!(
        log.iter()
            .all(|f| f.outcome == "failed" && !f.reason.is_empty())
    );
    checks_green(&w.store).await;
}

#[tokio::test]
async fn an_issue_change_by_a_person_after_the_move_is_not_undone_by_a_stale_rule() {
    // The condition looks at the issue as it is now, not as it was.
    let w = world().await;
    add_rule(
        &w,
        rule(
            "only-todo",
            "issue.updated",
            json!({"field": "column_id", "op": "eq", "value": w.todo}),
            vec![json!({"kind": "comment", "text": "still in todo"})],
        ),
    )
    .await;
    let n = new_issue(&w, "one").await;
    w.store
        .write(move |tx| {
            issues::update_issue(
                tx,
                40,
                "TRK",
                n,
                IssuePatch {
                    title: Some("renamed".into()),
                    ..IssuePatch::default()
                },
            )
        })
        .await
        .unwrap();
    move_to(&w, n, w.progress).await;
    pump(&w, Limits::default(), 100).await;
    assert!(comments_of(&w, n).await.is_empty());
}

// ---- the log, replay, backups, migration ----

#[tokio::test]
async fn the_firing_log_survives_the_rule_and_the_backup_counts_the_tables() {
    let w = world().await;
    let made = add_rule(
        &w,
        rule(
            "c",
            "issue.created",
            json!({}),
            vec![json!({"kind": "comment", "text": "hi"})],
        ),
    )
    .await;
    new_issue(&w, "one").await;
    pump(&w, Limits::default(), 100).await;
    let id = made.id;
    w.store
        .write(move |tx| rules::delete_rule(tx, 101, &owner(), "TRK", id))
        .await
        .unwrap();
    let log = firings(&w).await;
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].rule_name, "c");
    let only = w
        .store
        .read(move |c| automations::list_firings(c, "TRK", Some(id), None, None))
        .await
        .unwrap();
    assert_eq!(only.len(), 1);
    checks_green(&w.store).await;
    let backups = w.dir.path().join("backups");
    let (_, manifest) = snapshot::take(&w.dir.path().join("test.db"), &backups).unwrap();
    assert_eq!(manifest.tables["automation_firing"], 1);
    assert_eq!(manifest.tables["workflow_rule"], 0);
    // What a firing wrote is recorded, against the loops.
    assert!(manifest.tables["workflow_firing_event"] >= 1);
    // The audit events are not on the list of what retention may remove.
    for kind in ["automation.fired", "automation.refused", "workflow.created"] {
        assert!(!crate::retention::PRUNABLE_KINDS.contains(&kind));
    }
}

#[tokio::test]
async fn migration_on_a_populated_database_adds_the_tables_and_changes_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..28]).unwrap();
    assert_eq!(old.schema_version(), 28);
    old.close().await;
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO user (id, name, kind, role) VALUES (1, 'Owner', 'human', 'owner');
         INSERT INTO project (id, key, name, created, next_issue_number) VALUES (1, 'AA', 'First', 10, 2);
         INSERT INTO \"column\" (id, project_id, name, state_type, position)
             VALUES (1, 1, 'Todo', 'unstarted', 0);
         INSERT INTO issue_type (id, project_id, name) VALUES (1, 1, 'Task');
         INSERT INTO issue (id, project_id, number, type_id, column_id, title, position, created, updated)
             VALUES (1, 1, 1, 1, 1, 'one', 1.0, 1, 1);",
    )
    .unwrap();
    drop(raw);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    let count: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT (SELECT COUNT(*) FROM automation) + (SELECT COUNT(*) FROM automation_firing)
                      + (SELECT COUNT(*) FROM automation_origin)",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(count, 0);
    let rules = store.read(|c| rules::list_rules(c, "AA")).await.unwrap();
    assert!(rules.is_empty());
    store.close().await;
}
