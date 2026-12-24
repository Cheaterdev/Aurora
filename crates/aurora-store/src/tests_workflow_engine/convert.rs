//! What a rule written before workflows leaves on the board, in the runs and in
//! the log of firings once it is the workflow made of it.

use serde_json::{Value, json};

use super::*;
use crate::automations::Limits;
use crate::initiatives::{self, InitiativeStatus, NewInitiative};
use crate::issues::IssuePatch;
use crate::links::LinkKind;
use crate::runs::{Outcome, RunStatus};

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

/// Both changes are waiting when the engine looks.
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

/// What a rule can change, and what its log says, in the order of [`Left`].
const SEEN: &[&str] = &[
    "SELECT number || '|' || title || '|' || column_id || '|' || COALESCE(assignee_id, '-') || '|'
         || archived || '|' || COALESCE(initiative_id, '-') FROM issue ORDER BY number",
    "SELECT i.number || '|' || l.label_id FROM issue_label l JOIN issue i ON i.id = l.issue_id
     ORDER BY 1",
    "SELECT i.number || '|' || c.author_id || '|' || c.body FROM comment c
     JOIN issue i ON i.id = c.issue_id ORDER BY c.id",
    "SELECT i.number || '|' || r.agent_id || '|' || r.status FROM run r
     JOIN issue i ON i.id = r.issue_id ORDER BY r.id",
    "SELECT workflow_name || '|' || state FROM workflow_firing ORDER BY 1",
    "SELECT f.rule_id || '|' || f.rule_name || '|' || e.kind || '|' || f.depth || '|'
         || COALESCE((SELECT group_concat(value ->> 'kind', ',')
                      FROM json_each(f.actions_json)), '')
         || '|' || f.reason || '|' || f.outcome
     FROM automation_firing f JOIN event e ON e.id = f.event_id ORDER BY f.id",
];

/// Firings whose log does not hold the rule's actions as they were written.
const OTHER_ACTIONS: &str = "SELECT COUNT(*) FROM automation_firing f
     JOIN automation a ON a.id = f.rule_id
     WHERE f.actions_json <> CASE f.outcome WHEN 'fired' THEN a.actions_json ELSE '[]' END";

/// The board and the logs as they should be left.
#[derive(Default)]
struct Left<'a> {
    /// `number|title|column|assignee|archived|initiative`
    cards: &'a [&'a str],
    /// `card|label`
    labels: &'a [&'a str],
    /// `card|author|body`
    comments: &'a [&'a str],
    /// `card|agent|status`
    runs: &'a [&'a str],
    /// `workflow|state`, sorted.
    states: &'a [&'a str],
    /// `id|rule|event|depth|actions|reason|outcome`
    log: &'a [&'a str],
}

