//! Migration 0022 and retention: what may be pruned, what never is, and that
//! the checks still notice a lost event.

use rusqlite::Connection;
use serde_json::json;

use crate::agents::{self, NewAgent};
use crate::events::{self, Start};
use crate::invariants;
use crate::retention::{self, PRUNE_BATCH};
use crate::runs::{NewRun, Outcome, RunReason, RunStatus, create_run, finish_run, mark_running};
use crate::snapshot;
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::{projects, test_actor};
use crate::{Store, now_millis};

async fn world() -> (tempfile::TempDir, Store, i64) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let agent = store
        .write(|tx| {
            let actor = test_actor(tx);
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_issue_type(tx, 1, "TRK", "Task")?;
            issues::create_issue(
                tx,
                2,
                "TRK",
                NewIssue {
                    title: "one".into(),
                    ..NewIssue::default()
                },
            )?;
            let agent = agents::create_agent(
                tx,
                3,
                &actor,
                NewAgent {
                    name: Some("bot".into()),
                    command: "x".into(),
                    projects: vec!["TRK".into()],
                    ..NewAgent::default()
                },
            )?;
            Ok(agent.id)
        })
        .await
        .unwrap();
    (dir, store, agent)
}

fn new_run(agent: i64) -> NewRun {
    NewRun {
        agent_id: agent,
        project: "TRK".into(),
        number: 1,
        reason: RunReason::Assigned,
        trigger_event_id: None,
        message: Some("hello".into()),
        template_source: Some("builtin".into()),
        template_id: None,
        edited: false,
        boot_id: "boot-1".into(),
        failed: None,
        worktree_root: None,
        base_branch: None,
        comment_id: None,
        limits: None,
    }
}

async fn count_kind(store: &Store, kind: &'static str) -> i64 {
    store
        .read(move |c| {
            Ok(
                c.query_row("SELECT COUNT(*) FROM event WHERE kind = ?1", [kind], |r| {
                    r.get(0)
                })?,
            )
        })
        .await
        .unwrap()
}

async fn event_count(store: &Store) -> i64 {
    store
        .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM event", [], |r| r.get(0))?))
        .await
        .unwrap()
}

async fn all_checks_pass(store: &Store) {
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
}

