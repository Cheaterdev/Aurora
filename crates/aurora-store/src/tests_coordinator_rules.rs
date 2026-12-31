//! The coordinator's rules, with fake agents and no server.

use rusqlite::Transaction;

use crate::auth::{Principal, Role, Scope};
use crate::coordinator::{self, Change, Request, Starter, State};
use crate::coordinator_model;
use crate::cycles::{self, CycleState, NewCycle};
use crate::integration;
use crate::issues::Priority;
use crate::issues::{self, IssuePatch, MoveTarget, NewIssue};
use crate::links::{self, LinkKind};
use crate::plan_approval;
use crate::projects::StateType;
use crate::runs::{self, Limits};
use crate::start_blockers::{self, Blockers};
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
    // The API refuses this in an open cycle, so it is written as old data would
    // hold it.
    store
        .write(|tx| {
            tx.execute("UPDATE issue SET assignee_id = NULL WHERE number = 3", [])?;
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

/// Ends the card's newest run as `status` with the matching outcome, at `NOW`.
async fn end(store: &Store, number: i64, status: &'static str) {
    store
        .write(move |tx| {
            tx.execute(
                "UPDATE run SET status = ?1, finished = ?2, started = ?2,
                        outcome = CASE ?1 WHEN 'succeeded' THEN 'success' ELSE ?1 END
                 WHERE id = (SELECT MAX(r.id) FROM run r JOIN issue i ON i.id = r.issue_id
                             WHERE i.number = ?3)",
                rusqlite::params![status, NOW, number],
            )?;
            tx.execute("UPDATE issue SET updated = ?1", [NOW])?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn pass(store: &Store, now: i64) -> usize {
    store
        .write(move |tx| coordinator::run_all(tx, now, &Fake))
        .await
        .unwrap()
        .len()
}

async fn questions(store: &Store) -> Vec<(i64, String)> {
    store
        .read(|c| {
            Ok(crate::inbox::items(c, NOW, None, Some(1))?
                .into_iter()
                .filter(|i| i.has_signal(crate::inbox::Kind::CoordinatorQuestion))
                .map(|i| (i.number, i.reason))
                .collect())
        })
        .await
        .unwrap()
}

/// Card 3 alone has run: started by the coordinator, then ended as `status`.
async fn one_card_ended(status: &'static str) -> (tempfile::TempDir, Store) {
    let (dir, store) = world(true).await;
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
    change(
        &store,
        Change {
            daily_limit: Some(2),
            ..Change::default()
        },
    )
    .await;
    end(&store, 3, status).await;
    (dir, store)
}

#[tokio::test]
async fn a_failed_run_gets_one_retry_and_then_one_question() {
    let (_dir, store) = one_card_ended("failed").await;
    assert_eq!(pass(&store, NOW).await, 1);
    assert_eq!(numbers(&store).await, [3, 3]);
    assert!(questions(&store).await.is_empty());

    end(&store, 3, "failed").await;
    // Card 1 is not started: the retry used the second start of the day.
    assert_eq!(pass(&store, NOW).await, 0);
    let asked = questions(&store).await;
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0].0, 3);
    assert!(asked[0].1.contains("tried once more"), "{}", asked[0].1);
    assert!(waiting(&store).await[0].1.contains("asked you"));
    // Asking again adds nothing, and the failed run is not listed beside it.
    assert_eq!(pass(&store, NOW + DAY).await, 1);
    assert_eq!(numbers(&store).await, [3, 3, 1]);
    assert_eq!(questions(&store).await.len(), 1);
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    let failed = format!("{:?}", report.failed());
    assert!(!failed.contains("does not know the event"), "{failed}");
}

#[tokio::test]
async fn paused_or_off_neither_retries_nor_asks() {
    for state in [State::Paused, State::Off] {
        let (_dir, store) = one_card_ended("failed").await;
        set(&store, state).await;
        assert_eq!(pass(&store, NOW + DAY).await, 0);
        assert!(questions(&store).await.is_empty());
        assert_eq!(numbers(&store).await, [3]);
    }
}

#[tokio::test]
async fn a_stalled_card_is_retried_only_after_a_while_and_a_canceled_one_asked_about() {
    let later = NOW + crate::coordinator_watch::STALL_AFTER;
    let (_dir, store) = one_card_ended("succeeded").await;
    // With only the retry's start left today, card 1 cannot take it early.
    let limit = |daily_limit| Change {
        daily_limit: Some(daily_limit),
        ..Change::default()
    };
    change(&store, limit(1)).await;
    assert_eq!(pass(&store, later - 1).await, 0);
    change(&store, limit(2)).await;
    assert_eq!(pass(&store, later).await, 1);
    assert_eq!(numbers(&store).await, [3, 3]);

    let (_dir, store) = one_card_ended("canceled").await;
    // Only card 1 starts: the canceled run is not repeated.
    assert_eq!(pass(&store, later).await, 1);
    assert_eq!(numbers(&store).await, [3, 1]);
    assert_eq!(questions(&store).await[0].0, 3);
}

/// A second agent, `mind`, as the coordinator's model.
async fn with_model(store: &Store, daily_calls: i64) {
    store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (5, 'mind', 'agent', 'agent')",
                [],
            )?;
            let mind = crate::agents::create_agent(
                tx,
                NOW,
                &owner(),
                crate::agents::NewAgent {
                    user_id: Some(5),
                    command: "mind".into(),
                    model: Some("small".into()),
                    projects: vec!["TRK".into()],
                    on_assign: Some(false),
                    ..Default::default()
                },
            )?;
            let change = Change {
                model_agent_id: Some(Some(mind.id)),
                daily_calls: Some(daily_calls),
                ..Change::default()
            };
            coordinator::set(tx, NOW, &owner(), "TRK", change).map(|_| ())
        })
        .await
        .unwrap();
}

