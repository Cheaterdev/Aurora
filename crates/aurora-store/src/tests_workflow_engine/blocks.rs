//! Action blocks: links with no node, done by the automation user, and the
//! loops they could make with automation rules.

use serde_json::{Value, json};

use super::*;
use crate::automations::{self, RunStarter, StartAgent};

/// Lets the engine read past what exists, then adds an enabled workflow of
/// blocks only, next to the one of [`world`] (whose link is on card changes, so
/// that one is turned off).
async fn blocks(store: &Store, links: Value) {
    run_engine(store, 10).await;
    store
        .write(move |tx| {
            workflows::set_enabled(tx, 20, &owner(), "TRK", "build", false)?;
            // Before the workflow: a definition names only labels that exist.
            tx.execute(
                "INSERT INTO label (project_id, name, color)
                 SELECT id, 'seen', '#000000' FROM project",
                [],
            )?;
            let definition = json!({"name": "rules", "links": links});
            workflows::create_workflow(tx, 21, &owner(), "TRK", Draft { definition })?;
            workflows::set_enabled(tx, 22, &owner(), "TRK", "rules", true)?;
            Ok(())
        })
        .await
        .unwrap();
}

fn block(key: &str, on: &str, when: Value, action: Value) -> Value {
    json!({"key": key, "on": on, "condition": when, "settle_seconds": 0, "action": action})
}

/// The person's change to `title`, not what a block then writes.
fn by_person(title: &str) -> Value {
    json!({"all": [
        {"field": "title", "op": "eq", "value": title},
        {"field": "actor_id", "op": "eq", "value": crate::tests_support::TEST_USER_ID},
    ]})
}

