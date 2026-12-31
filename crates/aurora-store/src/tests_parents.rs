//! A card with subtasks: it is not built, it follows its subtasks, and a top
//! card is completed by the check of the whole.

use rusqlite::{Transaction, params};

use crate::agents::{self, NewAgent};
use crate::auth::{Principal, Role, Scope};
use crate::comments::{self, NewComment};
use crate::inbox::{self, Kind};
use crate::issues::{MoveTarget, NewIssue};
use crate::parents::{self, CheckStarter};
use crate::plans::{self, TaskState};
use crate::projects::StateType;
use crate::runs::{self, Created, Limits, NewRun, Outcome, RunReason, RunStatus};
use crate::tests_support::{issues, projects, test_actor};
use crate::workflow_plan::PlanVerdict;
use crate::{Rejection, Store, StoreError};

const TOP: i64 = 1;
const MIDDLE: i64 = 2;
const LEAF: i64 = 3;
const OTHER: i64 = 4;

fn request(agent_id: i64, number: i64, message: String) -> NewRun {
    NewRun {
        agent_id,
        project: "TRK".into(),
        number,
        reason: RunReason::Manual,
        trigger_event_id: None,
        message: Some(message),
        template_source: None,
        template_id: None,
        edited: true,
        boot_id: "boot".into(),
        failed: None,
        worktree_root: None,
        base_branch: None,
        comment_id: None,
        limits: Some(Limits {
            max_runs: 10,
            max_queued_per_agent: 10,
            max_queue_wait_ms: 0,
        }),
    }
}

struct Starter;

impl CheckStarter for Starter {
    fn start_check(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        agent_id: i64,
        _: &str,
        number: i64,
        message: String,
    ) -> Result<Created, StoreError> {
        let new = request(agent_id, number, message);
        runs::create_whole_check_run(tx, now, None, new, &crate::contexts::Pick::Auto)
    }
}

async fn column(store: &Store, state: StateType) -> i64 {
    store
        .read(move |c| crate::projects::list_columns(c, "TRK"))
        .await
        .unwrap()
        .into_iter()
        .find(|c| c.state_type == state)
        .unwrap()
        .id
}

