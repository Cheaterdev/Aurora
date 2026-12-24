//! A rule and the workflow made of it leave the board, the runs and the log of
//! firings the same.

use serde_json::{Value, json};

use super::*;
use crate::automations::{self, Limits, NewRule, RunStarter, StartAgent};
use crate::initiatives::{self, InitiativeStatus, NewInitiative};
use crate::issues::IssuePatch;
use crate::links::LinkKind;
use crate::runs::{Outcome, RunStatus};

struct RuleStarter;

impl RunStarter for RuleStarter {
    fn start(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        request: &StartAgent<'_>,
    ) -> Result<runs::Created, StoreError> {
        Starter
            .start_node(
                tx,
                now,
                &StartNode {
                    agent_id: request.agent_id,
                    project: request.project,
                    number: request.number,
                    trigger_event_id: Some(request.trigger_event_id),
                    actor: Some(request.actor),
                    context_name: request.context_name,
                    mark: engine::Mark {
                        workflow_id: 0,
                        version: 0,
                        node: None,
                        link: "",
                        round: 0,
                        message: "",
                        plan_version: None,
                        batch: None,
                    },
                },
            )
            .and_then(|created| {
                tx.execute(
                    "UPDATE run SET workflow_id = NULL, workflow_link = NULL WHERE id = ?1",
                    [created.run.id],
                )?;
                Ok(created)
            })
    }
}