/// Runs `ops` with `rules` acting as the workflows made of them.
async fn play(rules: &[Value], ops: &[Op], limits: Limits) -> Vec<Vec<String>> {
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
            for rule in rules {
                let started = column(tx, "started")?;
                let todo = column(tx, "unstarted")?;
                let text = rule
                    .to_string()
                    .replace("\"$started\"", &started.to_string())
                    .replace("\"$todo\"", &todo.to_string());
                let id = old_rule(tx, serde_json::from_str(&text)?)?;
                workflows::convert_rule(tx, 23, "TRK", id)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    for (at, op) in (1_i64..).zip(ops.iter().copied()) {
        let before = store.read(crate::events::latest_event_id).await.unwrap();
        store.write(op).await.unwrap();
        let settings = engine::Settings {
            agent_steps: false,
            rule_limits: limits,
        };
        while store
            .write(move |tx| engine::step_with(tx, 100 + at, settings, &Starter))
            .await
            .unwrap()
            .more
        {}
        store
            .write(move |tx| start_asked(tx, before))
            .await
            .unwrap();
    }
    assert_eq!(number(&store, OTHER_ACTIONS).await, 0);
    let seen = store
        .read(|c| {
            SEEN.iter()
                .map(|sql| {
                    let mut stmt = c.prepare(sql)?;
                    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                    Ok(rows.collect::<Result<Vec<_>, _>>()?)
                })
                .collect::<Result<Vec<_>, StoreError>>()
        })
        .await
        .unwrap();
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
    seen
}

async fn leaves_with(rules: Value, ops: &[Op], limits: Limits, want: Left<'_>) {
    let seen = play(rules.as_array().unwrap(), ops, limits).await;
    let want = [
        want.cards,
        want.labels,
        want.comments,
        want.runs,
        want.states,
        want.log,
    ];
    assert_eq!(seen, want);
}

async fn leaves(rules: Value, ops: &[Op], want: Left<'_>) {
    leaves_with(rules, ops, Limits::default(), want).await;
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
async fn every_board_action_of_a_rule_is_done() {
    let all = json!([
        {"kind": "add_label", "label_id": 1},
        {"kind": "assign", "assignee_id": 1},
        {"kind": "move", "column_id": "$started"},
        say("{rule}: {issue} {title} by {actor}"),
        {"kind": "remove_label", "label_id": 1},
    ]);
    leaves(
        json!([rule("all", "issue.updated", by_person(), all)]),
        &[retitle_one],
        Left {
            cards: &["1|two|3|1|0|-", "2|new|1|-|0|-"],
            comments: &["1|4243|all: TRK-1 two by owner"],
            states: &["all|fired"],
            log: &["1|all|issue.updated|1|add_label,assign,move,comment,remove_label||fired"],
            ..Left::default()
        },
    )
    .await;
}

#[tokio::test]
async fn each_card_event_sets_off_its_rule() {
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
    leaves(
        Value::Array(rules),
        &ops,
        Left {
            cards: &["1|two|3|-|0|-", "2|new|1|-|0|-", "3|new|1|-|0|-"],
            comments: &[
                "3|4243|issue.created",
                "1|4243|issue.moved",
                "1|4243|issue.updated",
                "1|1|hello",
                "1|4243|comment.created",
                "1|4243|link.added",
                "1|4243|link.removed",
                "1|4243|issue.archived",
                "1|4243|issue.unarchived",
            ],
            states: &[
                "comment.created|fired",
                "issue.archived|fired",
                "issue.created|fired",
                "issue.moved|fired",
                "issue.unarchived|fired",
                "issue.updated|fired",
                "link.added|fired",
                "link.removed|fired",
            ],
            log: &[
                "1|issue.created|issue.created|1|comment||fired",
                "3|issue.moved|issue.moved|1|comment||fired",
                "2|issue.updated|issue.updated|1|comment||fired",
                "6|comment.created|comment.created|1|comment||fired",
                "7|link.added|link.added|1|comment||fired",
                "8|link.removed|link.removed|1|comment||fired",
                "4|issue.archived|issue.archived|1|comment||fired",
                "5|issue.unarchived|issue.unarchived|1|comment||fired",
            ],
            ..Left::default()
        },
    )
    .await;
}

#[tokio::test]
async fn rules_on_one_event_all_fire_whatever_the_first_changed() {
    let state = json!({"field": "state_type", "op": "eq", "value": "unstarted"});
    leaves(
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
        Left {
            cards: &["1|two|3|1|0|-", "2|new|1|-|0|-"],
            comments: &["1|4243|still"],
            states: &["assign|fired", "move|fired", "note|fired"],
            log: &[
                "1|move|issue.updated|1|move||fired",
                "2|assign|issue.updated|1|assign||fired",
                "3|note|issue.updated|1|comment||fired",
            ],
            ..Left::default()
        },
    )
    .await;
}

#[tokio::test]
async fn a_rule_on_a_closed_card_still_acts() {
    let to_done = json!({"field": "to_state_type", "op": "eq", "value": "completed"});
    leaves(
        json!([rule("closed", "issue.moved", to_done, json!([say("done")]))]),
        &[finish],
        Left {
            cards: &["1|one|4|-|0|-", "2|new|1|-|0|-"],
            comments: &["1|4243|done"],
            states: &["closed|fired"],
            log: &["1|closed|issue.moved|1|comment||fired"],
            ..Left::default()
        },
    )
    .await;
}

#[tokio::test]
async fn a_rule_does_not_fire_on_what_it_caused_and_chains_end() {
    let title = json!({"field": "title", "op": "contains", "value": "o"});
    leaves(
        json!([rule("echo", "comment.created", title, json!([say("echo")]))]),
        &[remark],
        Left {
            cards: &["1|one|1|-|0|-", "2|new|1|-|0|-"],
            comments: &["1|1|hello", "1|4243|echo"],
            states: &["echo|fired", "echo|refused"],
            log: &[
                "1|echo|comment.created|1|comment||fired",
                "1|echo|comment.created|2||loop: this event was caused by this rule|refused",
            ],
            ..Left::default()
        },
    )
    .await;
    let labelled = json!({"field": "labels", "op": "contains", "value": 1});
    leaves_with(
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
        Left {
            cards: &["1|two|1|-|0|-", "2|new|1|-|0|-"],
            labels: &["1|1"],
            states: &["note|refused", "tag|fired"],
            log: &[
                "1|tag|issue.updated|1|add_label||fired",
                "2|note|issue.updated|2||loop: the chain of automations is already 1 deep, \
                 the limit|refused",
            ],
            ..Left::default()
        },
    )
    .await;
}

#[tokio::test]
async fn the_rate_limit_stops_a_rule_but_not_a_person_s_burst_of_changes() {
    leaves_with(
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
        Left {
            cards: &["1|three|1|-|0|-", "2|new|1|-|0|-"],
            comments: &["1|4243|seen"],
            states: &["note|fired", "note|refused"],
            log: &[
                "1|note|issue.updated|1|comment||fired",
                "1|note|issue.updated|1||rate limit: 1 firings in the last minute|refused",
            ],
            ..Left::default()
        },
    )
    .await;
    let many: Vec<Op> = [retitle_one as Op, retitle_again].repeat(8);
    leaves(
        json!([rule(
            "note",
            "issue.updated",
            by_person(),
            json!([say("seen")])
        )]),
        &many,
        Left {
            cards: &["1|three|1|-|0|-", "2|new|1|-|0|-"],
            comments: &["1|4243|seen"; 16],
            states: &["note|fired"; 16],
            log: &["1|note|issue.updated|1|comment||fired"; 16],
            ..Left::default()
        },
    )
    .await;
}

#[tokio::test]
async fn a_refused_action_leaves_nothing_and_says_nothing() {
    // A second agent cannot start while the first has its run.
    leaves(
        json!([rule(
            "two",
            "issue.updated",
            by_person(),
            json!([say("go"), start("bot"), start("helper")]),
        )]),
        &[retitle_one],
        Left {
            cards: &["1|two|1|-|0|-", "2|new|1|-|0|-"],
            states: &["two|refused"],
            log: &[
                "1|two|issue.updated|1||a card has one active run: blocks applied together \
                 start one agent|refused",
            ],
            ..Left::default()
        },
    )
    .await;
    leaves(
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
        Left {
            cards: &["1|two|1|-|0|-", "2|new|1|-|0|-"],
            runs: &["1|1|starting"],
            states: &["busy|refused", "first|fired"],
            log: &[
                "1|first|issue.updated|1|start_agent||fired",
                "2|busy|issue.updated|1||TRK-1 already has an active run (run 1)|refused",
            ],
            ..Left::default()
        },
    )
    .await;
}

#[tokio::test]
async fn rules_start_agents_and_answer_their_runs() {
    let done = json!({"field": "run_outcome", "op": "eq", "value": "succeeded"});
    leaves(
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
        Left {
            cards: &["1|two|1|-|0|-", "2|new|1|-|0|-"],
            comments: &["1|4243|sent", "1|4243|too", "1|4243|after"],
            runs: &["1|1|succeeded", "1|2|succeeded"],
            states: &["also|fired", "go|fired", "next|fired", "next|refused"],
            log: &[
                "1|go|issue.updated|1|start_agent,comment,start_agent||fired",
                "2|also|issue.updated|1|comment,start_agent||fired",
                "3|next|run.finished|2|comment,start_agent||fired",
                "3|next|run.finished|3||loop: this event was caused by this rule|refused",
            ],
            ..Left::default()
        },
    )
    .await;
}

#[tokio::test]
async fn with_events_waiting_each_is_judged_after_the_one_before_has_acted() {
    let started = json!({"field": "state_type", "op": "eq", "value": "started"});
    // The first firing makes the condition false for the second event.
    leaves(
        json!([rule(
            "take",
            "issue.updated",
            json!({"all": [by_person(), {"not": started}]}),
            json!([{"kind": "move", "column_id": "$started"}, say("taken")])
        )]),
        &[retitle_twice],
        Left {
            cards: &["1|three|3|-|0|-", "2|new|1|-|0|-"],
            comments: &["1|4243|taken"],
            states: &["take|fired"],
            log: &["1|take|issue.updated|1|move,comment||fired"],
            ..Left::default()
        },
    )
    .await;
    // And here true.
    let labelled = json!({"field": "labels", "op": "contains", "value": 1});
    leaves(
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
        Left {
            cards: &["1|two|1|-|0|-", "2|new|1|-|0|-"],
            labels: &["1|1"],
            comments: &["1|1|hello", "1|4243|tagged"],
            states: &["note|fired", "note|refused", "tag|fired"],
            log: &[
                "1|tag|issue.updated|1|add_label||fired",
                "2|note|comment.created|1|comment||fired",
                "2|note|comment.created|2||loop: this event was caused by this rule|refused",
            ],
            ..Left::default()
        },
    )
    .await;
}

#[tokio::test]
async fn a_run_that_hit_its_limit_and_a_removal_request_set_off_rules() {
    leaves(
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
        Left {
            cards: &["1|two|1|-|0|-", "2|new|1|-|0|-"],
            comments: &["1|4243|out of quota"],
            runs: &["1|1|canceled", "1|1|queued"],
            states: &["go|fired", "limit|fired"],
            log: &[
                "1|go|issue.updated|1|start_agent||fired",
                "2|limit|run.limit_hit|2|comment||fired",
            ],
            ..Left::default()
        },
    )
    .await;
    leaves(
        json!([rule(
            "asked",
            "issue.removal_requested",
            by_person(),
            json!([say("why?"), {"kind": "add_label", "label_id": 1}])
        )]),
        &[ask_removal],
        Left {
            cards: &["1|one|1|-|0|-", "2|new|1|-|0|-"],
            labels: &["1|1"],
            comments: &["1|4243|why?"],
            states: &["asked|fired"],
            log: &["1|asked|issue.removal_requested|1|comment,add_label||fired"],
            ..Left::default()
        },
    )
    .await;
}

#[tokio::test]
async fn an_agent_woken_by_assignment_or_mention_is_answered() {
    let after = || {
        let done = json!({"field": "run_outcome", "op": "eq", "value": "succeeded"});
        rule("after", "run.finished", done, say_only("after"))
    };
    let wake = |action: Value| rule("wake", "issue.updated", by_person(), json!([action]));
    let ops: [Op; 2] = [retitle_one, end_run];
    leaves(
        json!([wake(json!({"kind": "assign", "assignee_id": 3})), after()]),
        &ops,
        Left {
            cards: &["1|two|1|3|0|-", "2|new|1|-|0|-"],
            comments: &["1|4243|after"],
            runs: &["1|1|succeeded"],
            states: &["after|fired", "wake|fired"],
            log: &[
                "1|wake|issue.updated|1|assign||fired",
                "2|after|run.finished|1|comment||fired",
            ],
            ..Left::default()
        },
    )
    .await;
    leaves(
        json!([wake(say("@helper look")), after()]),
        &ops,
        Left {
            cards: &["1|two|1|-|0|-", "2|new|1|-|0|-"],
            comments: &["1|4243|@helper look", "1|4243|after"],
            runs: &["1|2|succeeded"],
            states: &["after|fired", "wake|fired"],
            log: &[
                "1|wake|issue.updated|1|comment||fired",
                "2|after|run.finished|1|comment||fired",
            ],
            ..Left::default()
        },
    )
    .await;
}

#[tokio::test]
async fn a_paused_workflow_holds_up_nothing() {
    let (_dir, store) = world(0).await;
    store
        .write(|tx| {
            workflows::set_enabled(tx, 20, &owner(), "TRK", "build", false)?;
            for name in ["held", "free"] {
                let made = old_rule(tx, rule(name, "issue.updated", by_person(), say_only(name)))?;
                workflows::convert_rule(tx, 23, "TRK", made)?;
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
async fn a_completed_initiative_sets_off_rules_which_make_cards() {
    let make = json!([
        {"kind": "create_card", "title": "Test {initiative} ({rule})", "column_id": "$todo"},
        say("{issue} {title}"),
        {"kind": "add_label", "label_id": 1},
        {"kind": "move", "column_id": "$started"},
        start("bot"),
    ]);
    let not_a_card = json!({"not": {"field": "title", "op": "eq", "value": "x"}});
    leaves(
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
        Left {
            cards: &[
                "1|one|1|-|0|-",
                "2|new|1|-|0|-",
                "3|Test Big (make)|3|-|0|1",
                "4|Ship|2|-|0|1",
            ],
            labels: &["3|1"],
            comments: &["3|4243|TRK-3 Test Big (make)"],
            runs: &["3|1|starting"],
            states: &["make|fired", "more|fired"],
            log: &[
                "1|make|initiative.completed|1|create_card,comment,add_label,move,start_agent||fired",
                "2|more|initiative.completed|1|create_card||fired",
            ],
        },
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
                let made = old_rule(
                    tx,
                    rule(name, "issue.created", json!({}), say_only("{rule}")),
                )?;
                let workflow = workflows::convert_rule(tx, 31, "TRK", made)?;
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
            let mut off = rule("off", "issue.created", json!({}), say_only("x"));
            off["enabled"] = json!(false);
            let made = old_rule(tx, off)?;
            Ok(workflows::convert_rule(tx, 31, "TRK", made)?.enabled)
        })
        .await
        .unwrap();
    assert!(!enabled);
}