/// Makes the queued call and ends it with `said`; returns the runs started.
async fn call(store: &Store, now: i64, said: &'static str) -> Option<usize> {
    store
        .write(move |tx| {
            let Some(claimed) = coordinator_model::claim(tx, now)? else {
                return Ok(None);
            };
            let ended = coordinator_model::Ended {
                said: Ok(said.to_string()),
                cost_micros: Some(5),
            };
            let started = coordinator_model::finish(tx, now, claimed.call_id, ended, &Fake)?;
            Ok(Some(started.len()))
        })
        .await
        .unwrap()
}

async fn decisions(store: &Store) -> Vec<String> {
    store
        .read(|c| {
            Ok(coordinator_model::calls(c, "TRK")?
                .into_iter()
                .map(|call| format!("{} {}", call.state, call.decision.unwrap_or_default()))
                .collect())
        })
        .await
        .unwrap()
}

/// Card 3 failed, was retried and failed again, with the model set.
async fn stuck(daily_calls: i64) -> (tempfile::TempDir, Store) {
    let (dir, store) = one_card_ended("failed").await;
    with_model(&store, daily_calls).await;
    assert_eq!(pass(&store, NOW).await, 1);
    end(&store, 3, "failed").await;
    assert_eq!(pass(&store, NOW).await, 0);
    (dir, store)
}

#[tokio::test]
async fn a_model_decides_about_a_stuck_card_once() {
    let (_dir, store) = stuck(5).await;
    // The model is asked first, not the owner.
    assert!(questions(&store).await.is_empty());
    assert!(waiting(&store).await[0].1.contains("a model is deciding"));
    let change = |limit| Change {
        daily_limit: Some(limit),
        ..Change::default()
    };
    self::change(&store, change(3)).await;
    let said = "TOOL {\"tool\":\"retry_card\"}\nTOOL {\"tool\":\"ask_owner\",\"question\":\"x\"}";
    assert_eq!(call(&store, NOW, said).await, Some(1));
    assert_eq!(decisions(&store).await, ["done retry_card"]);
    assert_eq!(numbers(&store).await, [3, 3, 3]);
    let overview = store
        .read(|c| coordinator::overview(c, "TRK", NOW))
        .await
        .unwrap();
    assert_eq!((overview.started_today, overview.calls_today), (3, 1));

    // It fails again: the card has had its call, so the owner is asked.
    end(&store, 3, "failed").await;
    pass(&store, NOW).await;
    assert_eq!(call(&store, NOW, "").await, None);
    assert_eq!(questions(&store).await.len(), 1);
}