/// Delivers the whole log to the engine again.
async fn redeliver(store: &Store, now: i64) {
    store
        .write(|tx| {
            tx.execute(
                "UPDATE consumer_cursor SET last_event_id = 0 WHERE name = ?1",
                [engine::CONSUMER],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    run_engine(store, now).await;
}

/// The events the automation user wrote of one kind.
async fn written(store: &Store, kind: &'static str) -> i64 {
    store
        .read(move |c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM event e JOIN automation_actor a ON a.user_id = e.actor_id
                 WHERE e.kind = ?1",
                [kind],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap()
}

const STARTED: &str = "SELECT id FROM \"column\" WHERE state_type = 'started' LIMIT 1";

#[tokio::test]
async fn each_block_acts_once_as_the_automation_user() {
    let kinds = [
        "move",
        "comment",
        "create_card",
        "assign",
        "add_label",
        "remove_label",
    ];
    for kind in kinds {
        let (_dir, store) = world(0).await;
        let column = number(&store, STARTED).await;
        // The label of `blocks` is the first of the project.
        let action = match kind {
            "move" => json!({"kind": kind, "column_id": column}),
            "comment" => json!({"kind": kind, "text": "{issue} {title} {rule}"}),
            "create_card" => {
                json!({"kind": kind, "title": "after {issue}", "column_id": column})
            }
            "assign" => json!({"kind": kind, "assignee_id": 1}),
            _ => json!({"kind": kind, "label_id": 1}),
        };
        blocks(
            &store,
            json!([block("act", "issue.updated", by_person("two"), action)]),
        )
        .await;
        if kind == "remove_label" {
            store
                .write(|tx| {
                    tx.execute(
                        "INSERT INTO issue_label (issue_id, label_id) VALUES (1, 1)",
                        [],
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
        }
        retitle(&store, "two").await;
        run_engine(&store, 100).await;
        redeliver(&store, 200).await;
        assert_eq!(state(&store).await.0, "fired", "{kind}");
        assert_eq!(number(&store, FIRINGS).await, 1, "{kind}");
        let event = match kind {
            "move" => "issue.moved",
            "comment" => "comment.created",
            "create_card" => "issue.created",
            _ => "issue.updated",
        };
        assert_eq!(written(&store, event).await, 1, "{kind}");
        let done = match kind {
            "move" => {
                "SELECT COUNT(*) FROM issue i JOIN \"column\" c ON c.id = i.column_id
                 WHERE i.number = 1 AND c.state_type = 'started'"
            }
            "comment" => "SELECT COUNT(*) FROM comment WHERE body = 'TRK-1 two rules'",
            "create_card" => {
                "SELECT COUNT(*) FROM issue WHERE title = 'after TRK-1'
                   AND workflow_id IS NOT NULL AND workflow_node IS NULL"
            }
            "assign" => "SELECT COUNT(*) FROM issue WHERE number = 1 AND assignee_id = 1",
            "add_label" => "SELECT COUNT(*) FROM issue_label WHERE issue_id = 1",
            _ => "SELECT COUNT(*) = 0 FROM issue_label WHERE issue_id = 1",
        };
        assert_eq!(number(&store, done).await, 1, "{kind}");
    }
}

/// The server's runner, for `start_agent`; automations only.
struct RuleStarter;

impl RunStarter for RuleStarter {
    fn start(
        &self,
        _tx: &Transaction<'_>,
        _now: i64,
        _request: &StartAgent<'_>,
    ) -> Result<runs::Created, StoreError> {
        Err(crate::projects::conflict("no agents here"))
    }
}

async fn run_rules(store: &Store, now: i64) {
    while store
        .write(move |tx| automations::step_with(tx, now, Default::default(), &RuleStarter))
        .await
        .unwrap()
        .0
    {}
}

#[tokio::test]
async fn a_block_and_a_rule_that_undo_each_other_stop_at_the_round_limit() {
    // The engine reads each change before the rules, or after them.
    for rules_first in [false, true] {
        let (_dir, store) = world(0).await;
        let labelled = json!({"field": "labels", "op": "contains", "value": 1});
        blocks(
            &store,
            json!([block(
                "off",
                "issue.updated",
                labelled.clone(),
                json!({"kind": "remove_label", "label_id": 1}),
            )]),
        )
        .await;
        store
            .write(move |tx| {
                automations::register_consumer(tx, 25)?;
                let rule = automations::NewRule {
                    name: "on".into(),
                    trigger: automations::Trigger {
                        event: "issue.updated".into(),
                    },
                    condition: Some(json!({ "not": labelled })),
                    actions: vec![json!({"kind": "add_label", "label_id": 1})],
                    enabled: None,
                };
                automations::create_rule(tx, 25, &owner(), "TRK", rule)?;
                Ok(())
            })
            .await
            .unwrap();
        retitle(&store, "two").await;
        for turn in 1..=40 {
            if rules_first {
                run_rules(&store, turn * 100).await;
                run_engine(&store, turn * 100).await;
            } else {
                run_engine(&store, turn * 100).await;
                run_rules(&store, turn * 100).await;
            }
        }
        let events = number(&store, "SELECT MAX(id) FROM event").await;
        run_rules(&store, 10_000).await;
        run_engine(&store, 10_000).await;
        // Nothing goes on by itself.
        assert_eq!(number(&store, "SELECT MAX(id) FROM event").await, events);
        let stopped = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'stopped_limit'";
        assert!(number(&store, stopped).await >= 1, "{rules_first}");
        assert!(number(&store, FIRINGS).await <= 2 * engine::DEFAULT_ROUNDS + 2);
    }
}

fn then(key: &str, after: &str, action: Value) -> Value {
    json!({"key": key, "after": after, "action": action})
}

const DONE_FIRINGS: &str = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'fired'";
const NOTES: &str = "SELECT COUNT(*) FROM comment WHERE body = 'noted'";
const LABELLED: &str = "SELECT COUNT(*) FROM issue_label WHERE issue_id = 1";

#[tokio::test]
async fn a_straight_run_of_blocks_is_applied_once_by_one_firing() {
    let (_dir, store) = world(0).await;
    blocks(
        &store,
        json!([
            block(
                "note",
                "issue.updated",
                by_person("two"),
                json!({"kind": "comment", "text": "noted"})
            ),
            then("mark", "note", json!({"kind": "add_label", "label_id": 1})),
            then("mine", "mark", json!({"kind": "assign", "assignee_id": 1})),
        ]),
    )
    .await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    redeliver(&store, 200).await;
    assert_eq!(number(&store, FIRINGS).await, 1);
    assert_eq!(number(&store, DONE_FIRINGS).await, 1);
    assert_eq!(number(&store, NOTES).await, 1);
    assert_eq!(number(&store, LABELLED).await, 1);
    let assigned = "SELECT COUNT(*) FROM issue WHERE number = 1 AND assignee_id = 1";
    assert_eq!(number(&store, assigned).await, 1);
}

#[tokio::test]
async fn a_block_that_cannot_act_takes_the_whole_run_with_it() {
    let (_dir, store) = world(0).await;
    let column = number(&store, STARTED).await;
    run_engine(&store, 10).await;
    let make = |title: &str| json!({"kind": "create_card", "title": title, "column_id": column});
    // The second card is one past the cap.
    let definition = json!({
        "name": "rules",
        "caps": {"cards_per_run": 1},
        "links": [
            block("one", "issue.updated", by_person("two"), make("first")),
            then("note", "one", json!({"kind": "comment", "text": "noted"})),
            then("two", "note", make("second")),
        ],
    });
    store
        .write(move |tx| {
            workflows::set_enabled(tx, 20, &owner(), "TRK", "build", false)?;
            workflows::create_workflow(tx, 21, &owner(), "TRK", Draft { definition })?;
            workflows::set_enabled(tx, 22, &owner(), "TRK", "rules", true)?;
            Ok(())
        })
        .await
        .unwrap();
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    let (state, reason) = state(&store).await;
    assert_eq!(state, "refused", "{reason}");
    assert!(reason.contains("cards_per_run"), "{reason}");
    assert_eq!(number(&store, NOTES).await, 0);
    assert_eq!(number(&store, "SELECT COUNT(*) FROM issue").await, 1);
}

#[tokio::test]
async fn a_block_that_waits_acts_later_with_those_after_it() {
    let (_dir, store) = world(0).await;
    let mut later = then("mark", "note", json!({"kind": "add_label", "label_id": 1}));
    later["settle_seconds"] = json!(60);
    blocks(
        &store,
        json!([
            block(
                "note",
                "issue.updated",
                by_person("two"),
                json!({"kind": "comment", "text": "noted"})
            ),
            later,
            then("mine", "mark", json!({"kind": "assign", "assignee_id": 1})),
        ]),
    )
    .await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    assert_eq!(number(&store, NOTES).await, 1);
    assert_eq!(number(&store, LABELLED).await, 0);
    assert_eq!(number(&store, FIRINGS).await, 2);
    run_engine(&store, 100_000).await;
    redeliver(&store, 100_100).await;
    assert_eq!(number(&store, DONE_FIRINGS).await, 2);
    assert_eq!(number(&store, NOTES).await, 1);
    assert_eq!(number(&store, LABELLED).await, 1);
}

#[tokio::test]
async fn a_run_of_blocks_needs_budget_for_every_agent_run_it_starts() {
    for (budget, max, applied) in [
        ("max_runs_per_day", 1, false),
        ("max_runs_per_day", 2, true),
        ("max_runs_per_workflow_run", 1, false),
        ("max_runs_per_workflow_run", 2, true),
    ] {
        let case = format!("{budget} {max}");
        let (_dir, store) = world(0).await;
        run_engine(&store, 10).await;
        let call = json!({"kind": "comment", "text": "@bot look"});
        let definition = json!({
            "name": "rules",
            "budget": { budget: max },
            "links": [
                block("one", "issue.updated", by_person("two"), call.clone()),
                then("note", "one", json!({"kind": "comment", "text": "noted"})),
                then("two", "note", call),
            ],
        });
        store
            .write(move |tx| {
                workflows::set_enabled(tx, 20, &owner(), "TRK", "build", false)?;
                workflows::create_workflow(tx, 21, &owner(), "TRK", Draft { definition })?;
                workflows::set_enabled(tx, 22, &owner(), "TRK", "rules", true)?;
                Ok(())
            })
            .await
            .unwrap();
        retitle(&store, "two").await;
        run_engine(&store, 100).await;
        let (state, reason) = state(&store).await;
        let comments = number(&store, "SELECT COUNT(*) FROM comment").await;
        if applied {
            assert_eq!(state, "fired", "{case}: {reason}");
            assert_eq!(comments, 3, "{case}");
        } else {
            assert_eq!(state, "stopped_limit", "{case}: {reason}");
            assert!(reason.contains(budget), "{case}: {reason}");
            // Only the note that says so.
            assert_eq!(comments, 1, "{case}");
            assert_eq!(number(&store, NOTES).await, 0, "{case}");
            let mentions = "SELECT COUNT(*) FROM event WHERE kind = 'mention.created'";
            assert_eq!(number(&store, mentions).await, 0, "{case}");
        }
    }
}

#[tokio::test]
async fn runs_a_block_chain_asked_for_count_before_they_start() {
    let (_dir, store) = world(0).await;
    run_engine(&store, 10).await;
    let call = json!({"kind": "comment", "text": "@bot look"});
    let definition = json!({
        "name": "rules",
        "budget": {"max_runs_per_day": 3},
        "links": [
            block("one", "issue.updated", json!({"field": "actor_id", "op": "eq",
                "value": crate::tests_support::TEST_USER_ID}), call.clone()),
            then("two", "one", call),
        ],
    });
    store
        .write(move |tx| {
            crate::events::register_consumer(tx, 15, runs::CONSUMER, crate::events::Start::Latest)?;
            workflows::set_enabled(tx, 20, &owner(), "TRK", "build", false)?;
            workflows::create_workflow(tx, 21, &owner(), "TRK", Draft { definition })?;
            workflows::set_enabled(tx, 22, &owner(), "TRK", "rules", true)?;
            Ok(())
        })
        .await
        .unwrap();
    for title in ["two", "three"] {
        retitle(&store, title).await;
        run_engine(&store, 100).await;
    }
    assert_eq!(number(&store, DONE_FIRINGS).await, 1);
    let stopped = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'stopped_limit'";
    assert_eq!(number(&store, stopped).await, 1);
    let mentions = "SELECT COUNT(*) FROM event WHERE kind = 'mention.created'";
    assert_eq!(number(&store, mentions).await, 2);
}

#[tokio::test]
async fn a_chain_that_sets_itself_off_stops_at_the_round_limit() {
    let (_dir, store) = world(0).await;
    let todo = number(
        &store,
        "SELECT id FROM \"column\" WHERE state_type = 'unstarted' LIMIT 1",
    )
    .await;
    let started = number(&store, STARTED).await;
    blocks(
        &store,
        json!([
            block(
                "back",
                "issue.moved",
                json!({"field": "to_state_type", "op": "eq", "value": "started"}),
                json!({"kind": "move", "column_id": todo})
            ),
            then(
                "again",
                "back",
                json!({"kind": "move", "column_id": started})
            ),
        ]),
    )
    .await;
    store
        .write(move |tx| {
            let target = MoveTarget {
                column_id: started,
                ..MoveTarget::default()
            };
            crate::issues::move_issue(tx, 30, &owner(), "TRK", 1, target)?;
            Ok(())
        })
        .await
        .unwrap();
    run_engine(&store, 100).await;
    let stopped = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'stopped_limit'";
    assert_eq!(number(&store, stopped).await, 1);
    assert_eq!(number(&store, DONE_FIRINGS).await, engine::DEFAULT_ROUNDS);
}

#[tokio::test]
async fn a_block_that_answers_itself_through_another_stops() {
    let (_dir, store) = world(0).await;
    let todo = number(
        &store,
        "SELECT id FROM \"column\" WHERE state_type = 'unstarted' LIMIT 1",
    )
    .await;
    let started = number(&store, STARTED).await;
    let to = |state: &str| json!({"field": "to_state_type", "op": "eq", "value": state});
    blocks(
        &store,
        json!([
            block(
                "go",
                "issue.moved",
                to("unstarted"),
                json!({"kind": "move", "column_id": started})
            ),
            block(
                "back",
                "issue.moved",
                to("started"),
                json!({"kind": "move", "column_id": todo})
            ),
        ]),
    )
    .await;
    store
        .write(move |tx| {
            let target = MoveTarget {
                column_id: started,
                ..MoveTarget::default()
            };
            crate::issues::move_issue(tx, 30, &owner(), "TRK", 1, target)?;
            Ok(())
        })
        .await
        .unwrap();
    run_engine(&store, 100).await;
    let stopped = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'stopped_limit'";
    assert_eq!(number(&store, stopped).await, 1);
    assert!(number(&store, FIRINGS).await <= 2 * engine::DEFAULT_ROUNDS + 1);
}