type Op = fn(&Transaction<'_>) -> Result<(), StoreError>;

fn column(tx: &Transaction<'_>, state: &str) -> Result<i64, StoreError> {
    Ok(tx.query_row(
        "SELECT id FROM \"column\" WHERE state_type = ?1 ORDER BY position LIMIT 1",
        [state],
        |r| r.get(0),
    )?)
}

fn patch(tx: &Transaction<'_>, number: i64, patch: IssuePatch) -> Result<(), StoreError> {
    crate::issues::update_issue(tx, 50, &owner(), "TRK", number, patch)?;
    Ok(())
}

fn retitle_one(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let title = Some("two".into());
    patch(
        tx,
        1,
        IssuePatch {
            title,
            ..Default::default()
        },
    )
}

fn retitle_again(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let title = Some("three".into());
    patch(
        tx,
        1,
        IssuePatch {
            title,
            ..Default::default()
        },
    )
}

fn new_card(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let new = NewIssue {
        title: "new".into(),
        ..NewIssue::default()
    };
    crate::issues::create_issue(tx, 50, &owner(), "TRK", new)?;
    Ok(())
}

fn move_to(tx: &Transaction<'_>, state: &str) -> Result<(), StoreError> {
    let target = MoveTarget {
        column_id: column(tx, state)?,
        ..Default::default()
    };
    crate::issues::move_issue(tx, 50, &owner(), "TRK", 1, target)?;
    Ok(())
}

fn begin(tx: &Transaction<'_>) -> Result<(), StoreError> {
    move_to(tx, "started")
}

fn finish(tx: &Transaction<'_>) -> Result<(), StoreError> {
    move_to(tx, "completed")
}

fn remark(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let new = crate::comments::NewComment {
        body: "hello".into(),
        parent: None,
    };
    crate::comments::add_comment(tx, 50, &owner(), "TRK", 1, new)?;
    Ok(())
}

fn archive(tx: &Transaction<'_>) -> Result<(), StoreError> {
    crate::issues::archive_issue(tx, 50, &owner(), "TRK", 1)?;
    Ok(())
}

fn unarchive(tx: &Transaction<'_>) -> Result<(), StoreError> {
    crate::issues::unarchive_issue(tx, 50, &owner(), "TRK", 1)?;
    Ok(())
}

fn link_cards(tx: &Transaction<'_>) -> Result<(), StoreError> {
    crate::links::add_link(tx, 50, &owner(), "TRK", 1, 2, LinkKind::Blocks)?;
    Ok(())
}

fn unlink_cards(tx: &Transaction<'_>) -> Result<(), StoreError> {
    crate::links::remove_link(tx, 50, &owner(), "TRK", 1)?;
    Ok(())
}

fn end_run(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let id: i64 = tx.query_row(
        "SELECT MIN(id) FROM run WHERE status NOT IN ('succeeded', 'failed')",
        [],
        |r| r.get(0),
    )?;
    let outcome = Outcome::new(RunStatus::Succeeded);
    runs::finish_run(tx, 50, None, id, outcome)?;
    Ok(())
}

fn complete_initiative(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let new = NewInitiative {
        name: "Big".into(),
        description: None,
        status: Some(InitiativeStatus::Completed),
        target_date: None,
    };
    initiatives::create_initiative(tx, 50, &owner(), "TRK", new)?;
    Ok(())
}

/// Both changes are waiting when the rules or the engine look.
fn retitle_twice(tx: &Transaction<'_>) -> Result<(), StoreError> {
    retitle_one(tx)?;
    retitle_again(tx)
}

fn retitle_and_remark(tx: &Transaction<'_>) -> Result<(), StoreError> {
    retitle_one(tx)?;
    remark(tx)
}

fn hit_limit(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let id: i64 = tx.query_row("SELECT MIN(id) FROM run", [], |r| r.get(0))?;
    let mut outcome = Outcome::new(RunStatus::Canceled);
    outcome.limit_hit = Some(runs::LimitHit { reset_at: None });
    runs::finish_run(tx, 50, None, id, outcome)?;
    Ok(())
}

fn ask_removal(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let (project, issue) = tx.query_row(
        "SELECT project_id, id FROM issue WHERE number = 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    crate::removal::ask(tx, 50, &owner(), project, issue, "not needed")
}

/// What the runner does with the events after `after`: starts the runs that
/// assignments and mentions ask for.
fn start_asked(tx: &Transaction<'_>, after: i64) -> Result<(), StoreError> {
    for event in crate::events::read_events(tx, after, None, &Default::default())? {
        for trigger in crate::agents::triggers_for_event(tx, &event)? {
            let (_, number) = trigger.issue.rsplit_once('-').unwrap();
            runs::create_run(
                tx,
                60,
                trigger.actor,
                runs::NewRun {
                    agent_id: trigger.agent_id,
                    project: trigger.project,
                    number: number.parse().unwrap(),
                    reason: runs::RunReason::Manual,
                    trigger_event_id: Some(trigger.event_id),
                    message: Some("go".into()),
                    template_source: None,
                    template_id: None,
                    edited: false,
                    boot_id: "boot".into(),
                    failed: None,
                    worktree_root: None,
                    base_branch: None,
                    comment_id: trigger.comment_id,
                    limits: None,
                },
            )?;
        }
    }
    Ok(())
}

/// What is compared: everything a rule can change, and what its log says.
const SEEN: &[&str] = &[
    "SELECT number || '|' || title || '|' || column_id || '|' || COALESCE(assignee_id, '-') || '|'
         || archived || '|' || COALESCE(initiative_id, '-') FROM issue ORDER BY number",
    "SELECT i.number || '|' || l.label_id FROM issue_label l JOIN issue i ON i.id = l.issue_id
     ORDER BY 1",
    "SELECT i.number || '|' || c.author_id || '|' || c.body FROM comment c
     JOIN issue i ON i.id = c.issue_id ORDER BY c.id",
    "SELECT i.number || '|' || r.agent_id || '|' || r.status FROM run r
     JOIN issue i ON i.id = r.issue_id ORDER BY r.id",
];

/// The rules' firing log, which the workflows go on writing.
const FIRING_LOG: &str = "SELECT f.rule_id || '|' || f.rule_name || '|' || e.kind || '|'
         || f.depth || '|' || f.actions_json || '|' || f.reason || '|' || f.outcome
     FROM automation_firing f JOIN event e ON e.id = f.event_id ORDER BY f.id";

/// The places of the depth and the reason in a row of [`FIRING_LOG`].
const DEPTH: usize = 3;
const REASON: usize = 5;

fn without(seen: &[Vec<String>], field: usize) -> Vec<Vec<String>> {
    let mut seen = seen.to_vec();
    for row in &mut seen[5] {
        let mut fields: Vec<&str> = row.split('|').collect();
        fields.remove(field);
        *row = fields.join("|");
    }
    seen
}

/// Runs `ops` with `rules` acting as rules, or as the workflows made of them.
async fn play(rules: &[Value], ops: &[Op], limits: Limits, converted: bool) -> Vec<Vec<String>> {
    let (_dir, store) = world(0).await;
    more_agents(&store).await;
    run_engine(&store, 10).await;
    let rules = rules.to_vec();
    store
        .write(move |tx| {
            workflows::set_enabled(tx, 20, &owner(), "TRK", "build", false)?;
            tx.execute(
                "INSERT INTO label (project_id, name, color)
                 SELECT id, 'seen', '#000000' FROM project",
                [],
            )?;
            new_card(tx)?;
            automations::register_consumer(tx, 21)?;
            for rule in rules {
                let started = column(tx, "started")?;
                let todo = column(tx, "unstarted")?;
                let text = rule
                    .to_string()
                    .replace("\"$started\"", &started.to_string())
                    .replace("\"$todo\"", &todo.to_string());
                let new: NewRule = serde_json::from_str(&text)?;
                let made = automations::create_rule(tx, 22, &owner(), "TRK", new)?;
                if converted {
                    workflows::convert_rule(tx, 23, "TRK", made.id)?;
                    tx.execute("UPDATE automation SET enabled = 0 WHERE id = ?1", [made.id])?;
                }
            }
            Ok(())
        })
        .await
        .unwrap();
    for (at, op) in (1_i64..).zip(ops.iter().copied()) {
        let before = store.read(crate::events::latest_event_id).await.unwrap();
        store.write(op).await.unwrap();
        let now = 100 + at;
        if converted {
            let settings = engine::Settings {
                agent_steps: false,
                rule_limits: limits,
            };
            while store
                .write(move |tx| engine::step_with(tx, now, settings, &Starter))
                .await
                .unwrap()
                .more
            {}
        } else {
            while store
                .write(move |tx| automations::step_with(tx, now, limits, &RuleStarter))
                .await
                .unwrap()
                .0
            {}
        }
        store
            .write(move |tx| start_asked(tx, before))
            .await
            .unwrap();
    }
    let log = if converted {
        "SELECT workflow_name || '|' || state FROM workflow_firing ORDER BY 1"
    } else {
        "SELECT rule_name || '|' || outcome FROM automation_firing ORDER BY 1"
    };
    let seen = store
        .read(move |c| {
            SEEN.iter()
                .chain([&log, &FIRING_LOG])
                .map(|sql| {
                    let mut stmt = c.prepare(sql)?;
                    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                    Ok(rows.collect::<Result<Vec<_>, _>>()?)
                })
                .collect::<Result<Vec<_>, StoreError>>()
        })
        .await
        .unwrap();
    if converted {
        let events = store
            .read(|c| crate::events::read_events(c, 0, None, &Default::default()))
            .await
            .unwrap();
        let from_log = crate::replay::replay(&events).unwrap();
        let from_tables = store.read(crate::replay::table_snapshot).await.unwrap();
        // The set-up writes some rows without events.
        let ours: Vec<String> = crate::replay::diff(&from_log, &from_tables)
            .into_iter()
            .filter(|d| d.starts_with("workflow"))
            .collect();
        assert_eq!(ours, Vec::<String>::new());
    }
    seen
}

/// Plays both ways and returns the log, after asserting they agree and that the
/// log is `want` (`name|outcome`, sorted).
async fn same_with(rules: Value, ops: &[Op], limits: Limits, want: &[&str]) {
    let rules = rules.as_array().unwrap().clone();
    let as_rules = play(&rules, ops, limits, false).await;
    let as_workflows = play(&rules, ops, limits, true).await;
    assert_eq!(as_rules, as_workflows);
    assert_eq!(as_rules[4], want);
}

async fn same(rules: Value, ops: &[Op], want: &[&str]) {
    same_with(rules, ops, Limits::default(), want).await;
}

fn rule(name: &str, on: &str, condition: Value, actions: Value) -> Value {
    json!({"name": name, "trigger": on, "condition": condition, "actions": actions})
}

fn say(text: &str) -> Value {
    json!({"kind": "comment", "text": text})
}

fn say_only(text: &str) -> Value {
    json!([say(text)])
}

fn start(agent: &str) -> Value {
    json!({"kind": "start_agent", "agent": agent})
}

fn by_person() -> Value {
    json!({"field": "actor_id", "op": "eq", "value": 1})
}

#[tokio::test]
async fn every_board_action_of_a_rule_does_the_same() {
    let all = json!([
        {"kind": "add_label", "label_id": 1},
        {"kind": "assign", "assignee_id": 1},
        {"kind": "move", "column_id": "$started"},
        say("{rule}: {issue} {title} by {actor}"),
        {"kind": "remove_label", "label_id": 1},
    ]);
    same(
        json!([rule("all", "issue.updated", by_person(), all)]),
        &[retitle_one],
        &["all|fired"],
    )
    .await;
}

#[tokio::test]
async fn each_card_event_sets_off_the_same() {
    let rules: Vec<Value> = [
        "issue.created",
        "issue.updated",
        "issue.moved",
        "issue.archived",
        "issue.unarchived",
        "comment.created",
        "link.added",
        "link.removed",
    ]
    .iter()
    .map(|on| rule(on, on, by_person(), json!([say("{rule}")])))
    .collect();
    let ops: [Op; 8] = [
        new_card,
        begin,
        retitle_one,
        remark,
        link_cards,
        unlink_cards,
        archive,
        unarchive,
    ];
    let both = play(&rules, &ops, Limits::default(), false).await;
    assert_eq!(both, play(&rules, &ops, Limits::default(), true).await);
    // Every rule fired.
    assert_eq!(both[4].len(), rules.len(), "{:?}", both[4]);
    assert!(
        both[4].iter().all(|f| f.ends_with("|fired")),
        "{:?}",
        both[4]
    );
}

#[tokio::test]
async fn rules_on_one_event_all_fire_whatever_the_first_changed() {
    let in_todo = json!({"field": "state_type", "op": "eq", "value": "unstarted"});
    let state: Value = in_todo;
    same(
        json!([
            rule(
                "move",
                "issue.updated",
                by_person(),
                json!([{"kind": "move", "column_id": "$started"}])
            ),
            rule(
                "assign",
                "issue.updated",
                by_person(),
                json!([{"kind": "assign", "assignee_id": 1}])
            ),
            rule(
                "note",
                "issue.updated",
                json!({"all": [by_person(), {"not": state}]}),
                json!([say("still")])
            ),
        ]),
        &[retitle_one],
        &["assign|fired", "move|fired", "note|fired"],
    )
    .await;
}

#[tokio::test]
async fn a_rule_on_a_closed_card_still_acts() {
    let to_done = json!({"field": "to_state_type", "op": "eq", "value": "completed"});
    same(
        json!([rule("closed", "issue.moved", to_done, json!([say("done")]))]),
        &[finish],
        &["closed|fired"],
    )
    .await;
}

#[tokio::test]
async fn a_rule_does_not_fire_on_what_it_caused_and_chains_end_alike() {
    let title = json!({"field": "title", "op": "contains", "value": "o"});
    same(
        json!([rule("echo", "comment.created", title, json!([say("echo")]))]),
        &[remark],
        &["echo|fired", "echo|refused"],
    )
    .await;
    let labelled = json!({"field": "labels", "op": "contains", "value": 1});
    same_with(
        json!([
            rule(
                "tag",
                "issue.updated",
                by_person(),
                json!([{"kind": "add_label", "label_id": 1}])
            ),
            rule("note", "issue.updated", labelled, json!([say("tagged")])),
        ]),
        &[retitle_one],
        Limits {
            max_depth: 1,
            ..Limits::default()
        },
        &["note|refused", "tag|fired"],
    )
    .await;
}

#[tokio::test]
async fn the_rate_limit_and_a_person_s_burst_of_changes_act_alike() {
    same_with(
        json!([rule(
            "note",
            "issue.updated",
            by_person(),
            json!([say("seen")])
        )]),
        &[retitle_one, retitle_again],
        Limits {
            per_minute: 1,
            ..Limits::default()
        },
        &["note|fired", "note|refused"],
    )
    .await;
    let many: Vec<Op> = [retitle_one as Op, retitle_again].repeat(8);
    let rules = [rule(
        "note",
        "issue.updated",
        by_person(),
        json!([say("seen")]),
    )];
    let as_rules = play(&rules, &many, Limits::default(), false).await;
    assert_eq!(as_rules, play(&rules, &many, Limits::default(), true).await);
    assert_eq!(as_rules[2].len(), 16);
}

#[tokio::test]
async fn a_refused_action_leaves_nothing_and_says_nothing_alike() {
    // A second agent cannot start while the first has its run. The workflow
    // says so in other words.
    let two = [rule(
        "two",
        "issue.updated",
        by_person(),
        json!([say("go"), start("bot"), start("helper")]),
    )];
    let as_rules = play(&two, &[retitle_one], Limits::default(), false).await;
    let as_workflows = play(&two, &[retitle_one], Limits::default(), true).await;
    assert_eq!(without(&as_rules, REASON), without(&as_workflows, REASON));
    assert_eq!(as_rules[4], ["two|refused"]);
    same(
        json!([
            rule("first", "issue.updated", by_person(), json!([start("bot")])),
            rule(
                "busy",
                "issue.updated",
                by_person(),
                json!([say("go"), start("helper")])
            ),
        ]),
        &[retitle_one],
        &["busy|refused", "first|fired"],
    )
    .await;
}

#[tokio::test]
async fn starting_agents_and_answering_their_runs_do_the_same() {
    let done = json!({"field": "run_outcome", "op": "eq", "value": "succeeded"});
    same(
        json!([
            rule(
                "go",
                "issue.updated",
                by_person(),
                json!([start("bot"), say("sent"), start("BOT")])
            ),
            rule(
                "also",
                "issue.updated",
                by_person(),
                json!([say("too"), start("bot")])
            ),
            rule(
                "next",
                "run.finished",
                done,
                json!([say("after"), start("helper")])
            ),
        ]),
        // The second end of a run finds `next` in its chain.
        &[retitle_one, end_run, end_run],
        &["also|fired", "go|fired", "next|fired", "next|refused"],
    )
    .await;
}

#[tokio::test]
async fn with_events_waiting_each_is_judged_after_the_one_before_has_acted() {
    let started = json!({"field": "state_type", "op": "eq", "value": "started"});
    // The first firing makes the condition false for the second event.
    same(
        json!([rule(
            "take",
            "issue.updated",
            json!({"all": [by_person(), {"not": started}]}),
            json!([{"kind": "move", "column_id": "$started"}, say("taken")])
        )]),
        &[retitle_twice],
        &["take|fired"],
    )
    .await;
    // And here true.
    let labelled = json!({"field": "labels", "op": "contains", "value": 1});
    same(
        json!([
            rule(
                "tag",
                "issue.updated",
                by_person(),
                json!([{"kind": "add_label", "label_id": 1}])
            ),
            rule("note", "comment.created", labelled, say_only("tagged")),
        ]),
        &[retitle_and_remark],
        // `note` also hears its own comment.
        &["note|fired", "note|refused", "tag|fired"],
    )
    .await;
}

#[tokio::test]
async fn a_run_that_hit_its_limit_and_a_removal_request_set_off_the_same() {
    same(
        json!([
            rule("go", "issue.updated", by_person(), json!([start("bot")])),
            rule(
                "limit",
                "run.limit_hit",
                json!({}),
                say_only("out of quota")
            ),
        ]),
        &[retitle_one, hit_limit],
        &["go|fired", "limit|fired"],
    )
    .await;
    same(
        json!([rule(
            "asked",
            "issue.removal_requested",
            by_person(),
            json!([say("why?"), {"kind": "add_label", "label_id": 1}])
        )]),
        &[ask_removal],
        &["asked|fired"],
    )
    .await;
}

#[tokio::test]
async fn an_agent_woken_by_assignment_or_mention_starts_the_same() {
    let after = || {
        let done = json!({"field": "run_outcome", "op": "eq", "value": "succeeded"});
        rule("after", "run.finished", done, say_only("after"))
    };
    for wake in [
        json!({"kind": "assign", "assignee_id": 3}),
        say("@helper look"),
    ] {
        let rules = [
            rule("wake", "issue.updated", by_person(), json!([wake])),
            after(),
        ];
        let ops: [Op; 2] = [retitle_one, end_run];
        let as_rules = play(&rules, &ops, Limits::default(), false).await;
        let as_workflows = play(&rules, &ops, Limits::default(), true).await;
        // The workflows count the woken run as one step of the chain, which a
        // rule does not: the logged depth differs.
        assert_eq!(without(&as_rules, DEPTH), without(&as_workflows, DEPTH));
        assert_eq!(as_rules[3].len(), 1, "{:?}", as_rules[3]);
        assert_eq!(as_rules[4], ["after|fired", "wake|fired"]);
    }
}

#[tokio::test]
async fn a_paused_workflow_holds_up_nothing() {
    let (_dir, store) = world(0).await;
    store
        .write(|tx| {
            workflows::set_enabled(tx, 20, &owner(), "TRK", "build", false)?;
            for name in ["held", "free"] {
                let new: NewRule = serde_json::from_value(rule(
                    name,
                    "issue.updated",
                    by_person(),
                    say_only(name),
                ))?;
                let made = automations::create_rule(tx, 22, &owner(), "TRK", new)?;
                workflows::convert_rule(tx, 23, "TRK", made.id)?;
            }
            let why = serde_json::from_value(json!({"reason": "wait"}))?;
            workflows::pause(tx, 24, &owner(), "TRK", "held", why)?;
            retitle_twice(tx)
        })
        .await
        .unwrap();
    run_engine(&store, 100).await;
    let said = "SELECT COUNT(*) FROM comment WHERE body = 'free'";
    assert_eq!(number(&store, said).await, 2);
    let waiting = "SELECT COUNT(*) FROM workflow_firing
                   WHERE workflow_name = 'held' AND state = 'pending'";
    assert_eq!(number(&store, waiting).await, 1);
}

#[tokio::test]
async fn a_completed_initiative_does_the_same() {
    let make = json!([
        {"kind": "create_card", "title": "Test {initiative} ({rule})", "column_id": "$todo"},
        say("{issue} {title}"),
        {"kind": "add_label", "label_id": 1},
        {"kind": "move", "column_id": "$started"},
        start("bot"),
    ]);
    let not_a_card = json!({"not": {"field": "title", "op": "eq", "value": "x"}});
    same(
        json!([
            rule("make", "initiative.completed", json!({}), make),
            rule(
                "more",
                "initiative.completed",
                not_a_card,
                json!([{"kind": "create_card", "title": "Ship", "column_id": "$todo"}])
            ),
        ]),
        &[complete_initiative],
        &["make|fired", "more|fired"],
    )
    .await;
}

#[tokio::test]
async fn a_name_a_workflow_cannot_have_is_changed_and_numbered() {
    let (_dir, store) = world(0).await;
    let names = store
        .write(|tx| {
            let mut names = Vec::new();
            for name in ["a/b", "a\\b", "Build", "validate"] {
                let new: NewRule = serde_json::from_value(rule(
                    name,
                    "issue.created",
                    json!({}),
                    json!([say("{rule}")]),
                ))?;
                let made = automations::create_rule(tx, 30, &owner(), "TRK", new)?;
                let workflow = workflows::convert_rule(tx, 31, "TRK", made.id)?;
                let text = serde_json::to_value(&workflow.definition.links[0].action)?;
                names.push((workflow.definition.name, text["text"].clone()));
            }
            Ok(names)
        })
        .await
        .unwrap();
    let want = [
        ("a-b", "a/b"),
        ("a-b 2", "a\\b"),
        ("Build 2", "Build"),
        ("validate 2", "validate"),
    ];
    for ((name, text), (workflow, said)) in names.iter().zip(want) {
        assert_eq!((name.as_str(), text.as_str()), (workflow, Some(said)));
    }
}

#[tokio::test]
async fn a_rule_that_is_off_becomes_a_workflow_that_is_off() {
    let (_dir, store) = world(0).await;
    let enabled = store
        .write(|tx| {
            let mut new: NewRule =
                serde_json::from_value(rule("off", "issue.created", json!({}), json!([say("x")])))?;
            new.enabled = Some(false);
            let made = automations::create_rule(tx, 30, &owner(), "TRK", new)?;
            Ok(workflows::convert_rule(tx, 31, "TRK", made.id)?.enabled)
        })
        .await
        .unwrap();
    assert!(!enabled);
}