#[tokio::test]
async fn a_call_without_a_usable_decision_leaves_the_rules_question() {
    for said in [
        "I would restart it.",
        "TOOL {\"tool\":\"delete_card\",\"number\":1}",
        "TOOL {\"tool\":\"retry_card\",\"number\":1}",
    ] {
        let (_dir, store) = stuck(5).await;
        assert_eq!(call(&store, NOW, said).await, Some(0), "{said}");
        assert_eq!(decisions(&store).await, ["failed fallback"]);
        let asked = questions(&store).await;
        assert!(asked[0].1.contains("tried once more"), "{}", asked[0].1);
    }
    // No call left today: the owner is asked at once.
    let (_dir, store) = stuck(0).await;
    assert!(decisions(&store).await.is_empty());
    assert_eq!(questions(&store).await.len(), 1);
}

#[tokio::test]
async fn a_canceled_run_is_not_repeated_by_a_model_and_a_moved_on_card_is_left() {
    let later = NOW + crate::coordinator_watch::STALL_AFTER;
    let (_dir, store) = one_card_ended("canceled").await;
    with_model(&store, 5).await;
    pass(&store, later).await;
    let said = "TOOL {\"tool\":\"retry_card\"}";
    assert_eq!(call(&store, later, said).await, Some(0));
    assert_eq!(decisions(&store).await, ["failed fallback"]);

    let (_dir, store) = stuck(5).await;
    finish(&store, 3).await;
    // Closed without a call: nothing is paid for.
    assert_eq!(call(&store, NOW, "").await, None);
    assert_eq!(decisions(&store).await, ["done stale"]);
    assert!(questions(&store).await.is_empty());
}

/// Project TRK with no cycle and a coordinator nobody ever switched on: card 1
/// is an idea whose subtasks 2 to 4 have the team `bot`, 2 blocking 3 and 3
/// blocking 4.
async fn planned() -> (tempfile::TempDir, Store) {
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
            let idea =
                crate::projects::create_column(tx, 2, &owner(), "TRK", "Idea", StateType::Idea)?;
            for (parent, title) in [
                (None, "feature"),
                (Some(1), "first"),
                (Some(1), "second"),
                (Some(1), "third"),
            ] {
                let new = NewIssue {
                    title: title.into(),
                    description: Some("do it".into()),
                    parent,
                    ..NewIssue::default()
                };
                let number = issues::create_issue(tx, 4, &owner(), "TRK", new)?
                    .issue
                    .number;
                if parent.is_none() {
                    let to = MoveTarget {
                        column_id: idea.id,
                        ..MoveTarget::default()
                    };
                    issues::move_issue(tx, 4, &owner(), "TRK", number, to)?;
                } else {
                    let patch = IssuePatch {
                        assignee_id: Some(Some(3)),
                        ..IssuePatch::default()
                    };
                    issues::update_issue(tx, 4, &owner(), "TRK", number, patch)?;
                }
            }
            links::add_link(tx, 6, &owner(), "TRK", 2, 3, LinkKind::Blocks)?;
            links::add_link(tx, 6, &owner(), "TRK", 3, 4, LinkKind::Blocks)?;
            coordinator::register_consumer(tx, 8)
        })
        .await
        .unwrap();
    (dir, store)
}

async fn approve(store: &Store) {
    store
        .write(|tx| {
            let plan = plan_approval::pending_of(tx, "TRK", 1)?.unwrap();
            plan_approval::approve(tx, NOW, &owner(), "TRK", 1, &plan.fingerprint)
        })
        .await
        .unwrap();
}

async fn state(store: &Store) -> State {
    store
        .read(|c| coordinator::overview(c, "TRK", NOW))
        .await
        .unwrap()
        .state
}

#[tokio::test]
async fn an_approved_plan_is_built_in_order_with_no_cycle_and_no_switch() {
    let (_dir, store) = planned().await;
    assert_eq!(wake(&store, NOW).await, 0, "nothing before the approval");
    approve(&store).await;
    assert_eq!(wake(&store, NOW).await, 1);
    assert_eq!(numbers(&store).await, [2]);
    assert_eq!(
        waiting(&store).await,
        [
            (3, "waits for TRK-2".to_string()),
            (4, "waits for TRK-3".to_string()),
        ]
    );
    for (done, so_far) in [(2, vec![2, 3]), (3, vec![2, 3, 4])] {
        finish(&store, done).await;
        assert_eq!(wake(&store, NOW).await, 1);
        assert_eq!(numbers(&store).await, so_far);
    }
    // The switch stays where it was.
    assert_eq!(state(&store).await, State::Off);
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    let failed = format!("{:?}", report.failed());
    assert!(!failed.contains("does not know the event"), "{failed}");
}

