//! A paused workflow: nothing starts, events are collected, and what was held
//! is decided against the board as it is.

use super::*;
use crate::Rejection;
use crate::workflows::PauseRequest;

const PENDING: &str = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'pending'";
const QUEUED: &str = "SELECT COUNT(*) FROM run WHERE status = 'queued'";

fn bot() -> Principal {
    Principal {
        user_id: 3,
        role: Role::Agent,
        scope: Scope::Write,
    }
}

async fn pause(
    store: &Store,
    actor: Principal,
    reason: &'static str,
    stop_runs: bool,
) -> Result<workflows::Paused, StoreError> {
    store
        .write(move |tx| {
            let request = PauseRequest {
                reason: reason.into(),
                stop_runs,
            };
            workflows::pause(tx, 50, &actor, "TRK", "build", request)
        })
        .await
}

async fn resume(store: &Store, actor: Principal) -> Result<workflows::Resumed, StoreError> {
    store
        .write(move |tx| workflows::resume(tx, 900_000, &actor, "TRK", "build"))
        .await
}

#[tokio::test]
async fn held_events_make_one_action_after_resume() {
    let (dir, store) = world(0).await;
    let paused = pause(&store, owner(), "replanning", false).await.unwrap();
    let shown = paused.workflow.paused.expect("paused");
    assert_eq!(
        (shown.by.as_deref(), shown.at, shown.reason.as_str()),
        (Some("owner"), 50, "replanning")
    );
    // A second pause changes neither the author nor the reason.
    let again = pause(&store, owner(), "other", false).await.unwrap();
    assert_eq!(again.workflow.paused.expect("paused").reason, "replanning");

    // The link has no settle time, yet its events are collected.
    retitle(&store, "two").await;
    retitle(&store, "three").await;
    run_engine(&store, 500_000).await;
    assert_eq!(number(&store, RUNS).await, 0);
    assert_eq!(number(&store, PENDING).await, 1);

    // The pause and what it holds are stored.
    store.close().await;
    let store = Store::open(dir.path().join("test.db")).unwrap();
    run_engine(&store, 600_000).await;
    assert_eq!(number(&store, RUNS).await, 0);

    let resumed = resume(&store, owner()).await.unwrap();
    assert!(resumed.workflow.paused.is_none());
    assert_eq!(resumed.held.len(), 1);
    assert_eq!(resumed.held[0].firing.issue, "TRK-1");
    run_engine(&store, 900_001).await;
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(number(&store, FIRINGS).await, 1);
    let events = "SELECT COUNT(*) FROM event
                  WHERE kind IN ('workflow.paused', 'workflow.resumed')";
    assert_eq!(number(&store, events).await, 2);
}

#[tokio::test]
async fn resume_looks_at_the_board_as_it_is() {
    let (_dir, store) = world(0).await;
    pause(&store, owner(), "replanning", false).await.unwrap();
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    close(&store).await;
    resume(&store, owner()).await.unwrap();
    run_engine(&store, 900_001).await;
    assert_eq!(number(&store, RUNS).await, 0);
    assert_eq!(state(&store).await.0, "skipped_stale");
}

#[tokio::test]
async fn a_running_run_goes_on_unless_the_pause_stops_it() {
    let (_dir, store) = world(0).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    let going = "SELECT COUNT(*) FROM run WHERE status = 'starting'";
    let paused = pause(&store, owner(), "wait", false).await.unwrap();
    assert!(paused.stopped_runs.is_empty());
    assert_eq!(number(&store, going).await, 1);

    let stopped = pause(&store, owner(), "stop", true).await.unwrap();
    assert_eq!(stopped.stopped_runs, [1]);
    let canceled = "SELECT COUNT(*) FROM run WHERE status = 'canceled'";
    assert_eq!(number(&store, canceled).await, 1);
}

