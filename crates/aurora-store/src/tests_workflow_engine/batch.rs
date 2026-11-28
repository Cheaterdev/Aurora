//! Batching nodes: when a batch starts and what it takes.

use serde_json::{Value, json};

use super::*;
use crate::prompt::{PromptRequest, TriggerCtx, TriggerKind, render_prompt};
use crate::runs::{Outcome, RunStatus};

const BATCH_RUNS: &str = "SELECT COUNT(*) FROM run WHERE workflow_batch IS NOT NULL";
const WAITING: &str = "SELECT COUNT(*) FROM workflow_batch_item WHERE run_id IS NULL";

/// Three cards and, as the only workflow that is on, one whose batching node
/// takes every changed card.
async fn gathering(batch: Value) -> (tempfile::TempDir, Store) {
    let (dir, store) = world(0).await;
    store
        .write(move |tx| {
            workflows::set_enabled(tx, 7, &owner(), "TRK", "build", false)?;
            let definition = json!({
                "name": "gather",
                "budget": {"max_runs_per_day": 5},
                "nodes": [{"key": "check", "role": "Tester", "agent": "bot",
                           "message": "Check them.", "batch": batch}],
                "links": [{"key": "ready", "on": "issue.updated", "settle_seconds": 0,
                           "action": {"kind": "start_node"}, "to": "check"}]
            });
            workflows::create_workflow(tx, 8, &owner(), "TRK", Draft { definition })?;
            workflows::set_enabled(tx, 9, &owner(), "TRK", "gather", true)?;
            for title in ["two", "three"] {
                let new = NewIssue {
                    title: title.into(),
                    ..NewIssue::default()
                };
                issues::create_issue(tx, 9, "TRK", new)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    (dir, store)
}

async fn touch(store: &Store, card: i64, title: &'static str) {
    store
        .write(move |tx| {
            let patch = crate::issues::IssuePatch {
                title: Some(title.into()),
                ..Default::default()
            };
            issues::update_issue(tx, 10, "TRK", card, patch)?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn finish_last(store: &Store) {
    store
        .write(|tx| {
            let run = tx.query_row("SELECT MAX(id) FROM run", [], |r| r.get(0))?;
            runs::finish_run(tx, 40, None, run, Outcome::new(RunStatus::Succeeded))?;
            Ok(())
        })
        .await
        .unwrap();
}

/// The first message of the newest run.
async fn first_message(store: &Store) -> String {
    store
        .read(|c| {
            let (run, agent, number) = c.query_row(
                "SELECT r.id, r.agent_id, i.number FROM run r JOIN issue i ON i.id = r.issue_id
                 ORDER BY r.id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let request = PromptRequest {
                agent_id: agent,
                project: "TRK",
                number,
                trigger: TriggerCtx::new(TriggerKind::Manual),
                workdir: None,
                branch: None,
                run_id: Some(run),
                public_url: None,
                override_template: None,
            };
            Ok(render_prompt(c, 50, &request)?.text)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn the_count_starts_a_batch_that_lists_its_items() {
    let (_dir, store) = gathering(json!({"mode": "count", "count": 2})).await;
    agent_comments(&store, 9).await;
    touch(&store, 1, "first").await;
    run_engine(&store, 1_000).await;
    // A newer result of a waiting card joins it.
    touch(&store, 1, "first again").await;
    run_engine(&store, 2_000).await;
    assert_eq!(number(&store, RUNS).await, 0);
    assert_eq!(number(&store, WAITING).await, 1);

    touch(&store, 2, "second {{nonsense").await;
    run_engine(&store, 3_000).await;
    assert_eq!(number(&store, BATCH_RUNS).await, 1);
    assert_eq!(number(&store, WAITING).await, 0);
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM workflow_firing WHERE state = 'fired' AND run_id = 1"
        )
        .await,
        2
    );
    // The integrity check replays the log, so it must know every event kind.
    let log = store
        .read(|c| crate::events::read_events(c, 0, None, &Default::default()))
        .await
        .unwrap();
    assert!(log.iter().any(|e| e.kind == "workflow.batched"));
    crate::replay::replay(&log).unwrap();
    let message = first_message(&store).await;
    for part in [
        "Check them.",
        "This run takes 2 result(s) at once.",
        "### 1. TRK-1: first again\nCommit: none recorded\nHandoff:\n> done",
        "### 2. TRK-2: second {{nonsense\nCommit: none recorded\nHandoff: none",
    ] {
        assert!(message.contains(part), "{part:?} not in {message}");
    }
}

#[tokio::test]
async fn results_during_a_run_wait_and_a_batch_keeps_to_its_cap() {
    let (_dir, store) = gathering(json!({"mode": "count", "count": 1, "cap": 2})).await;
    touch(&store, 1, "first").await;
    run_engine(&store, 1_000).await;
    assert_eq!(number(&store, BATCH_RUNS).await, 1);

    for card in [1, 2, 3] {
        touch(&store, card, "during").await;
    }
    run_engine(&store, 2_000).await;
    assert_eq!(number(&store, BATCH_RUNS).await, 1);
    assert_eq!(number(&store, WAITING).await, 3);

    finish_last(&store).await;
    run_engine(&store, 3_000).await;
    assert_eq!(number(&store, BATCH_RUNS).await, 2);
    assert_eq!(number(&store, WAITING).await, 1);
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM workflow_batch_item WHERE run_id = 2"
        )
        .await,
        2
    );
}

#[tokio::test]
async fn the_window_starts_a_batch_after_a_restart() {
    let batch = json!({"mode": "window", "window_seconds": 60, "count": 5});
    let (dir, store) = gathering(batch).await;
    run_engine(&store, 100_000).await;
    assert_eq!(number(&store, RUNS).await, 0);
    touch(&store, 1, "first").await;
    run_engine(&store, 100_000).await;
    store.close().await;

    let store = Store::open(dir.path().join("test.db")).unwrap();
    run_engine(&store, 159_999).await;
    assert_eq!(number(&store, RUNS).await, 0);
    assert_eq!(number(&store, WAITING).await, 1);
    run_engine(&store, 160_000).await;
    assert_eq!(number(&store, BATCH_RUNS).await, 1);
    assert_eq!(number(&store, WAITING).await, 0);
}

#[tokio::test]
async fn a_card_closed_while_it_waits_leaves_the_batch() {
    let (_dir, store) = gathering(json!({"mode": "count", "count": 2})).await;
    touch(&store, 1, "first").await;
    run_engine(&store, 1_000).await;
    close(&store).await;
    touch(&store, 2, "second").await;
    run_engine(&store, 3_000).await;
    assert_eq!(number(&store, RUNS).await, 0);
    assert_eq!(number(&store, WAITING).await, 1);
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM workflow_firing WHERE state = 'skipped_stale'"
        )
        .await,
        1
    );
}