#[tokio::test]
async fn a_pause_starts_nothing_of_an_approved_plan() {
    let (_dir, store) = planned().await;
    set(&store, State::Paused).await;
    approve(&store).await;
    assert_eq!(wake(&store, NOW).await, 0);
    assert_eq!(pass(&store, NOW + DAY).await, 0);
    assert!(runs_made(&store).await.is_empty());

    set(&store, State::On).await;
    assert_eq!(wake(&store, NOW).await, 1);
}

#[tokio::test]
async fn a_pause_holds_a_queued_approved_run_and_off_does_not() {
    let (_dir, store) = planned().await;
    // With nothing blocked there are more starts than the one free slot.
    store
        .write(|tx| {
            tx.execute("DELETE FROM issue_link", [])?;
            Ok(())
        })
        .await
        .unwrap();
    approve(&store).await;
    assert_eq!(wake(&store, NOW).await, 3);
    set(&store, State::Paused).await;
    finish(&store, 2).await;
    finish_nothing_promoted(&store).await;

    set(&store, State::Off).await;
    let promoted = store
        .write(|tx| runs::schedule(tx, NOW, "boot", None, &Limits::default(), true))
        .await
        .unwrap()
        .promoted;
    assert_eq!(promoted.len(), 1);
}

#[tokio::test]
async fn an_approved_card_that_fails_is_retried_once_and_then_asked_about() {
    let (_dir, store) = planned().await;
    approve(&store).await;
    wake(&store, NOW).await;
    end(&store, 2, "failed").await;
    assert_eq!(pass(&store, NOW).await, 1);
    end(&store, 2, "failed").await;
    assert_eq!(pass(&store, NOW).await, 0);
    assert_eq!(pass(&store, NOW).await, 0);
    assert_eq!(numbers(&store).await, [2, 2]);
    let asked = questions(&store).await;
    assert_eq!(asked.len(), 1);
    assert!(asked[0].1.contains("tried once more"), "{}", asked[0].1);
    assert!(waiting(&store).await[0].1.contains("asked you"));
}