/// One pass of the run queue with a longest wait of a millisecond.
async fn queue_pass(store: &Store, now: i64) -> runs::Scheduled {
    store
        .write(move |tx| {
            let limits = runs::Limits {
                max_queue_wait_ms: 1,
                ..runs::Limits::default()
            };
            runs::schedule(tx, now, "boot", None, &limits, true)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_run_handed_on_while_paused_waits_for_resume() {
    let (_dir, store) = world(0).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    pause(&store, owner(), "stop", true).await.unwrap();
    // The new card is on the path of the first run, so its run is the
    // workflow's too.
    let handed = store
        .write(|tx| {
            issues::create_issue(
                tx,
                60,
                "TRK",
                NewIssue {
                    title: "next".into(),
                    ..NewIssue::default()
                },
            )?;
            let event = crate::events::latest_event_id(tx)?;
            let firing = tx.query_row("SELECT MIN(id) FROM workflow_firing", [], |r| r.get(0))?;
            engine::follow(tx, firing, event, event)?;
            let bot = tx.query_row("SELECT id FROM agent", [], |r| r.get(0))?;
            runs::create_run(
                tx,
                61,
                None,
                runs::NewRun {
                    agent_id: bot,
                    project: "TRK".into(),
                    number: 2,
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
    assert!(handed.key.is_none());

    let held = queue_pass(&store, 800_000).await;
    assert!(
        held.promoted.is_empty() && held.canceled.is_empty(),
        "{held:?}"
    );
    let resumed = resume(&store, owner()).await.unwrap();
    assert_eq!(resumed.held_runs, [handed.run.id]);
    let started = queue_pass(&store, 900_000).await;
    assert_eq!(started.promoted.len(), 1, "{started:?}");
}

#[tokio::test]
async fn an_agent_needs_the_right_to_manage_workflows_and_never_cancels_runs() {
    let (_dir, store) = world(0).await;
    let refused = pause(&store, bot(), "mine", false).await.unwrap_err();
    assert!(
        matches!(refused, StoreError::Rejected(Rejection::Forbidden(_))),
        "{refused}"
    );
    store
        .write(|tx| {
            tx.execute("UPDATE agent SET manage_workflows = 1", [])?;
            Ok(())
        })
        .await
        .unwrap();
    let refused = pause(&store, bot(), "mine", true).await.unwrap_err();
    assert!(refused.to_string().contains("only a person"), "{refused}");
    let paused = pause(&store, bot(), "mine", false).await.unwrap();
    assert_eq!(paused.workflow.paused.expect("paused").by_id, Some(3));
    assert!(
        resume(&store, bot())
            .await
            .unwrap()
            .workflow
            .paused
            .is_none()
    );
}

#[tokio::test]
async fn an_agent_resumes_only_a_pause_an_agent_made() {
    let (_dir, store) = world(0).await;
    store
        .write(|tx| {
            tx.execute("UPDATE agent SET manage_workflows = 1", [])?;
            Ok(())
        })
        .await
        .unwrap();
    let refused = |error: StoreError| {
        assert!(
            matches!(error, StoreError::Rejected(Rejection::Forbidden(_))),
            "{error}"
        );
        assert!(error.to_string().contains("only a person"), "{error}");
    };

    // A person's pause stays theirs when an agent pauses over it.
    pause(&store, owner(), "mine", false).await.unwrap();
    pause(&store, bot(), "other", false).await.unwrap();
    refused(resume(&store, bot()).await.unwrap_err());
    resume(&store, owner()).await.unwrap();

    // A person pausing over an agent's pause takes it over, once.
    pause(&store, bot(), "agent", false).await.unwrap();
    retitle(&store, "two").await;
    let taken = pause(&store, owner(), "stay", false).await.unwrap();
    let shown = taken.workflow.paused.expect("paused");
    assert_eq!(
        (shown.by.as_deref(), shown.reason.as_str()),
        (Some("owner"), "stay")
    );
    refused(resume(&store, bot()).await.unwrap_err());
    let events = "SELECT COUNT(*) FROM event WHERE kind = 'workflow.paused'";
    assert_eq!(number(&store, events).await, 3);
    // The resume still lists what changed since the agent's pause began.
    assert_eq!(resume(&store, owner()).await.unwrap().changes.len(), 1);

    // The workflow's own pause, also when it comes over an agent's.
    pause(&store, bot(), "agent", false).await.unwrap();
    for title in ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"] {
        retitle(&store, title).await;
    }
    run_engine(&store, 100).await;
    refused(resume(&store, bot()).await.unwrap_err());
    let resumed = resume(&store, owner()).await.unwrap();
    assert!(resumed.workflow.paused.is_none());
    assert_eq!(resumed.changes.len(), 10);
    let automatic = "SELECT COUNT(*) FROM event WHERE kind = 'workflow.paused'
                     AND json_extract(payload_json, '$.automatic') = 'burst'";
    assert_eq!(number(&store, automatic).await, 1);
}

#[tokio::test]
async fn a_paused_workflow_cannot_be_deleted_and_stays_paused_when_turned_off() {
    let (_dir, store) = world(0).await;
    pause(&store, owner(), "wait", false).await.unwrap();
    let off = store
        .write(|tx| workflows::set_enabled(tx, 60, &owner(), "TRK", "build", false))
        .await
        .unwrap();
    assert!(off.paused.is_some());
    let refused = store
        .write(|tx| workflows::delete_workflow(tx, 61, &owner(), "TRK", "build"))
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("resume it first"), "{refused}");
    assert_eq!(number(&store, QUEUED).await, 0);
}
