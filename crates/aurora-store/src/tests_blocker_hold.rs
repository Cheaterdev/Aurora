//! The blocker hold: the wait, the start after the last blocker, work that is
//! not integrated yet, "Run anyway", a restart while waiting and the limits
//! around the queue.

use std::path::Path;

use crate::agents::{self, NewAgent};
use crate::areas;
use crate::auth::{Principal, Role, Scope};
use crate::issues::MoveTarget;
use crate::links::{self, LinkKind};
use crate::projects::{ProjectPatch, StateType};
use crate::runs::{
    self, Limits, NewRun, Outcome, RunReason, RunStatus, create_run, finish_run, queue_view,
    schedule,
};
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::{projects, test_actor};
use crate::{Store, invariants};

fn owner() -> Principal {
    Principal {
        user_id: crate::tests_support::TEST_USER_ID,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

fn limits() -> Limits {
    Limits {
        max_runs: 10,
        max_queued_per_agent: 1,
        max_queue_wait_ms: 0,
    }
}

/// TRK with issues 1-4; 1 and 2 block 3. Returns the agent.
async fn setup(store: &Store, repo: &Path) -> i64 {
    let repo = repo.display().to_string();
    store
        .write(move |tx| {
            let actor = test_actor(tx);
            projects::create_project(tx, 1, "TRK", "TRK", None)?;
            projects::create_issue_type(tx, 1, "TRK", "Task")?;
            crate::projects::update_project(
                tx,
                1,
                &actor,
                "TRK",
                ProjectPatch {
                    repo_path: Some(Some(repo)),
                    base_branch: Some(Some("main".into())),
                    ..ProjectPatch::default()
                },
            )?;
            let todo = projects::list_columns(tx, "TRK")?
                .into_iter()
                .find(|c| c.state_type == StateType::Unstarted)
                .map(|c| c.id);
            for n in 0..4 {
                issues::create_issue(
                    tx,
                    2,
                    "TRK",
                    NewIssue {
                        title: format!("task {n}"),
                        column_id: todo,
                        ..NewIssue::default()
                    },
                )?;
            }
            for blocker in [1, 2] {
                links::add_link(tx, 2, &actor, "TRK", blocker, 3, LinkKind::Blocks)?;
            }
            Ok(agents::create_agent(
                tx,
                3,
                &actor,
                NewAgent {
                    name: Some("builder".into()),
                    command: "x".into(),
                    projects: vec!["TRK".into()],
                    max_concurrent: Some(10),
                    ..NewAgent::default()
                },
            )?
            .id)
        })
        .await
        .unwrap()
}

async fn start(
    store: &Store,
    agent: i64,
    number: i64,
    reason: RunReason,
    root: &Path,
    at: i64,
) -> runs::Run {
    let root = root.display().to_string();
    store
        .write(move |tx| {
            Ok(create_run(
                tx,
                at,
                None,
                NewRun {
                    agent_id: agent,
                    project: "TRK".into(),
                    number,
                    reason,
                    trigger_event_id: None,
                    message: Some("hello".into()),
                    template_source: Some("inline".into()),
                    template_id: None,
                    edited: true,
                    boot_id: "boot-1".into(),
                    failed: None,
                    worktree_root: Some(root),
                    base_branch: None,
                    comment_id: None,
                    limits: Some(limits()),
                },
            )?
            .run)
        })
        .await
        .unwrap()
}

async fn pass_with(store: &Store, at: i64, limits: Limits) -> runs::Scheduled {
    store
        .write(move |tx| schedule(tx, at, "boot-2", None, &limits, true))
        .await
        .unwrap()
}

async fn pass(store: &Store, at: i64) -> usize {
    pass_with(store, at, limits()).await.promoted.len()
}

async fn mv(store: &Store, number: i64, state: StateType, at: i64) {
    store
        .write(move |tx| {
            let column_id = projects::list_columns(tx, "TRK")?
                .into_iter()
                .find(|c| c.state_type == state)
                .map(|c| c.id)
                .unwrap();
            crate::issues::move_issue(
                tx,
                at,
                &test_actor(tx),
                "TRK",
                number,
                MoveTarget {
                    column_id,
                    after: None,
                    before: None,
                    position: None,
                    skip_reason: None,
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn queued(store: &Store) -> Vec<(&'static str, String)> {
    store
        .read(|c| queue_view(c, None, None))
        .await
        .unwrap()
        .queued
        .into_iter()
        .map(|e| (e.waiting_on, e.reason))
        .collect()
}

fn blocked(reason: &str) -> Vec<(&'static str, String)> {
    vec![("blocked", reason.to_string())]
}

#[tokio::test]
async fn a_blocked_card_waits_and_starts_after_the_last_blocker_even_after_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let root = dir.path().join("data");
    let store = Store::open(&path).unwrap();
    let agent = setup(&store, &dir.path().join("repo")).await;
    let run = start(&store, agent, 3, RunReason::Assigned, &root, 10).await;
    assert_eq!(run.status, RunStatus::Queued);
    assert_eq!(queued(&store).await, blocked("blocked by TRK-1, TRK-2"));
    assert_eq!(pass(&store, 11).await, 0);

    mv(&store, 1, StateType::Completed, 12).await;
    assert_eq!(pass(&store, 13).await, 0);
    mv(&store, 2, StateType::Canceled, 14).await;
    assert_eq!(queued(&store).await, blocked("blocked by TRK-2 (canceled)"));
    assert_eq!(pass(&store, 15).await, 0);

    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(pass(&store, 16).await, 0, "still held after a restart");
    mv(&store, 2, StateType::Completed, 17).await;
    assert_eq!(pass(&store, 18).await, 1);
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
}

#[tokio::test]
async fn a_blocker_whose_change_is_not_integrated_still_holds() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let agent = setup(&store, &dir.path().join("repo")).await;
    let root = dir.path().join("data");
    let first = start(&store, agent, 1, RunReason::Assigned, &root, 10).await;
    assert_eq!(first.status, RunStatus::Starting);
    let waiting = start(&store, agent, 3, RunReason::Assigned, &root, 11).await;
    mv(&store, 1, StateType::Completed, 12).await;
    mv(&store, 2, StateType::Completed, 12).await;
    // Without integration a done card is done.
    let free = store.read(move |c| runs::start_gates(c, waiting.id)).await;
    assert!(free.unwrap().allowed());

    store
        .write(|tx| crate::integration::set_allowed(tx, 13, &owner(), "TRK", true))
        .await
        .unwrap();
    let reason = "blocked by TRK-1 (change not integrated yet)";
    assert_eq!(queued(&store).await, blocked(reason), "its run is going");

    store
        .write(move |tx| {
            finish_run(tx, 14, None, first.id, Outcome::new(RunStatus::Succeeded))?;
            tx.execute(
                "INSERT INTO change (issue_id, project_id, provider, identifier, state,
                                     created, updated)
                 SELECT issue_id, project_id, 'git', 'b', 'open', 14, 14 FROM run WHERE id = ?1",
                [first.id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(queued(&store).await, blocked(reason));
    assert_eq!(pass(&store, 15).await, 0);

    store
        .write(|tx| {
            let id: i64 = tx.query_row("SELECT id FROM change", [], |r| r.get(0))?;
            crate::changes::set_state(tx, 16, None, id, crate::changes::ChangeState::Integrated)
        })
        .await
        .unwrap();
    assert_eq!(pass(&store, 17).await, 1);
}

#[tokio::test]
async fn a_person_releases_a_blocked_run_and_an_agent_may_not() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let agent = setup(&store, &dir.path().join("repo")).await;
    let root = dir.path().join("data");
    let run = start(&store, agent, 3, RunReason::Manual, &root, 10).await;
    let as_agent = Principal {
        role: Role::Agent,
        ..owner()
    };
    let refused = store
        .write(move |tx| areas::override_hold(tx, 11, &as_agent, run.id))
        .await;
    assert!(refused.is_err());
    store
        .write(move |tx| areas::override_hold(tx, 12, &owner(), run.id))
        .await
        .unwrap();
    let lifted: Vec<String> = store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT json_extract(payload_json, '$.gate') FROM event
                 WHERE kind = 'gate.overridden'",
            )?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .await
        .unwrap();
    assert_eq!(lifted, ["blockers"]);
    assert_eq!(pass(&store, 13).await, 1);
}

#[tokio::test]
async fn mentions_are_answered_and_blocked_runs_hold_back_nobody() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let agent = setup(&store, &dir.path().join("repo")).await;
    let root = dir.path().join("data");
    store
        .write(|tx| {
            for number in [1, 3, 4] {
                areas::set_areas(tx, 5, &owner(), "TRK", number, &["crates".to_string()])?;
            }
            Ok(())
        })
        .await
        .unwrap();
    let waiting = start(&store, agent, 3, RunReason::Assigned, &root, 10).await;
    assert_eq!(waiting.status, RunStatus::Queued);
    // Its own blocker is not held by it, and it fills no queue place.
    let blocker = start(&store, agent, 1, RunReason::Assigned, &root, 11).await;
    assert_eq!(blocker.status, RunStatus::Starting);
    let other = start(&store, agent, 4, RunReason::Assigned, &root, 12).await;
    assert_eq!(other.status, RunStatus::Queued, "overlaps the blocker");
    store
        .write(move |tx| {
            runs::finish_run(tx, 13, None, blocker.id, Outcome::new(RunStatus::Canceled))?;
            runs::finish_run(tx, 13, None, waiting.id, Outcome::new(RunStatus::Canceled))?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(pass(&store, 14).await, 1);
    store
        .write(move |tx| {
            runs::finish_run(tx, 15, None, other.id, Outcome::new(RunStatus::Canceled))
        })
        .await
        .unwrap();
    let asked = start(&store, agent, 3, RunReason::Mentioned, &root, 16).await;
    assert_eq!(asked.status, RunStatus::Starting);
}

#[tokio::test]
async fn the_plan_check_and_triage_do_not_wait_for_blockers() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let agent = setup(&store, &dir.path().join("repo")).await;
    let root = dir.path().join("data");
    let check = start(&store, agent, 3, RunReason::Manual, &root, 10).await;
    store
        .write(move |tx| {
            tx.execute(
                "UPDATE run SET workflow_link = '' WHERE id = ?1",
                [check.id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(pass(&store, 11).await, 1);
    store
        .write(move |tx| {
            runs::finish_run(tx, 12, None, check.id, Outcome::new(RunStatus::Canceled))
        })
        .await
        .unwrap();

    let triage = start(&store, agent, 3, RunReason::Manual, &root, 13).await;
    assert_eq!(pass(&store, 14).await, 0);
    store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO workflow_firing (workflow_id, workflow_name, workflow_version,
                     link_key, project_id, issue_id, first_event_id, latest_event_id, created,
                     due, column_id, body_json, state, run_id)
                 SELECT 1, 'w', 1, 'l', project_id, issue_id, 1, 1, 13, 13, 1,
                        '{\"node\":{\"rights\":[\"read\",\"triage\"]}}', 'fired', id
                 FROM run WHERE id = ?1",
                [triage.id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(pass(&store, 15).await, 1);
}

#[tokio::test]
async fn time_spent_waiting_for_blockers_does_not_run_out_the_queue_wait() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let agent = setup(&store, &dir.path().join("repo")).await;
    let root = dir.path().join("data");
    start(&store, agent, 3, RunReason::Assigned, &root, 10).await;
    let short = Limits {
        max_queue_wait_ms: 100,
        ..limits()
    };
    assert!(pass_with(&store, 5_000, short).await.canceled.is_empty());
    mv(&store, 1, StateType::Completed, 6_000).await;
    mv(&store, 2, StateType::Completed, 6_000).await;
    let done = pass_with(&store, 6_001, short).await;
    assert!(done.canceled.is_empty());
    assert_eq!(done.promoted.len(), 1);
}
