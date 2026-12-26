//! The coordinator's rules, with fake agents and no server.

use rusqlite::Transaction;

use crate::auth::{Principal, Role, Scope};
use crate::coordinator::{self, Change, Request, Starter, State};
use crate::cycles::{self, CycleState, NewCycle};
use crate::issues::Priority;
use crate::issues::{self, IssuePatch, MoveTarget, NewIssue};
use crate::links::{self, LinkKind};
use crate::runs::{self, Limits};
use crate::tests_support::projects;
use crate::{Store, StoreError, invariants};

const NOW: i64 = 1_000;
const DAY: i64 = 86_400_000;

fn owner() -> Principal {
    Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

/// Queues like the server, with room for one run at a time.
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
                limits: Some(Limits {
                    max_runs: 1,
                    ..Limits::default()
                }),
            },
        )
    }
}

/// Project TRK with the agent team `bot`, an open cycle and cards 1 to 3 in it,
/// none assigned. Card 2 waits for card 1; card 3 is urgent. The coordinator is
/// as `state` says, and its consumer has seen everything up to here.
async fn world(open: bool) -> (tempfile::TempDir, Store) {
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
                    on_assign: Some(false),
                    ..Default::default()
                },
            )?;
            let cycle = cycles::create_cycle(
                tx,
                3,
                &owner(),
                "TRK",
                NewCycle {
                    name: "One".into(),
                    ..NewCycle::default()
                },
            )?;
            for (title, priority) in [("first", None), ("second", None), ("third", Some("urgent"))]
            {
                let card = issues::create_issue(
                    tx,
                    4,
                    &owner(),
                    "TRK",
                    NewIssue {
                        title: title.into(),
                        description: Some("do it".into()),
                        priority: priority.and_then(Priority::parse),
                        ..NewIssue::default()
                    },
                )?;
                // Given to a team in Backlog, which starts nothing by itself.
                let patch = IssuePatch {
                    assignee_id: Some(Some(3)),
                    ..IssuePatch::default()
                };
                issues::update_issue(tx, 4, &owner(), "TRK", card.issue.number, patch)?;
                cycles::set_card_cycle(tx, 5, &owner(), "TRK", card.issue.number, Some(cycle.id))?;
            }
            links::add_link(tx, 6, &owner(), "TRK", 1, 2, LinkKind::Blocks)?;
            if open {
                cycles::set_cycle_state(tx, 7, &owner(), "TRK", cycle.id, CycleState::Open)?;
            }
            coordinator::register_consumer(tx, 8)
        })
        .await
        .unwrap();
    (dir, store)
}

async fn set(store: &Store, state: State) {
    change(
        store,
        Change {
            state: Some(state),
            ..Change::default()
        },
    )
    .await;
}

async fn change(store: &Store, change: Change) {
    store
        .write(move |tx| coordinator::set(tx, NOW, &owner(), "TRK", change).map(|_| ()))
        .await
        .unwrap();
}

/// Consumes events until there are none; returns how many runs were made.
async fn wake(store: &Store, now: i64) -> usize {
    let mut made = 0;
    loop {
        let step = store
            .write(move |tx| coordinator::step(tx, now, &Fake))
            .await
            .unwrap();
        made += step.started.len();
        if !step.more && step.started.is_empty() {
            return made;
        }
    }
}

