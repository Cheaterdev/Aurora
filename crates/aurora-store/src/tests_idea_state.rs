//! The idea state: nothing on or under an idea is started or built, and only a
//! person moves a card out of it.

use crate::agents::{self, NewAgent};
use crate::auth::{Principal, Role, Scope};
use crate::cycles::{self, NewCycle};
use crate::issues::{IssuePatch, MoveTarget, NewIssue};
use crate::projects::StateType;
use crate::runs::{self, Limits, NewRun, RunReason, RunStatus};
use crate::tests_support::{issues, projects, test_actor};
use crate::{Rejection, Store, StoreError, invariants};

const PARENT: i64 = 1;
const CHILD: i64 = 2;
const GRANDCHILD: i64 = 3;
const LOOSE: i64 = 4;

fn agent_actor() -> Principal {
    Principal {
        user_id: 77,
        role: Role::Agent,
        scope: Scope::Write,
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

/// TRK: an idea with a child and a grandchild in Todo, and a card of its own.
async fn world() -> (tempfile::TempDir, Store, i64) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let agent = store
        .write(|tx| {
            let actor = test_actor(tx);
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (77, 'planner', 'agent', 'agent')",
                [],
            )?;
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_issue_type(tx, 1, "TRK", "Task")?;
            crate::projects::create_column(tx, 1, &actor, "TRK", "Idea", StateType::Idea)?;
            let columns = projects::list_columns(tx, "TRK")?;
            let of = |state| columns.iter().find(|c| c.state_type == state).map(|c| c.id);
            let (idea, todo) = (of(StateType::Idea), of(StateType::Unstarted));
            for (title, column_id, parent) in [
                ("idea", idea, None),
                ("child", todo, Some(PARENT)),
                ("grandchild", todo, Some(CHILD)),
                ("loose", todo, None),
            ] {
                issues::create_issue(
                    tx,
                    2,
                    "TRK",
                    NewIssue {
                        title: title.into(),
                        column_id,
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

async fn move_to(
    store: &Store,
    actor: Option<Principal>,
    number: i64,
    state: StateType,
) -> Result<(), StoreError> {
    let column_id = column(store, state).await;
    store
        .write(move |tx| {
            let actor = actor.unwrap_or_else(|| test_actor(tx));
            let target = MoveTarget {
                column_id,
                ..MoveTarget::default()
            };
            crate::issues::move_issue(tx, 10, &actor, "TRK", number, target).map(|_| ())
        })
        .await
}

async fn set_parent(
    store: &Store,
    actor: Option<Principal>,
    number: i64,
    parent: Option<i64>,
) -> Result<(), StoreError> {
    store
        .write(move |tx| {
            let actor = actor.unwrap_or_else(|| test_actor(tx));
            let patch = IssuePatch {
                parent: Some(parent),
                ..IssuePatch::default()
            };
            crate::issues::update_issue(tx, 11, &actor, "TRK", number, patch).map(|_| ())
        })
        .await
}

async fn start(
    store: &Store,
    agent: i64,
    number: i64,
    reason: RunReason,
) -> Result<runs::Run, StoreError> {
    store
        .write(move |tx| {
            let new = NewRun {
                agent_id: agent,
                project: "TRK".into(),
                number,
                reason,
                trigger_event_id: None,
                message: Some("go".into()),
                template_source: None,
                template_id: None,
                edited: true,
                boot_id: "boot".into(),
                failed: None,
                worktree_root: None,
                base_branch: None,
                comment_id: None,
                limits: Some(Limits {
                    max_runs: 0,
                    max_queued_per_agent: 10,
                    max_queue_wait_ms: 0,
                }),
            };
            Ok(runs::create_run(tx, 12, None, new)?.run)
        })
        .await
}

fn why(result: Result<impl std::fmt::Debug, StoreError>) -> Rejection {
    match result {
        Err(StoreError::Rejected(rejection)) => rejection,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn says_idea(rejection: Rejection) {
    match rejection {
        Rejection::Conflict(why) => assert!(why.contains("TRK-1 is still an idea"), "{why}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn only_a_person_moves_a_card_out_of_the_idea_state() {
    let (_dir, store, _) = world().await;
    for state in [
        StateType::Backlog,
        StateType::Unstarted,
        StateType::Started,
        StateType::Completed,
        StateType::Canceled,
    ] {
        let refused = why(move_to(&store, Some(agent_actor()), PARENT, state).await);
        assert!(matches!(refused, Rejection::Forbidden(_)), "{refused:?}");
    }
    move_to(&store, None, PARENT, StateType::Backlog)
        .await
        .unwrap();
    // The person's move approved the tree.
    move_to(&store, Some(agent_actor()), GRANDCHILD, StateType::Started)
        .await
        .unwrap();
    store.close().await;
}

#[tokio::test]
async fn nothing_under_an_idea_is_moved_or_created_into_work() {
    let (_dir, store, _) = world().await;
    for number in [CHILD, GRANDCHILD] {
        for state in [StateType::Started, StateType::Completed] {
            says_idea(why(move_to(&store, None, number, state).await));
            says_idea(why(
                move_to(&store, Some(agent_actor()), number, state).await
            ));
        }
        // Planning still sorts the tasks.
        move_to(&store, Some(agent_actor()), number, StateType::Backlog)
            .await
            .unwrap();
    }
    let started = column(&store, StateType::Started).await;
    let made = store
        .write(move |tx| {
            let new = NewIssue {
                title: "late".into(),
                column_id: Some(started),
                parent: Some(CHILD),
                ..NewIssue::default()
            };
            issues::create_issue(tx, 9, "TRK", new)
        })
        .await;
    says_idea(why(made));
    store.close().await;
}

#[tokio::test]
async fn an_agent_cannot_take_a_task_out_from_under_an_idea() {
    let (_dir, store, _) = world().await;
    for parent in [None, Some(LOOSE)] {
        let refused = why(set_parent(&store, Some(agent_actor()), CHILD, parent).await);
        assert!(matches!(refused, Rejection::Forbidden(_)), "{refused:?}");
    }
    // Moving it within the tree and putting a card under the idea are planning.
    set_parent(&store, Some(agent_actor()), GRANDCHILD, Some(PARENT))
        .await
        .unwrap();
    set_parent(&store, Some(agent_actor()), LOOSE, Some(PARENT))
        .await
        .unwrap();
    set_parent(&store, None, CHILD, None).await.unwrap();
    move_to(&store, None, CHILD, StateType::Started)
        .await
        .unwrap();
    store.close().await;
}

#[tokio::test]
async fn no_run_starts_on_an_idea_or_under_it() {
    let (_dir, store, agent) = world().await;
    for number in [PARENT, CHILD, GRANDCHILD] {
        for reason in [RunReason::Assigned, RunReason::Mentioned, RunReason::Manual] {
            says_idea(why(start(&store, agent, number, reason).await));
        }
    }
    start(&store, agent, LOOSE, RunReason::Manual)
        .await
        .unwrap();
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
    store.close().await;
}

#[tokio::test]
async fn a_waiting_run_is_canceled_when_its_card_goes_under_an_idea() {
    let (_dir, store, agent) = world().await;
    let run = start(&store, agent, LOOSE, RunReason::Manual)
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Queued);
    set_parent(&store, None, LOOSE, Some(PARENT)).await.unwrap();
    let pass = store
        .write(|tx| {
            let limits = Limits {
                max_runs: 10,
                max_queued_per_agent: 10,
                max_queue_wait_ms: 0,
            };
            runs::schedule(tx, 20, "boot", None, &limits, true)
        })
        .await
        .unwrap();
    assert!(pass.promoted.is_empty());
    assert_eq!(pass.canceled.len(), 1);
    assert!(pass.canceled[0].1.contains("still an idea"));
    store.close().await;
}

#[tokio::test]
async fn a_card_at_work_or_in_a_cycle_does_not_become_an_idea() {
    let (_dir, store, agent) = world().await;
    let conflicts = |refused: Rejection| {
        assert!(matches!(refused, Rejection::Conflict(_)), "{refused:?}");
    };
    store
        .write(move |tx| {
            let actor = test_actor(tx);
            let new = NewCycle {
                name: "one".into(),
                ..NewCycle::default()
            };
            let cycle = cycles::create_cycle(tx, 4, &actor, "TRK", new)?.id;
            cycles::set_card_cycle(tx, 5, &actor, "TRK", LOOSE, Some(cycle))?;
            // The idea and its tree join no cycle.
            for number in [PARENT, CHILD] {
                let refused = cycles::set_card_cycle(tx, 6, &actor, "TRK", number, Some(cycle));
                assert!(refused.is_err(), "TRK-{number} joined");
            }
            Ok(())
        })
        .await
        .unwrap();
    conflicts(why(move_to(&store, None, LOOSE, StateType::Idea).await));
    conflicts(why(set_parent(&store, None, LOOSE, Some(PARENT)).await));

    move_to(&store, None, PARENT, StateType::Backlog)
        .await
        .unwrap();
    move_to(&store, None, GRANDCHILD, StateType::Started)
        .await
        .unwrap();
    conflicts(why(move_to(&store, None, PARENT, StateType::Idea).await));
    move_to(&store, None, GRANDCHILD, StateType::Unstarted)
        .await
        .unwrap();
    let run = start(&store, agent, GRANDCHILD, RunReason::Manual)
        .await
        .unwrap();
    store
        .write(move |tx| {
            tx.execute("UPDATE run SET status = 'running' WHERE id = ?1", [run.id])?;
            Ok(())
        })
        .await
        .unwrap();
    conflicts(why(move_to(&store, None, PARENT, StateType::Idea).await));
    store.close().await;
}

#[tokio::test]
async fn an_older_database_accepts_an_idea_column() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old = Store::open_at_version(&path, 130).unwrap();
    old.write(|tx| {
        let actor = test_actor(tx);
        projects::create_project(tx, 1, "TRK", "T", None)?;
        let refused = crate::projects::create_column(tx, 2, &actor, "TRK", "Idea", StateType::Idea);
        assert!(refused.is_err(), "the old schema knows no idea columns");
        Ok(())
    })
    .await
    .unwrap();
    old.close().await;

    let store = Store::open(&path).unwrap();
    store
        .write(|tx| {
            let actor = test_actor(tx);
            crate::projects::create_column(tx, 3, &actor, "TRK", "Idea", StateType::Idea)?;
            Ok(())
        })
        .await
        .unwrap();
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
    store.close().await;
}