#[tokio::test]
async fn a_canceled_plan_starts_nothing() {
    let (_dir, store) = planned().await;
    approve(&store).await;
    store
        .write(|tx| {
            let column_id = tx.query_row(
                "SELECT id FROM \"column\" WHERE state_type = 'canceled'",
                [],
                |r| r.get(0),
            )?;
            let to = MoveTarget {
                column_id,
                ..MoveTarget::default()
            };
            issues::move_issue(tx, NOW, &owner(), "TRK", 1, to)?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(wake(&store, NOW).await, 0);
}

async fn blockers(store: &Store) -> Blockers {
    store
        .read(|c| start_blockers::of_plan(c, "TRK", 1, NOW))
        .await
        .unwrap()
}

/// Adds the agent team `checker` as agent 2, so that the work can be reviewed.
async fn second_team(store: &Store) {
    store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (4, 'checker', 'agent', 'agent')",
                [],
            )?;
            crate::agents::create_agent(
                tx,
                9,
                &owner(),
                crate::agents::NewAgent {
                    user_id: Some(4),
                    command: "agent".into(),
                    projects: vec!["TRK".into()],
                    on_assign: Some(false),
                    ..Default::default()
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn allow_integration(store: &Store) {
    store
        .write(|tx| integration::set_allowed(tx, NOW, &owner(), "TRK", true))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_plan_that_nothing_blocks_names_only_the_teams_that_take_part() {
    let (_dir, store) = planned().await;
    second_team(&store).await;
    allow_integration(&store).await;
    let found = blockers(&store).await;
    let mut agents = found.agents.clone();
    agents.sort_unstable();
    assert_eq!(agents, [1, 2], "the builder and who reviews it");
    assert_eq!(
        Blockers {
            agents: Vec::new(),
            ..found
        },
        Blockers::default()
    );
    approve(&store).await;
    assert_eq!(blockers(&store).await, Blockers::default(), "nothing waits");
}

#[tokio::test]
async fn a_pause_blocks_the_start_of_a_plan() {
    let (_dir, store) = planned().await;
    set(&store, State::Paused).await;
    assert!(blockers(&store).await.paused);
}

#[tokio::test]
async fn integration_off_blocks_the_start_of_a_plan() {
    let (_dir, store) = planned().await;
    assert!(blockers(&store).await.integration_off);
    allow_integration(&store).await;
    assert!(!blockers(&store).await.integration_off);
}

#[tokio::test]
async fn one_agent_team_cannot_review_its_own_work() {
    let (_dir, store) = planned().await;
    assert!(blockers(&store).await.unreviewed);
    second_team(&store).await;
    assert!(!blockers(&store).await.unreviewed);
}

#[tokio::test]
async fn a_task_without_a_team_and_a_team_that_is_off_block_the_start() {
    let (_dir, store) = planned().await;
    store
        .write(|tx| {
            let patch = IssuePatch {
                assignee_id: Some(None),
                ..IssuePatch::default()
            };
            issues::update_issue(tx, NOW, &owner(), "TRK", 2, patch)?;
            tx.execute("UPDATE agent SET enabled = 0 WHERE id = 1", [])?;
            Ok(())
        })
        .await
        .unwrap();
    let found = blockers(&store).await;
    assert_eq!(found.without_team, [2]);
    assert_eq!(found.teams_off, ["bot"]);
}

#[tokio::test]
async fn a_used_up_day_and_the_open_cycle_rule_block_the_start() {
    let (_dir, store) = planned().await;
    let found = blockers(&store).await;
    assert_eq!((found.day_used_up, found.outside_cycle), (None, false));
    store
        .write(|tx| {
            let change = Change {
                daily_limit: Some(0),
                ..Change::default()
            };
            coordinator::set(tx, NOW, &owner(), "TRK", change)?;
            cycles::set_required(tx, NOW, &owner(), "TRK", true)?;
            Ok(())
        })
        .await
        .unwrap();
    let found = blockers(&store).await;
    assert_eq!(
        found.day_used_up,
        Some(Some(coordinator::DEFAULT_DAILY_LIMIT))
    );
    assert!(found.outside_cycle);
}

#[tokio::test]
async fn a_card_under_an_idea_says_why_its_team_starts_nothing() {
    let (_dir, store) = planned().await;
    let why = |number: i64| {
        let store = store.clone();
        async move {
            store
                .read(move |c| {
                    let card = issues::get_issue(c, "TRK", number)?;
                    start_blockers::held(c, card.issue.id)
                })
                .await
                .unwrap()
        }
    };
    let said = why(2).await.expect("held under the idea");
    assert!(said.contains("TRK-1 is still an idea"), "{said}");
    approve(&store).await;
    assert_eq!(why(2).await, None);
}

#[tokio::test]
async fn resuming_approved_work_leaves_the_switch_as_it_was() {
    let (_dir, store) = planned().await;
    approve(&store).await;
    let change = |change: Change| {
        let store = store.clone();
        async move {
            store
                .write(move |tx| coordinator::set(tx, NOW, &owner(), "TRK", change))
                .await
                .unwrap()
        }
    };
    let pause = |paused| Change {
        paused: Some(paused),
        ..Change::default()
    };
    let switch = |on| Change {
        on: Some(on),
        ..Change::default()
    };

    // Never switched on: resuming does not switch it on.
    let held = change(pause(true)).await;
    assert_eq!((held.state, held.switched_on()), (State::Paused, false));
    assert_eq!(wake(&store, NOW).await, 0);
    let resumed = change(pause(false)).await;
    assert_eq!(resumed.state, State::Off);
    assert_eq!(wake(&store, NOW).await, 1);

    // The switch does not lift a pause, and says what resuming goes back to.
    change(switch(true)).await;
    change(pause(true)).await;
    let off = change(switch(false)).await;
    assert_eq!((off.state, off.switched_on()), (State::Paused, false));
    let on = change(switch(true)).await;
    assert_eq!((on.state, on.switched_on()), (State::Paused, true));
    assert_eq!(change(pause(false)).await.state, State::On);
    // Resuming what is not paused changes nothing.
    assert_eq!(change(pause(false)).await.state, State::On);
}
