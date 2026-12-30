//! Cycles that hold trees of cards, with fake agents and no server.

use rusqlite::Transaction;

use crate::auth::{Principal, Role, Scope};
use crate::coordinator::{self, Change, Request, Starter, State};
use crate::cycle_check::{self, ProblemKind};
use crate::cycles::{self, CycleState, NewCycle};
use crate::issues::{self, IssuePatch, MoveTarget, NewIssue};
use crate::links::{self, LinkKind};
use crate::projects::StateType;
use crate::runs::{self, Limits};
use crate::tests_support::projects;
use crate::{Store, StoreError, invariants};

const NOW: i64 = 1_000;

fn owner() -> Principal {
    Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

struct Fake;

impl Starter for Fake {
    fn start(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        request: &Request<'_>,
    ) -> Result<runs::Created, StoreError> {
        runs::create_run(
            tx,
            now,
            Some(request.actor),
            runs::NewRun {
                agent_id: request.agent_id,
                project: request.project.to_string(),
                number: request.number,
                reason: runs::RunReason::Assigned,
                trigger_event_id: request.trigger_event_id,
                message: Some("go".into()),
                template_source: None,
                template_id: None,
                edited: false,
                boot_id: "boot".into(),
                failed: None,
                worktree_root: None,
                base_branch: None,
                comment_id: None,
                limits: Some(Limits::default()),
            },
        )
    }
}

/// A card given to the team `bot` under `parent`.
fn card(tx: &Transaction<'_>, parent: Option<i64>) -> Result<i64, StoreError> {
    let number = issues::create_issue(
        tx,
        4,
        &owner(),
        "TRK",
        NewIssue {
            title: "card".into(),
            description: Some("do it".into()),
            parent,
            ..NewIssue::default()
        },
    )?
    .issue
    .number;
    let patch = IssuePatch {
        assignee_id: Some(Some(3)),
        ..IssuePatch::default()
    };
    issues::update_issue(tx, 4, &owner(), "TRK", number, patch)?;
    Ok(number)
}

/// Project TRK with cycles 1 and 2 and this tree, where branch 2 blocks
/// branch 3 and card 4 blocks card 5:
///
/// ```text
/// 1 ─┬─ 2 ─┬─ 4
///    │     └─ 5
///    └─ 3 ─── 6
/// ```
async fn world() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(|tx| {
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
                    on_assign: Some(false),
                    ..Default::default()
                },
            )?;
            for name in ["One", "Two"] {
                let new = NewCycle {
                    name: name.into(),
                    ..NewCycle::default()
                };
                cycles::create_cycle(tx, 3, &owner(), "TRK", new)?;
            }
            for parent in [None, Some(1), Some(1), Some(2), Some(2), Some(3)] {
                card(tx, parent)?;
            }
            links::add_link(tx, 6, &owner(), "TRK", 2, 3, LinkKind::Blocks)?;
            links::add_link(tx, 6, &owner(), "TRK", 4, 5, LinkKind::Blocks)?;
            coordinator::register_consumer(tx, 8)
        })
        .await
        .unwrap();
    (dir, store)
}

async fn put(store: &Store, number: i64, cycle: Option<i64>) {
    store
        .write(move |tx| {
            cycles::set_card_cycle(tx, NOW, &owner(), "TRK", number, cycle).map(|_| ())
        })
        .await
        .unwrap();
}

async fn state(store: &Store, cycle: i64, to: CycleState) {
    store
        .write(move |tx| cycles::set_cycle_state(tx, NOW, &owner(), "TRK", cycle, to).map(|_| ()))
        .await
        .unwrap();
}

async fn members(store: &Store, cycle: i64) -> Vec<i64> {
    store
        .read(move |c| {
            Ok(cycles::cycle_cards(c, cycle)?
                .into_iter()
                .map(|card| card.number)
                .collect())
        })
        .await
        .unwrap()
}

/// The numbers of the cards a run was made for since the last call.
async fn wake(store: &Store, seen: &mut usize) -> Vec<i64> {
    loop {
        let step = store
            .write(|tx| coordinator::step(tx, NOW, &Fake))
            .await
            .unwrap();
        if !step.more && step.started.is_empty() {
            break;
        }
    }
    let all: Vec<i64> = store
        .read(|c| {
            Ok(c.prepare(
                "SELECT i.number FROM run r JOIN issue i ON i.id = r.issue_id ORDER BY r.id",
            )?
            .query_map([], |r| r.get(0))?
            .collect::<Result<_, _>>()?)
        })
        .await
        .unwrap();
    let new = all[*seen..].to_vec();
    *seen = all.len();
    new
}

fn move_to(tx: &Transaction<'_>, number: i64, state: StateType) -> Result<(), StoreError> {
    let column_id = tx.query_row(
        "SELECT id FROM \"column\" WHERE state_type = ?1 ORDER BY position LIMIT 1",
        [state],
        |r| r.get(0),
    )?;
    let to = MoveTarget {
        column_id,
        ..MoveTarget::default()
    };
    issues::move_issue(tx, NOW, &owner(), "TRK", number, to)?;
    Ok(())
}

/// Ends the card's run and moves it to Done.
async fn finish(store: &Store, number: i64) {
    store
        .write(move |tx| {
            tx.execute(
                "UPDATE run SET status = 'succeeded', finished = ?1
                 WHERE issue_id = (SELECT id FROM issue WHERE number = ?2)",
                [NOW, number],
            )?;
            move_to(tx, number, StateType::Completed)
        })
        .await
        .unwrap();
}

