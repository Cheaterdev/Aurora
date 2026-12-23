//! Action blocks that start an agent run.

use serde_json::{Value, json};

use super::*;
use crate::runs::{Outcome, RunStatus};

/// Lets the engine read past what exists, then adds the workflow `rules` of
/// these blocks. `alone` turns off the workflow of [`world`].
async fn rules(store: &Store, links: Value, budget: Value, alone: bool) {
    run_engine(store, 10).await;
    store
        .write(move |tx| {
            if alone {
                workflows::set_enabled(tx, 20, &owner(), "TRK", "build", false)?;
            }
            let definition = json!({"name": "rules", "budget": budget, "links": links});
            workflows::create_workflow(tx, 21, &owner(), "TRK", Draft { definition })?;
            workflows::set_enabled(tx, 22, &owner(), "TRK", "rules", true)?;
            Ok(())
        })
        .await
        .unwrap();
}

/// A block on the owner's card changes that starts `bot`.
fn go() -> Value {
    json!({"key": "go", "on": "issue.updated", "settle_seconds": 0,
           "condition": {"field": "actor_id", "op": "eq",
                         "value": crate::tests_support::TEST_USER_ID},
           "action": {"kind": "start_agent", "agent": "bot", "message": "look"}})
}

async fn finish(store: &Store) {
    store
        .write(|tx| {
            let run = tx.query_row("SELECT MAX(id) FROM run", [], |r| r.get(0))?;
            runs::finish_run(tx, 40, None, run, Outcome::new(RunStatus::Succeeded))?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn last_state(store: &Store) -> (String, String) {
    store
        .read(|c| {
            Ok(c.query_row(
                "SELECT state, reason FROM workflow_firing ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_block_starts_an_agent_once_and_marks_the_run() {
    let (_dir, store) = world(0).await;
    rules(&store, json!([go()]), json!({"max_runs_per_day": 5}), true).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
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
    run_engine(&store, 200).await;
    assert_eq!(number(&store, FIRINGS).await, 1);
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM run r JOIN workflow_firing f ON f.run_id = r.id
             WHERE f.state = 'fired' AND r.workflow_id IS NOT NULL AND r.workflow_node IS NULL
               AND r.workflow_link = 'go' AND r.workflow_round = 1
               AND r.workflow_message = 'look'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn the_run_budget_stops_a_start_agent_block() {
    let (_dir, store) = world(0).await;
    rules(&store, json!([go()]), json!({"max_runs_per_day": 1}), true).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    finish(&store).await;
    retitle(&store, "three").await;
    run_engine(&store, 200).await;
    assert_eq!(number(&store, RUNS).await, 1);
    let (state, reason) = last_state(&store).await;
    assert_eq!(state, "stopped_limit", "{reason}");
    assert!(reason.contains("max_runs_per_day"), "{reason}");
}

#[tokio::test]
async fn a_card_with_an_active_run_refuses_the_block() {
    let (_dir, store) = world(0).await;
    rules(&store, json!([go()]), json!({"max_runs_per_day": 5}), true).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    retitle(&store, "three").await;
    run_engine(&store, 200).await;
    assert_eq!(number(&store, RUNS).await, 1);
    let (state, reason) = last_state(&store).await;
    assert_eq!(state, "refused");
    assert!(reason.contains("active run"), "{reason}");
}

/// The budget counts the block's own run and the one its chain mentions, and
/// nothing is done when it covers only one.
#[tokio::test]
async fn a_run_of_blocks_needs_budget_for_every_run_it_starts() {
    for (budget, runs, comments) in [(1, 0, 0), (2, 1, 1)] {
        let (_dir, store) = world(0).await;
        more_agents(&store).await;
        let say = json!({"key": "say", "after": "go",
                         "action": {"kind": "comment", "text": "@helper too"}});
        let budget = json!({"max_runs_per_workflow_run": budget});
        rules(&store, json!([go(), say]), budget, true).await;
        retitle(&store, "two").await;
        run_engine(&store, 100).await;
        assert_eq!(number(&store, RUNS).await, runs);
        assert_eq!(
            number(
                &store,
                "SELECT COUNT(*) FROM comment WHERE body = '@helper too'"
            )
            .await,
            comments
        );
    }
}

/// A block that answers the run of a node does not free its run from the
/// node's limits.
#[tokio::test]
async fn a_run_started_in_answer_to_a_limited_run_keeps_its_limits() {
    let (_dir, store) = world(0).await;
    more_agents(&store).await;
    let after = json!({"key": "after", "on": "run.finished", "settle_seconds": 0,
                       "round_limit": 1,
                       "action": {"kind": "start_agent", "agent": "helper"}});
    rules(
        &store,
        json!([after]),
        json!({"max_runs_per_day": 5}),
        false,
    )
    .await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    finish(&store).await;
    run_engine(&store, 200).await;
    assert_eq!(number(&store, RUNS).await, 2);
    store
        .read(|c| {
            let limits = crate::workflow_limits::of_run(c, 2)?.expect("limited");
            assert!(limits.has("read") && !limits.has("move"));
            Ok(())
        })
        .await
        .unwrap();
}