/// TRK: a top card with a subtask that has one of its own, and a second
/// subtask; all in Backlog.
async fn world() -> (tempfile::TempDir, Store, i64) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let agent = store
        .write(|tx| {
            let actor = test_actor(tx);
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_issue_type(tx, 1, "TRK", "Task")?;
            let backlog = projects::list_columns(tx, "TRK")?
                .into_iter()
                .find(|c| c.state_type == StateType::Backlog)
                .map(|c| c.id);
            for (title, parent) in [
                ("top", None),
                ("middle", Some(TOP)),
                ("leaf", Some(MIDDLE)),
                ("other", Some(TOP)),
            ] {
                issues::create_issue(
                    tx,
                    2,
                    "TRK",
                    NewIssue {
                        title: title.into(),
                        column_id: backlog,
                        parent,
                        ..NewIssue::default()
                    },
                )?;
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
        .unwrap();
    (dir, store, agent)
}

async fn move_to(store: &Store, number: i64, state: StateType) {
    let column_id = column(store, state).await;
    store
        .write(move |tx| {
            let target = MoveTarget {
                column_id,
                ..MoveTarget::default()
            };
            issues::move_issue(tx, 10, "TRK", number, target).map(|_| ())
        })
        .await
        .unwrap();
}

async fn state(store: &Store, number: i64) -> StateType {
    store
        .read(move |c| {
            Ok(c.query_row(
                "SELECT c.state_type FROM issue i JOIN \"column\" c ON c.id = i.column_id
                 WHERE i.number = ?1",
                [number],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap()
}

async fn check(store: &Store) -> Option<TaskState> {
    store.read(|c| plans::check(c, "TRK", TOP)).await.unwrap()
}

/// The kinds of the card's signals in the inbox.
async fn waiting(store: &Store, number: i64) -> Vec<Kind> {
    store
        .read(move |c| inbox::items(c, 1_000, None, None))
        .await
        .unwrap()
        .into_iter()
        .find(|i| i.number == number)
        .map(|i| i.signals.iter().map(|s| s.kind).collect())
        .unwrap_or_default()
}

async fn build(store: &Store, agent: i64, number: i64) -> Result<(), StoreError> {
    store
        .write(move |tx| {
            let new = request(agent, number, "go".into());
            runs::create_run(tx, 20, None, new).map(|_| ())
        })
        .await
}

async fn step(store: &Store) -> Vec<Created> {
    store
        .write(|tx| parents::step(tx, 30, &Starter))
        .await
        .unwrap()
}

async fn finish(store: &Store, run: i64, verdict: Option<PlanVerdict>) {
    store
        .write(move |tx| {
            tx.execute(
                "UPDATE run SET status = 'running' WHERE id = ?1",
                params![run],
            )?;
            let mut outcome = Outcome::new(RunStatus::Succeeded);
            outcome.plan_verdict = verdict;
            runs::finish_run(tx, 40, None, run, outcome).map(|_| ())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_card_with_subtasks_is_not_built() {
    let (_dir, store, agent) = world().await;
    for number in [TOP, MIDDLE] {
        let refused = build(&store, agent, number).await;
        assert!(
            matches!(refused, Err(StoreError::Rejected(Rejection::Conflict(_)))),
            "{refused:?}"
        );
    }
    build(&store, agent, LEAF).await.unwrap();
}

#[tokio::test]
async fn a_parent_follows_its_subtasks() {
    let (_dir, store, _) = world().await;
    move_to(&store, LEAF, StateType::Started).await;
    assert_eq!(state(&store, MIDDLE).await, StateType::Started);
    assert_eq!(state(&store, TOP).await, StateType::Started);

    move_to(&store, LEAF, StateType::Unstarted).await;
    assert_eq!(state(&store, MIDDLE).await, StateType::Unstarted);
    assert_eq!(state(&store, TOP).await, StateType::Unstarted);

    // A card in the middle is completed with its last subtask; the top waits.
    move_to(&store, LEAF, StateType::Completed).await;
    assert_eq!(state(&store, MIDDLE).await, StateType::Completed);
    assert_eq!(state(&store, TOP).await, StateType::Started);
    assert_eq!(check(&store).await, Some(TaskState::NotStarted));
    move_to(&store, OTHER, StateType::Completed).await;
    assert_eq!(state(&store, TOP).await, StateType::Started);
}

#[tokio::test]
async fn an_agent_completes_no_card_with_subtasks() {
    let (_dir, store, _) = world().await;
    let column_id = column(&store, StateType::Completed).await;
    let refused = store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (77, 'bot', 'agent', 'agent')",
                [],
            )?;
            let agent = Principal {
                user_id: 77,
                role: Role::Agent,
                scope: Scope::Write,
            };
            let target = MoveTarget {
                column_id,
                ..MoveTarget::default()
            };
            crate::issues::move_issue(tx, 10, &agent, "TRK", TOP, target).map(|_| ())
        })
        .await;
    assert!(
        matches!(refused, Err(StoreError::Rejected(Rejection::Forbidden(_)))),
        "{refused:?}"
    );
}

#[tokio::test]
async fn the_whole_is_checked_once_and_a_passed_check_completes_the_top() {
    let (_dir, store, _) = world().await;
    move_to(&store, LEAF, StateType::Completed).await;
    assert!(step(&store).await.is_empty(), "a subtask is still open");
    move_to(&store, OTHER, StateType::Completed).await;

    // Nobody has built anything, and there is no planner that may work here
    // but the one still to be made: the last builder is nobody either.
    store
        .write(|tx| {
            tx.execute("UPDATE agent SET creates_tasks = 1", [])?;
            Ok(())
        })
        .await
        .unwrap();
    let started = step(&store).await;
    assert_eq!(started.len(), 1);
    assert_eq!(check(&store).await, Some(TaskState::Running));
    assert!(step(&store).await.is_empty(), "it is already going");

    finish(&store, started[0].run.id, Some(PlanVerdict::Ok)).await;
    step(&store).await;
    assert_eq!(state(&store, TOP).await, StateType::Completed);
    assert_eq!(check(&store).await, Some(TaskState::Done));

    // A rule can tell the finished whole from a finished subtask.
    let held = store
        .read(|c| {
            let condition = serde_json::json!({ "all": [
                { "field": "whole_card", "op": "eq", "value": true },
                { "field": "to_state_type", "op": "eq", "value": "completed" },
            ]});
            let mut held = Vec::new();
            for event in crate::events::read_events(c, 0, Some(500), &Default::default())? {
                if event.kind == "issue.moved"
                    && crate::automations::condition_holds(c, &condition, &event)?
                {
                    held.push(event.entity_id);
                }
            }
            Ok(held)
        })
        .await
        .unwrap();
    assert_eq!(held.len(), 1, "{held:?}");
}

#[tokio::test]
async fn a_card_whose_work_is_one_task_is_completed_without_a_check() {
    let (_dir, store, _) = world().await;
    move_to(&store, OTHER, StateType::Canceled).await;
    assert_eq!(check(&store).await, None, "none is to come");

    move_to(&store, LEAF, StateType::Completed).await;
    assert_eq!(state(&store, TOP).await, StateType::Completed);
    assert!(step(&store).await.is_empty());
    assert_eq!(check(&store).await, None);
    assert!(waiting(&store, TOP).await.is_empty());
}

#[tokio::test]
async fn a_single_subtask_split_in_two_is_checked_as_a_whole() {
    let (_dir, store, _) = world().await;
    move_to(&store, OTHER, StateType::Canceled).await;
    store
        .write(|tx| {
            let new = NewIssue {
                title: "second leaf".into(),
                parent: Some(MIDDLE),
                ..NewIssue::default()
            };
            issues::create_issue(tx, 5, "TRK", new).map(|_| ())
        })
        .await
        .unwrap();
    assert_eq!(check(&store).await, Some(TaskState::NotStarted));

    move_to(&store, LEAF, StateType::Completed).await;
    move_to(&store, OTHER + 1, StateType::Completed).await;
    assert_eq!(state(&store, TOP).await, StateType::Started);
}

#[tokio::test]
async fn a_check_already_asked_for_stands_when_one_task_is_left() {
    let (_dir, store, _) = world().await;
    move_to(&store, LEAF, StateType::Completed).await;
    move_to(&store, OTHER, StateType::Completed).await;
    move_to(&store, OTHER, StateType::Canceled).await;
    assert_eq!(state(&store, TOP).await, StateType::Started);
    assert_eq!(check(&store).await, Some(TaskState::NotStarted));
}

#[tokio::test]
async fn a_failed_check_keeps_the_card_open_until_the_tasks_change() {
    let (_dir, store, _) = world().await;
    store
        .write(|tx| {
            tx.execute("UPDATE agent SET creates_tasks = 1", [])?;
            Ok(())
        })
        .await
        .unwrap();
    move_to(&store, LEAF, StateType::Completed).await;
    move_to(&store, OTHER, StateType::Completed).await;
    let run = step(&store).await[0].run.id;
    let wrong = PlanVerdict::NeedsReplan("the basket is lost".into());
    finish(&store, run, Some(wrong)).await;
    assert!(step(&store).await.is_empty());
    assert_eq!(state(&store, TOP).await, StateType::Started);
    assert_eq!(check(&store).await, Some(TaskState::Waits));
    assert!(step(&store).await.is_empty(), "not tried again by itself");
    assert_eq!(waiting(&store, TOP).await, vec![Kind::CheckFailed]);

    move_to(&store, TOP, StateType::Completed).await;
    assert!(waiting(&store, TOP).await.is_empty(), "a person took it");
    move_to(&store, TOP, StateType::Started).await;

    move_to(&store, OTHER, StateType::Unstarted).await;
    assert_eq!(check(&store).await, Some(TaskState::NotStarted));
    assert!(waiting(&store, TOP).await.is_empty());
    move_to(&store, OTHER, StateType::Completed).await;
    assert_eq!(step(&store).await.len(), 1);
}

#[tokio::test]
async fn a_tree_nobody_can_check_says_so() {
    let (_dir, store, _) = world().await;
    store
        .write(|tx| {
            tx.execute("UPDATE agent SET enabled = 0", [])?;
            Ok(())
        })
        .await
        .unwrap();
    move_to(&store, LEAF, StateType::Completed).await;
    move_to(&store, OTHER, StateType::Completed).await;
    assert!(step(&store).await.is_empty());
    assert_eq!(check(&store).await, Some(TaskState::Waits));
    assert_eq!(state(&store, TOP).await, StateType::Started);
    assert_eq!(waiting(&store, TOP).await, vec![Kind::CheckFailed]);
}

#[tokio::test]
async fn the_comment_about_a_failed_check_answers_no_question() {
    let (_dir, store, _) = world().await;
    store
        .write(|tx| {
            tx.execute("UPDATE agent SET creates_tasks = 1", [])?;
            // The comment about a failed check is written in the owner's name.
            let owner = test_actor(tx).user_id;
            tx.execute("UPDATE user SET role = 'owner' WHERE id = ?1", [owner])?;
            Ok(())
        })
        .await
        .unwrap();
    move_to(&store, LEAF, StateType::Completed).await;
    move_to(&store, OTHER, StateType::Completed).await;
    let run = step(&store).await[0].run.id;
    store
        .write(move |tx| {
            tx.execute("UPDATE run SET status = 'running' WHERE id = ?1", [run])?;
            let mut outcome = Outcome::new(RunStatus::Succeeded);
            outcome.question = Some("Which shop?".into());
            runs::finish_run(tx, 25, None, run, outcome).map(|_| ())
        })
        .await
        .unwrap();
    step(&store).await;

    let comments: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM comment m JOIN user u ON u.id = m.author_id
                 WHERE u.kind = 'human' AND m.body LIKE '[Aurora] The check%'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(comments, 1, "written in the owner's name");
    assert_eq!(
        waiting(&store, TOP).await,
        vec![Kind::NeedsPerson, Kind::CheckFailed]
    );

    store
        .write(|tx| {
            let actor = test_actor(tx);
            let body = "The first one.".into();
            let new = NewComment { body, parent: None };
            comments::add_comment(tx, 50, &actor, "TRK", TOP, new).map(|_| ())
        })
        .await
        .unwrap();
    assert_eq!(waiting(&store, TOP).await, vec![Kind::CheckFailed]);
}
