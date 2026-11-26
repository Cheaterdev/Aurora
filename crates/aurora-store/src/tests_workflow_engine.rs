//! The workflow engine over the store, with the clock in the test's hands:
//! repeated events, the settle time and the look at the board when an action is
//! due. Runs against the real server are in the `aurora` crate's tests.

use rusqlite::Transaction;
use serde_json::json;

use crate::auth::{Principal, Role, Scope};
use crate::issues::{MoveTarget, NewIssue};
use crate::tests_support::{issues, projects};
use crate::workflow_engine::{self as engine, NodeStarter, StartNode};
use crate::workflows::{self, Draft};
use crate::{Store, StoreError, runs};

fn owner() -> Principal {
    Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

struct Starter;

impl NodeStarter for Starter {
    fn start_node(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        request: &StartNode<'_>,
    ) -> Result<runs::Created, StoreError> {
        let created = runs::create_run(
            tx,
            now,
            request.actor,
            runs::NewRun {
                agent_id: request.agent_id,
                project: request.project.to_string(),
                number: request.number,
                reason: runs::RunReason::Manual,
                trigger_event_id: Some(request.trigger_event_id),
                message: Some("go".into()),
                template_source: None,
                template_id: None,
                edited: false,
                boot_id: "boot".into(),
                failed: None,
                worktree_root: None,
                base_branch: None,
                comment_id: None,
                limits: None,
            },
        )?;
        engine::mark_run(tx, created.run.id, &request.mark)?;
        Ok(created)
    }
}

/// Project TRK, the agent `bot`, and an enabled workflow whose one link starts
/// it `settle` seconds after a card changes.
async fn world(settle: i64) -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(move |tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                     (1, 'owner', 'human', 'owner'),
                     (3, 'bot', 'agent', 'agent');",
            )?;
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            tx.execute(
                "INSERT INTO issue_type (project_id, name) SELECT id, 'Task' FROM project",
                [],
            )?;
            crate::agents::create_agent(
                tx,
                2,
                &owner(),
                crate::agents::NewAgent {
                    user_id: Some(3),
                    command: "agent".into(),
                    projects: vec!["TRK".into()],
                    ..Default::default()
                },
            )?;
            engine::register_consumer(tx, 3)?;
            let definition = json!({
                "name": "build",
                "budget": {"max_runs_per_day": 5},
                "nodes": [{"key": "build", "role": "Builder", "agent": "bot"}],
                "links": [{"key": "changed", "on": "issue.updated", "settle_seconds": settle,
                           "action": {"kind": "start_node"}, "to": "build"}]
            });
            workflows::create_workflow(tx, 4, &owner(), "TRK", Draft { definition })?;
            workflows::set_enabled(tx, 5, &owner(), "TRK", "build", true)?;
            issues::create_issue(
                tx,
                6,
                "TRK",
                NewIssue {
                    title: "one".into(),
                    ..NewIssue::default()
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
    (dir, store)
}

async fn retitle(store: &Store, title: &'static str) {
    store
        .write(move |tx| {
            issues::update_issue(
                tx,
                10,
                "TRK",
                1,
                crate::issues::IssuePatch {
                    title: Some(title.into()),
                    ..Default::default()
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

/// Steps until there is nothing more to do at `now`.
async fn run_engine(store: &Store, now: i64) {
    while store
        .write(move |tx| engine::step(tx, now, &Starter))
        .await
        .unwrap()
        .more
    {}
}

async fn number(store: &Store, sql: &'static str) -> i64 {
    store
        .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
        .await
        .unwrap()
}

const RUNS: &str = "SELECT COUNT(*) FROM run";
const FIRINGS: &str = "SELECT COUNT(*) FROM workflow_firing";

async fn state(store: &Store) -> (String, String) {
    store
        .read(|c| {
            Ok(
                c.query_row("SELECT state, reason FROM workflow_firing", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?,
            )
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_repeated_event_does_nothing_new() {
    let (_dir, store) = world(0).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    assert_eq!(number(&store, RUNS).await, 1);
    // Deliver the whole log again.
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
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(number(&store, FIRINGS).await, 1);
    assert_eq!(state(&store).await.0, "fired");
}

#[tokio::test]
async fn events_within_the_settle_time_make_one_action() {
    let (_dir, store) = world(120).await;
    retitle(&store, "two").await;
    run_engine(&store, 1_000).await;
    retitle(&store, "three").await;
    retitle(&store, "four").await;
    run_engine(&store, 60_000).await;
    assert_eq!(number(&store, RUNS).await, 0);
    // Due 120 s after the first event: the later ones do not move it.
    run_engine(&store, 121_000).await;
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(number(&store, FIRINGS).await, 1);
    assert_eq!(
        number(&store, "SELECT events FROM workflow_firing").await,
        3
    );
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM run r JOIN workflow_firing f ON f.run_id = r.id
             WHERE r.trigger_event_id = f.latest_event_id AND r.workflow_node = 'build'
               AND r.workflow_link = 'changed' AND r.workflow_round = 1"
        )
        .await,
        1
    );
}

/// The owner moves card 1 to the completed column.
async fn close(store: &Store) {
    store
        .write(|tx| {
            let done: i64 = tx.query_row(
                "SELECT id FROM \"column\" WHERE state_type = 'completed'",
                [],
                |r| r.get(0),
            )?;
            crate::issues::move_issue(
                tx,
                2_000,
                &owner(),
                "TRK",
                1,
                MoveTarget {
                    column_id: done,
                    ..MoveTarget::default()
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_card_closed_before_the_engine_read_the_event_is_skipped() {
    let (_dir, store) = world(0).await;
    retitle(&store, "two").await;
    close(&store).await;
    run_engine(&store, 200_000).await;
    assert_eq!(number(&store, RUNS).await, 0);
    let (state, reason) = state(&store).await;
    assert_eq!(state, "skipped_stale");
    assert!(reason.contains("a person closed"), "{reason}");
}

#[tokio::test]
async fn a_run_records_the_version_its_link_was_matched_in() {
    let (_dir, store) = world(120).await;
    retitle(&store, "two").await;
    run_engine(&store, 1_000).await;
    store
        .write(|tx| {
            let current = workflows::enabled_workflows(tx, "TRK")?.remove(0);
            let mut definition = serde_json::to_value(&current.definition)?;
            definition["description"] = json!("edited");
            workflows::update_workflow(
                tx,
                2_000,
                &owner(),
                "TRK",
                "build",
                workflows::Edit {
                    version: current.version,
                    definition,
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
    run_engine(&store, 200_000).await;
    assert_eq!(number(&store, "SELECT version FROM workflow").await, 2);
    assert_eq!(number(&store, "SELECT workflow_version FROM run").await, 1);
}

#[tokio::test]
async fn a_card_closed_during_the_settle_time_is_skipped() {
    let (_dir, store) = world(120).await;
    retitle(&store, "two").await;
    run_engine(&store, 1_000).await;
    close(&store).await;
    run_engine(&store, 200_000).await;
    assert_eq!(number(&store, RUNS).await, 0);
    let (state, reason) = state(&store).await;
    assert_eq!(state, "skipped_stale");
    assert!(reason.contains("moved or closed"), "{reason}");
}

#[tokio::test]
async fn a_run_ending_on_a_card_a_person_closed_starts_nothing() {
    let (_dir, store) = world(0).await;
    store
        .write(|tx| {
            let definition = json!({
                "name": "after",
                "budget": {"max_runs_per_day": 5},
                "round_limit": 3,
                "nodes": [{"key": "check", "role": "Checker", "agent": "bot"}],
                "links": [{"key": "ended", "on": "run.finished", "settle_seconds": 0,
                           "action": {"kind": "start_node"}, "to": "check"}]
            });
            workflows::create_workflow(tx, 20, &owner(), "TRK", Draft { definition })?;
            workflows::set_enabled(tx, 21, &owner(), "TRK", "after", true)?;
            let agent_id = tx.query_row("SELECT id FROM agent", [], |r| r.get(0))?;
            let run = runs::create_run(
                tx,
                22,
                None,
                runs::NewRun {
                    agent_id,
                    project: "TRK".into(),
                    number: 1,
                    reason: runs::RunReason::Manual,
                    trigger_event_id: None,
                    message: Some("go".into()),
                    template_source: None,
                    template_id: None,
                    edited: false,
                    boot_id: "boot".into(),
                    failed: None,
                    worktree_root: None,
                    base_branch: None,
                    comment_id: None,
                    limits: None,
                },
            )?;
            let done: i64 = tx.query_row(
                "SELECT id FROM \"column\" WHERE state_type = 'completed'",
                [],
                |r| r.get(0),
            )?;
            crate::issues::move_issue(
                tx,
                23,
                &owner(),
                "TRK",
                1,
                MoveTarget {
                    column_id: done,
                    ..MoveTarget::default()
                },
            )?;
            runs::finish_run(
                tx,
                24,
                None,
                run.run.id,
                runs::Outcome::new(runs::RunStatus::Succeeded),
            )?;
            Ok(())
        })
        .await
        .unwrap();
    run_engine(&store, 100).await;
    assert_eq!(number(&store, RUNS).await, 1);
    let (state, reason) = state(&store).await;
    assert_eq!(state, "skipped_stale");
    assert!(reason.contains("a person closed"), "{reason}");
}

#[tokio::test]
async fn a_workflow_turned_off_during_the_settle_time_does_not_act() {
    let (_dir, store) = world(120).await;
    retitle(&store, "two").await;
    run_engine(&store, 1_000).await;
    store
        .write(|tx| workflows::set_enabled(tx, 2_000, &owner(), "TRK", "build", false))
        .await
        .unwrap();
    run_engine(&store, 200_000).await;
    assert_eq!(number(&store, RUNS).await, 0);
    assert_eq!(state(&store).await.0, "skipped_stale");
}