/// `(card number, column state, run status)` of every run, in the order made.
async fn runs_made(store: &Store) -> Vec<(i64, String, String)> {
    store
        .read(|c| {
            Ok(c.prepare(
                "SELECT i.number, col.state_type, r.status FROM run r
                 JOIN issue i ON i.id = r.issue_id JOIN \"column\" col ON col.id = i.column_id
                 ORDER BY r.id",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<_, _>>()?)
        })
        .await
        .unwrap()
}

async fn numbers(store: &Store) -> Vec<i64> {
    runs_made(store).await.iter().map(|r| r.0).collect()
}

async fn waiting(store: &Store) -> Vec<(i64, String)> {
    store
        .read(|c| coordinator::overview(c, "TRK", NOW))
        .await
        .unwrap()
        .waiting
        .into_iter()
        .map(|w| (w.number, w.why))
        .collect()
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
            let column_id = tx.query_row(
                "SELECT id FROM \"column\" WHERE state_type = 'completed'",
                [],
                |r| r.get(0),
            )?;
            let to = MoveTarget {
                column_id,
                ..MoveTarget::default()
            };
            issues::move_issue(tx, NOW, &owner(), "TRK", number, to)?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn it_does_nothing_until_it_is_switched_on() {
    let (_dir, store) = world(true).await;
    assert_eq!(wake(&store, NOW).await, 0);
    let made = store
        .write(|tx| coordinator::run_all(tx, NOW, &Fake))
        .await
        .unwrap();
    assert!(made.is_empty());
    assert!(runs_made(&store).await.is_empty());
}

#[tokio::test]
async fn ready_cards_start_in_order_and_a_blocked_one_after_its_blocker() {
    let (_dir, store) = world(true).await;
    set(&store, State::On).await;
    assert_eq!(wake(&store, NOW).await, 2);
    assert_eq!(
        runs_made(&store).await,
        [
            (3, "unstarted".to_string(), "starting".to_string()),
            (1, "unstarted".to_string(), "queued".to_string()),
        ]
    );
    assert_eq!(waiting(&store).await, [(2, "waits for TRK-1".to_string())]);

    finish(&store, 1).await;
    assert_eq!(wake(&store, NOW).await, 1);
    assert_eq!(numbers(&store).await, [3, 1, 2]);
    assert!(waiting(&store).await.is_empty());
    // More events find nothing new to do.
    assert_eq!(wake(&store, NOW).await, 0);
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    // The fixture writes rows itself, so the tables may differ; the replay
    // must still know every event.
    let failed = format!("{:?}", report.failed());
    assert!(!failed.contains("does not know the event"), "{failed}");
}

#[tokio::test]
async fn the_daily_limit_holds_the_rest_until_the_next_day() {
    let (_dir, store) = world(true).await;
    change(
        &store,
        Change {
            on: Some(true),
            daily_limit: Some(1),
            ..Change::default()
        },
    )
    .await;
    assert_eq!(wake(&store, NOW).await, 1);
    assert_eq!(numbers(&store).await, [3]);
    assert_eq!(
        waiting(&store).await[0],
        (1, "today's limit of 1 starts is used up".to_string())
    );
    let made = store
        .write(|tx| coordinator::run_all(tx, DAY + NOW, &Fake))
        .await
        .unwrap();
    assert_eq!(made.len(), 1);
    assert_eq!(numbers(&store).await, [3, 1]);
}

#[tokio::test]
async fn opening_a_cycle_starts_its_ready_cards() {
    let (_dir, store) = world(false).await;
    set(&store, State::On).await;
    assert_eq!(wake(&store, NOW).await, 0);
    store
        .write(|tx| {
            let id = cycles::list_cycles(tx, "TRK", None)?[0].id;
            cycles::set_cycle_state(tx, NOW, &owner(), "TRK", id, CycleState::Open)?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(wake(&store, NOW).await, 2);
}

#[tokio::test]
async fn pausing_stops_new_starts_and_holds_what_had_not_started() {
    let (_dir, store) = world(true).await;
    set(&store, State::On).await;
    wake(&store, NOW).await;
    set(&store, State::Paused).await;

    // Card 1's run waited for a free slot; now it waits for the coordinator.
    finish(&store, 3).await;
    finish_nothing_promoted(&store).await;
    assert_eq!(wake(&store, NOW).await, 0);
    let queue = store
        .read(|c| runs::queue_view(c, None, None))
        .await
        .unwrap();
    assert_eq!(queue.queued[0].waiting_on, "coordinator");

    set(&store, State::On).await;
    let promoted = store
        .write(|tx| runs::schedule(tx, NOW, "boot", None, &Limits::default(), true))
        .await
        .unwrap()
        .promoted;
    assert_eq!(promoted.len(), 1);
}

async fn finish_nothing_promoted(store: &Store) {
    let scheduled = store
        .write(|tx| runs::schedule(tx, NOW, "boot", None, &Limits::default(), true))
        .await
        .unwrap();
    assert!(scheduled.promoted.is_empty() && scheduled.canceled.is_empty());
}

#[tokio::test]
async fn only_the_owner_switches_it_and_a_card_without_a_team_waits() {
    let (_dir, store) = world(true).await;
    let refused = store
        .write(|tx| {
            let agent = Principal {
                user_id: 3,
                role: Role::Agent,
                scope: Scope::Write,
            };
            let on = Change {
                on: Some(true),
                ..Change::default()
            };
            coordinator::set(tx, NOW, &agent, "TRK", on)
        })
        .await;
    assert!(refused.is_err());
    store
        .write(|tx| {
            let patch = IssuePatch {
                assignee_id: Some(None),
                ..IssuePatch::default()
            };
            issues::update_issue(tx, NOW, &owner(), "TRK", 3, patch)?;
            Ok(())
        })
        .await
        .unwrap();
    set(&store, State::On).await;
    assert_eq!(wake(&store, NOW).await, 1);
    let why = waiting(&store).await;
    assert_eq!(why[0].0, 3);
    assert!(why[0].1.contains("TRK-3"), "{}", why[0].1);
}
