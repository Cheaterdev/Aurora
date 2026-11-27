//! A card carrying the workflow's hold label: ignored until it is released.

use super::*;
use crate::issues::IssuePatch;

/// Chooses a new label of the project as the workflow's hold label.
async fn hold_setting(store: &Store) -> i64 {
    store
        .write(|tx| {
            tx.execute(
                "INSERT INTO label (project_id, name, color)
                 SELECT id, 'hold', '#000000' FROM project",
                [],
            )?;
            let label = tx.last_insert_rowid();
            let current = workflows::get_workflow(tx, &owner(), "TRK", "build")?;
            let mut definition = serde_json::to_value(&current.definition)?;
            definition["hold_label"] = json!(label);
            let edit = workflows::Edit {
                version: current.version,
                definition,
            };
            let saved = workflows::update_workflow(tx, 7, &owner(), "TRK", "build", edit)?;
            assert_eq!(saved.definition.hold_label, Some(label));
            Ok(label)
        })
        .await
        .unwrap()
}

async fn set_labels(store: &Store, labels: Vec<i64>) {
    store
        .write(move |tx| {
            let patch = IssuePatch {
                labels: Some(labels),
                ..Default::default()
            };
            issues::update_issue(tx, 10, "TRK", 1, patch)?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_held_card_is_ignored_until_released() {
    let (_dir, store) = world(0).await;
    let label = hold_setting(&store).await;
    set_labels(&store, vec![label]).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    assert_eq!(number(&store, FIRINGS).await, 0);

    set_labels(&store, Vec::new()).await;
    run_engine(&store, 200).await;
    // Only the release itself is acted on, not what happened while held.
    assert_eq!(number(&store, FIRINGS).await, 1);
    assert_eq!(number(&store, RUNS).await, 1);
}

#[tokio::test]
async fn an_action_due_on_a_held_card_does_nothing() {
    let (_dir, store) = world(120).await;
    let label = hold_setting(&store).await;
    retitle(&store, "two").await;
    run_engine(&store, 1_000).await;
    set_labels(&store, vec![label]).await;
    run_engine(&store, 500_000).await;
    assert_eq!(number(&store, RUNS).await, 0);
    assert_eq!(
        state(&store).await,
        ("skipped_stale".to_string(), "the card is held".to_string())
    );
}

#[tokio::test]
async fn a_queued_run_waits_while_its_card_is_held() {
    let (_dir, store) = world(0).await;
    let label = hold_setting(&store).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    store
        .write(|tx| {
            let outcome = runs::Outcome::new(runs::RunStatus::Canceled);
            runs::finish_run(tx, 200, None, 1, outcome)?;
            Ok(())
        })
        .await
        .unwrap();
    set_labels(&store, vec![label]).await;
    // A run the workflow's work hands on, on the card that is now held.
    let handed = store
        .write(|tx| {
            let event = crate::events::latest_event_id(tx)?;
            let firing = tx.query_row("SELECT MIN(id) FROM workflow_firing", [], |r| r.get(0))?;
            engine::follow(tx, firing, event, event)?;
            let bot = tx.query_row("SELECT id FROM agent", [], |r| r.get(0))?;
            runs::create_run(
                tx,
                300,
                None,
                runs::NewRun {
                    agent_id: bot,
                    project: "TRK".into(),
                    number: 1,
                    reason: runs::RunReason::Manual,
                    trigger_event_id: Some(event),
                    message: Some("go".into()),
                    template_source: None,
                    template_id: None,
                    edited: true,
                    boot_id: "boot".into(),
                    failed: None,
                    worktree_root: None,
                    base_branch: None,
                    comment_id: None,
                    limits: None,
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(handed.run.status, runs::RunStatus::Queued);
    // Held, it neither starts nor runs out of queue time.
    let held = queue_pass(&store, 1).await;
    assert!(
        held.promoted.is_empty() && held.canceled.is_empty(),
        "{held:?}"
    );
    set_labels(&store, Vec::new()).await;
    let released = queue_pass(&store, 0).await;
    assert_eq!(released.promoted.len(), 1, "{released:?}");
}

async fn queue_pass(store: &Store, max_queue_wait_ms: i64) -> runs::Scheduled {
    store
        .write(move |tx| {
            let limits = runs::Limits {
                max_queue_wait_ms,
                ..runs::Limits::default()
            };
            runs::schedule(tx, 800_000, "boot", None, &limits, true)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn the_hold_label_must_be_one_of_the_project() {
    let (_dir, store) = world(0).await;
    let report = store
        .read(|c| {
            let current = workflows::get_workflow(c, &owner(), "TRK", "build")?;
            let mut definition = serde_json::to_value(&current.definition)?;
            definition["hold_label"] = json!(999);
            workflows::check_draft(c, &owner(), "TRK", Draft { definition })
        })
        .await
        .unwrap();
    assert_eq!(report.problems.len(), 1, "{report:?}");
    assert_eq!(report.problems[0].path, "hold_label");
}