async fn ack_everything(store: &Store) {
    store
        .write(|tx| {
            events::register_consumer(tx, 5, "runner", Start::Beginning)?;
            let newest: i64 = tx.query_row("SELECT MAX(id) FROM event", [], |r| r.get(0))?;
            events::ack(tx, 6, "runner", newest)?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn old_operational_events_go_and_everything_else_stays() {
    let (_dir, store, agent) = world().await;
    let created = store
        .write(move |tx| create_run(tx, 10, None, new_run(agent)))
        .await
        .unwrap();
    let id = created.run.id;
    store
        .write(move |tx| mark_running(tx, 11, id, 1))
        .await
        .unwrap();
    store
        .write(move |tx| finish_run(tx, 12, None, id, Outcome::new(RunStatus::Succeeded)))
        .await
        .unwrap();
    store
        .write(|tx| {
            snapshot::record_event(tx, "backup.drill_passed", &json!({}))?;
            snapshot::record_event(tx, "backup.failed", &json!({ "reason": "x" }))
        })
        .await
        .unwrap();
    ack_everything(&store).await;
    let before = event_count(&store).await;

    // The backup events are as new as now: too young for a one-hour limit.
    // run.started has the time 11: old.
    let now = now_millis();
    let removed = store
        .write(move |tx| retention::prune_events(tx, now, 3_600_000, PRUNE_BATCH))
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert_eq!(count_kind(&store, "run.started").await, 0);
    assert_eq!(count_kind(&store, "backup.failed").await, 1);
    all_checks_pass(&store).await;

    // Far in the future everything prunable is old.
    let removed = store
        .write(move |tx| retention::prune_events(tx, now + 10_000_000, 3_600_000, PRUNE_BATCH))
        .await
        .unwrap();
    assert_eq!(removed, 1, "the newest event always stays");
    for kept in [
        "run.created",
        "run.finished",
        "issue.created",
        "agent.created",
        "project.created",
    ] {
        assert_eq!(count_kind(&store, kept).await, 1, "{kept} must stay");
    }
    assert_eq!(event_count(&store).await, before - 2);
    let total = store.read(retention::pruned_total).await.unwrap();
    assert_eq!(total, 2);
    all_checks_pass(&store).await;
    store.close().await;
}

#[tokio::test]
async fn the_started_event_of_a_run_that_is_still_going_stays() {
    let (_dir, store, agent) = world().await;
    let created = store
        .write(move |tx| create_run(tx, 10, None, new_run(agent)))
        .await
        .unwrap();
    let id = created.run.id;
    store
        .write(move |tx| mark_running(tx, 11, id, 1))
        .await
        .unwrap();
    ack_everything(&store).await;
    let removed = store
        .write(|tx| retention::prune_events(tx, now_millis(), 0, PRUNE_BATCH))
        .await
        .unwrap();
    assert_eq!(removed, 0);
    assert_eq!(count_kind(&store, "run.started").await, 1);
    all_checks_pass(&store).await;
    store.close().await;
}

#[tokio::test]
async fn an_event_a_consumer_has_not_acknowledged_is_never_pruned() {
    let (_dir, store, _agent) = world().await;
    store
        .write(|tx| {
            snapshot::record_event(tx, "backup.failed", &json!({}))?;
            snapshot::record_event(tx, "backup.failed", &json!({}))
        })
        .await
        .unwrap();
    store
        .write(|tx| events::register_consumer(tx, 5, "slow", Start::Beginning))
        .await
        .unwrap();
    let removed = store
        .write(|tx| retention::prune_events(tx, now_millis() + 1_000_000, 0, PRUNE_BATCH))
        .await
        .unwrap();
    assert_eq!(removed, 0);
    let newest = store
        .read(|c| Ok(c.query_row("SELECT MAX(id) FROM event", [], |r| r.get::<_, i64>(0))?))
        .await
        .unwrap();
    store
        .write(move |tx| events::ack(tx, 6, "slow", newest))
        .await
        .unwrap();
    let removed = store
        .write(|tx| retention::prune_events(tx, now_millis() + 1_000_000, 0, PRUNE_BATCH))
        .await
        .unwrap();
    assert_eq!(removed, 1);
    all_checks_pass(&store).await;
    store.close().await;
}

#[tokio::test]
async fn the_log_is_still_append_only_outside_retention() {
    let (_dir, store, _agent) = world().await;
    let err = store
        .write(|tx| Ok(tx.execute("DELETE FROM event", [])?))
        .await;
    assert!(err.is_err(), "a plain delete must still be refused");
    let gate: i64 = store
        .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM retention_gate", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert_eq!(gate, 0, "the gate does not outlive its transaction");
    store.close().await;
}

#[tokio::test]
async fn an_event_lost_without_a_record_is_still_noticed() {
    let (dir, store, _agent) = world().await;
    store
        .write(|tx| snapshot::record_event(tx, "backup.failed", &json!({})))
        .await
        .unwrap();
    store.close().await;
    let conn = Connection::open(dir.path().join("test.db")).unwrap();
    conn.execute_batch(
        "DROP TRIGGER event_no_delete; DELETE FROM event WHERE kind = 'backup.failed';",
    )
    .unwrap();
    let report = invariants::check(&conn);
    let check = report.get("events.ids").unwrap();
    assert!(!check.ok, "{}", check.details);
    conn.execute_batch(
        "INSERT INTO event_pruned (at, count, first_id, last_id) VALUES (1, 1, 1, 1);",
    )
    .unwrap();
    assert!(invariants::check(&conn).get("events.ids").unwrap().ok);
}

#[tokio::test]
async fn a_transcript_is_marked_removed_only_for_a_finished_run() {
    let (_dir, store, agent) = world().await;
    let created = store
        .write(move |tx| create_run(tx, 10, None, new_run(agent)))
        .await
        .unwrap();
    let id = created.run.id;
    let marked = store
        .write(move |tx| retention::mark_transcript_removed(tx, id, 50))
        .await
        .unwrap();
    assert!(!marked, "an active run keeps its transcript");
    store
        .write(move |tx| finish_run(tx, 20, None, id, Outcome::new(RunStatus::Failed)))
        .await
        .unwrap();
    let listed = store.read(retention::transcript_candidates).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].run_id, id);
    let marked = store
        .write(move |tx| retention::mark_transcript_removed(tx, id, 50))
        .await
        .unwrap();
    assert!(marked);
    let again = store
        .write(move |tx| retention::mark_transcript_removed(tx, id, 60))
        .await
        .unwrap();
    assert!(!again, "marking twice changes nothing");
    assert!(
        store
            .read(retention::transcript_candidates)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.read(retention::removed_transcripts).await.unwrap(),
        [id]
    );
    all_checks_pass(&store).await;
    store.close().await;
}

#[tokio::test]
async fn compacting_returns_free_pages_and_leaves_the_data_intact() {
    let (_dir, store, _agent) = world().await;
    store
        .write(|tx| {
            tx.execute_batch("CREATE TABLE junk (b BLOB);")?;
            for _ in 0..200 {
                tx.execute("INSERT INTO junk VALUES (zeroblob(20000))", [])?;
            }
            Ok(())
        })
        .await
        .unwrap();
    store
        .write(|tx| Ok(tx.execute("DELETE FROM junk", [])?))
        .await
        .unwrap();
    let (before, after) = store.compact().await.unwrap();
    assert!(after < before, "{after} should be below {before}");
    all_checks_pass(&store).await;
    store.close().await;
}