async fn replay_agrees_on_cycle_cards(store: &Store) {
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    let failed = format!("{:?}", report.failed());
    assert!(!failed.contains("cycle card"), "{failed}");
}

#[tokio::test]
async fn a_top_card_brings_its_tree_which_is_built_in_dependency_order() {
    let (_dir, store) = world().await;
    put(&store, 1, Some(1)).await;
    assert_eq!(members(&store, 1).await, [1, 2, 3, 4, 5, 6]);
    state(&store, 1, CycleState::Open).await;
    store
        .write(|tx| {
            let change = Change {
                state: Some(State::On),
                ..Change::default()
            };
            coordinator::set(tx, NOW, &owner(), "TRK", change).map(|_| ())
        })
        .await
        .unwrap();
    let mut seen = 0;
    assert_eq!(wake(&store, &mut seen).await, [4]);

    // Found during the build: it joins the tree's cycle by itself.
    let late = store.write(|tx| card(tx, Some(3))).await.unwrap();
    assert_eq!(members(&store, 1).await, [1, 2, 3, 4, 5, 6, late]);
    // It waits for what its branch waits for, in the queue too.
    assert_eq!(wake(&store, &mut seen).await, Vec::<i64>::new());
    let held = store
        .read(move |c| {
            use crate::gates::{Gate, Operation, Subject, Verdict};
            let issue_id = c.query_row("SELECT id FROM issue WHERE number = ?1", [late], |r| {
                r.get(0)
            })?;
            let subject = Subject::Issue {
                project_id: 1,
                issue_id,
            };
            Ok(
                match crate::blocker_hold::BlockerHold.check(c, Operation::StartRun, &subject)? {
                    Verdict::Block(block) => Some(block.reason),
                    _ => None,
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(held.as_deref(), Some("blocked by TRK-2"));

    finish(&store, 4).await;
    assert_eq!(wake(&store, &mut seen).await, [5]);
    finish(&store, 5).await;
    let mut both = wake(&store, &mut seen).await;
    both.sort_unstable();
    assert_eq!(both, [6, late]);
    replay_agrees_on_cycle_cards(&store).await;
}

#[tokio::test]
async fn a_branch_can_be_added_alone_and_the_check_follows_what_it_waits_for() {
    let (_dir, store) = world().await;
    put(&store, 2, Some(1)).await;
    assert_eq!(members(&store, 1).await, [2, 4, 5]);
    // The card above it need not be there.
    let check = store
        .read(|c| cycle_check::check(c, "TRK", 1))
        .await
        .unwrap();
    assert!(check.ready, "{}", check.text());

    put(&store, 3, Some(2)).await;
    assert_eq!(members(&store, 2).await, [3, 6]);
    let check = store
        .read(|c| cycle_check::check(c, "TRK", 2))
        .await
        .unwrap();
    let needed: Vec<i64> = check.proposals.iter().map(|p| p.number).collect();
    assert_eq!(needed, [2], "{}", check.text());

    // The top card takes both branches to its own cycle, and out again.
    put(&store, 1, Some(1)).await;
    assert_eq!(members(&store, 1).await, [1, 2, 3, 4, 5, 6]);
    assert!(members(&store, 2).await.is_empty());
    put(&store, 1, None).await;
    assert!(members(&store, 1).await.is_empty());
    replay_agrees_on_cycle_cards(&store).await;
}

#[tokio::test]
async fn a_circle_through_the_tree_is_reported() {
    let (_dir, store) = world().await;
    store
        .write(|tx| {
            // 4 waits for 6, whose branch waits for the branch of 4.
            links::add_link(tx, 6, &owner(), "TRK", 6, 4, LinkKind::Blocks).map(|_| ())
        })
        .await
        .unwrap();
    put(&store, 1, Some(1)).await;
    let check = store
        .read(|c| cycle_check::check(c, "TRK", 1))
        .await
        .unwrap();
    assert!(
        check
            .problems
            .iter()
            .any(|p| p.kind == ProblemKind::BlockCircle),
        "{}",
        check.text()
    );
}

#[tokio::test]
async fn what_a_closed_cycle_did_not_finish_carries_over() {
    let (_dir, store) = world().await;
    put(&store, 1, Some(1)).await;
    finish(&store, 4).await;
    state(&store, 1, CycleState::Closed).await;
    assert_eq!(members(&store, 1).await, [1, 2, 3, 4, 5, 6]);
    assert_eq!(members(&store, 2).await, [1, 2, 3, 5, 6]);

    // With no cycle to take them, they wait for the next one made.
    finish(&store, 5).await;
    state(&store, 2, CycleState::Closed).await;
    let third = store
        .write(|tx| {
            let new = NewCycle {
                name: "Three".into(),
                ..NewCycle::default()
            };
            Ok(cycles::create_cycle(tx, NOW, &owner(), "TRK", new)?.id)
        })
        .await
        .unwrap();
    // 2 was completed with the last card under it.
    assert_eq!(members(&store, third).await, [1, 3, 6]);

    // A card reopened under the tree joins it, with what reopens above it.
    store
        .write(|tx| move_to(tx, 5, StateType::Unstarted))
        .await
        .unwrap();
    assert_eq!(members(&store, third).await, [1, 2, 3, 5, 6]);
    replay_agrees_on_cycle_cards(&store).await;
}
