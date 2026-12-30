//! Migration 0074 and `remote_runs`: placement, claims by two workers, the
//! lease (heartbeat, expiry, restart), cancel requests, repeated reports,
//! requeue, revoke, and replay and invariants after each.

use rusqlite::Connection;

use crate::agents::{self, AgentPatch, NewAgent};
use crate::auth::{self, Principal};
use crate::events::{self, Event, EventFilter};
use crate::projects::Rejection;
use crate::remote_runs::{self, Beat, Claimed, Held};
use crate::runs::{self, Limits, NewRun, Outcome, RunReason, RunStatus};
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::{projects, test_actor};
use crate::workers::{self, PairRequest, Settings, SignedIn, Tool, ToolStatus};
use crate::{Store, StoreError, invariants, replay};

const NOW: i64 = 1_000_000;
const LEASE: i64 = workers::DEFAULT_LEASE_SECS as i64 * 1000;

fn rejection(err: StoreError) -> Rejection {
    match err {
        StoreError::Rejected(r) => r,
        other => panic!("expected a rejection, got {other}"),
    }
}

fn owner(tx: &rusqlite::Transaction<'_>) -> Principal {
    test_actor(tx)
}

struct World {
    store: Store,
    _dir: tempfile::TempDir,
    agent: i64,
}

/// Project TRK with issues 1 to 3 and an agent `remote` placed on a worker
/// with the tool `claude`.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let agent = store
        .write(|tx| {
            let actor = owner(tx);
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_issue_type(tx, 1, "TRK", "Task")?;
            for n in 0..3 {
                issues::create_issue(
                    tx,
                    2,
                    "TRK",
                    NewIssue {
                        title: format!("issue {n}"),
                        ..NewIssue::default()
                    },
                )?;
            }
            let agent = agents::create_agent(
                tx,
                3,
                &actor,
                NewAgent {
                    name: Some("remote".into()),
                    command: "claude".into(),
                    placement: Some("worker".into()),
                    tool: Some("claude".into()),
                    projects: vec!["TRK".into()],
                    ..NewAgent::default()
                },
            )?;
            Ok(agent.id)
        })
        .await
        .unwrap();
    World {
        _dir: dir,
        store,
        agent,
    }
}

/// A paired worker that reported `claude` as working.
async fn worker(store: &Store, name: &'static str) -> i64 {
    store
        .write(move |tx| {
            let actor = owner(tx);
            let code = workers::create_pairing_code(tx, NOW, &actor)?.code;
            let paired = workers::pair(
                tx,
                NOW,
                &PairRequest {
                    code: &code,
                    name,
                    version: "0.1.0",
                    address: None,
                },
            )?;
            workers::record_tools(
                tx,
                NOW,
                paired.worker.id,
                &[Tool {
                    name: "claude".into(),
                    version: "1.0".into(),
                    path: "claude".into(),
                    status: ToolStatus::Ok,
                    signed_in: SignedIn::Unknown,
                }],
            )?;
            Ok(paired.worker.id)
        })
        .await
        .unwrap()
}

async fn queue(w: &World, number: i64) -> i64 {
    let agent = w.agent;
    let created = w
        .store
        .write(move |tx| {
            runs::create_run(
                tx,
                NOW,
                None,
                NewRun {
                    agent_id: agent,
                    project: "TRK".into(),
                    number,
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
                    limits: Some(Limits::default()),
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(created.run.status, RunStatus::Queued);
    assert!(created.key.is_none());
    created.run.id
}

async fn claim(store: &Store, worker: i64, now: i64) -> Option<Claimed> {
    store
        .write(move |tx| remote_runs::claim(tx, now, worker, "boot-1"))
        .await
        .unwrap()
}

async fn beat(store: &Store, worker: i64, now: i64, held: Vec<Held>) -> Beat {
    store
        .write(move |tx| remote_runs::heartbeat(tx, now, worker, Some("10.0.0.5"), &held))
        .await
        .unwrap()
}

async fn started(
    store: &Store,
    worker: i64,
    run: i64,
    lease: &str,
    now: i64,
) -> Result<bool, StoreError> {
    let lease = lease.to_string();
    store
        .write(move |tx| remote_runs::started(tx, now, worker, run, &lease, 77, None))
        .await
}

async fn finish(
    store: &Store,
    worker: i64,
    run: i64,
    lease: &str,
    now: i64,
    status: RunStatus,
) -> Result<bool, StoreError> {
    let lease = lease.to_string();
    store
        .write(move |tx| remote_runs::finish(tx, now, worker, run, &lease, Outcome::new(status)))
        .await
}

async fn status(store: &Store, run: i64) -> runs::Run {
    store
        .read(move |c| runs::get_run(c, run))
        .await
        .unwrap()
        .run
}

fn key_live(conn: &Connection, secret: &str) -> bool {
    auth::authenticate_key(conn, NOW, secret).unwrap().is_some()
}

async fn run_events(store: &Store, run: i64) -> Vec<Event> {
    store
        .read(move |c| {
            events::read_events(
                c,
                0,
                None,
                &EventFilter {
                    kind_prefix: Some("run.".into()),
                    ..EventFilter::default()
                },
            )
        })
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.entity_id == run)
        .collect()
}

async fn checks_green(store: &Store) {
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
    let log = store
        .read(|c| events::read_events(c, 0, None, &EventFilter::default()))
        .await
        .unwrap();
    let from_log = replay::replay(&log).unwrap();
    let from_tables = store.read(replay::table_snapshot).await.unwrap();
    let diff = replay::diff(&from_log, &from_tables);
    assert!(diff.is_empty(), "{diff:#?}");
}

#[tokio::test]
async fn a_worker_placed_run_waits_for_a_worker_and_the_scheduler_leaves_it() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let scheduled = w
        .store
        .write(|tx| runs::schedule(tx, NOW + 1, "boot-1", None, &Limits::default(), true))
        .await
        .unwrap();
    assert!(scheduled.promoted.is_empty());
    assert_eq!(status(&w.store, run).await.status, RunStatus::Queued);
    // Without any worker the queue says why.
    let reason = w
        .store
        .read(move |c| remote_runs::wait_reason(c, NOW, run))
        .await
        .unwrap();
    assert_eq!(reason, "no worker has claude");
    let worker = worker(&w.store, "pc").await;
    let reason = w
        .store
        .read(move |c| remote_runs::wait_reason(c, NOW + 10 * 60_000, run))
        .await
        .unwrap();
    assert_eq!(reason, "no online worker with claude");
    let view = w
        .store
        .read(|c| runs::queue_view(c, None, None))
        .await
        .unwrap();
    assert_eq!(view.queued[0].waiting_on, "worker");
    // A worker without the tool claims nothing; a paused one neither.
    w.store
        .write(move |tx| workers::record_tools(tx, NOW, worker, &[]))
        .await
        .unwrap();
    assert!(claim(&w.store, worker, NOW + 2).await.is_none());
    checks_green(&w.store).await;
}

#[tokio::test]
async fn placement_needs_a_tool_and_changes_are_logged() {
    let w = world().await;
    let agent = w.agent;
    let refused = w
        .store
        .write(move |tx| {
            let actor = owner(tx);
            agents::update_agent(
                tx,
                5,
                &actor,
                agent,
                AgentPatch {
                    tool: Some(None),
                    ..AgentPatch::default()
                },
            )
        })
        .await;
    assert!(matches!(
        rejection(refused.unwrap_err()),
        Rejection::Invalid(_)
    ));
    w.store
        .write(move |tx| {
            let actor = owner(tx);
            agents::update_agent(
                tx,
                6,
                &actor,
                agent,
                AgentPatch {
                    placement: Some("server".into()),
                    tool: Some(Some("codex".into())),
                    ..AgentPatch::default()
                },
            )
        })
        .await
        .unwrap();
    let a = w
        .store
        .read(move |c| agents::agent_config(c, agent))
        .await
        .unwrap();
    assert_eq!(
        (a.placement.as_str(), a.tool.as_deref()),
        ("server", Some("codex"))
    );
    checks_green(&w.store).await;
}

#[tokio::test]
async fn two_workers_cannot_claim_the_same_run() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let a = worker(&w.store, "pc-a").await;
    let b = worker(&w.store, "pc-b").await;
    let first = claim(&w.store, a, NOW + 1).await.unwrap();
    assert!(claim(&w.store, b, NOW + 1).await.is_none());
    assert_eq!(first.promotion.created.run.id, run);
    assert_eq!(first.lease_until, NOW + 1 + LEASE);
    let row = status(&w.store, run).await;
    assert_eq!(row.status, RunStatus::Starting);
    assert_eq!(row.worker_id, Some(a));
    assert_eq!(row.lease_until, Some(NOW + 1 + LEASE));
    let secret = first.promotion.created.key.clone().unwrap();
    assert!(
        w.store
            .read(move |c| Ok(key_live(c, &secret)))
            .await
            .unwrap()
    );
    // The other worker's reports on it are refused.
    let lease = first.lease_id.clone();
    let foreign = started(&w.store, b, run, &lease, NOW + 2).await;
    assert!(matches!(
        rejection(foreign.unwrap_err()),
        Rejection::Conflict(_)
    ));
    let foreign = finish(&w.store, b, run, &lease, NOW + 2, RunStatus::Succeeded).await;
    assert!(matches!(
        rejection(foreign.unwrap_err()),
        Rejection::Conflict(_)
    ));
    // The default limit is one run per worker (with room for the agent).
    let agent = w.agent;
    w.store
        .write(move |tx| {
            let actor = owner(tx);
            agents::update_agent(
                tx,
                NOW,
                &actor,
                agent,
                AgentPatch {
                    max_concurrent: Some(2),
                    ..AgentPatch::default()
                },
            )
        })
        .await
        .unwrap();
    queue(&w, 2).await;
    assert!(claim(&w.store, a, NOW + 3).await.is_none());
    assert!(claim(&w.store, b, NOW + 3).await.is_some());
    checks_green(&w.store).await;
}

#[tokio::test]
async fn the_runs_a_worker_holds_are_listed_until_they_end() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let a = worker(&w.store, "pc-a").await;
    let b = worker(&w.store, "pc-b").await;
    let held = |id: i64| {
        let store = w.store.clone();
        async move {
            store
                .read(move |c| workers::held_runs(c, id))
                .await
                .unwrap()
        }
    };
    assert!(held(a).await.is_empty());
    let claimed = claim(&w.store, a, NOW + 1).await.unwrap();
    let list = held(a).await;
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].run_id, run);
    assert_eq!(list[0].project, "TRK");
    assert_eq!(list[0].issue_number, 1);
    assert_eq!(list[0].agent, "remote");
    assert_eq!(list[0].status, "starting");
    assert!(held(b).await.is_empty());
    assert!(
        started(&w.store, a, run, &claimed.lease_id, NOW + 2)
            .await
            .unwrap()
    );
    assert_eq!(held(a).await[0].status, "running");
    finish(
        &w.store,
        a,
        run,
        &claimed.lease_id,
        NOW + 3,
        RunStatus::Succeeded,
    )
    .await
    .unwrap();
    assert!(held(a).await.is_empty());
}

#[tokio::test]
async fn a_paused_worker_claims_nothing() {
    let w = world().await;
    queue(&w, 1).await;
    let pc = worker(&w.store, "pc").await;
    w.store
        .write(move |tx| {
            let actor = owner(tx);
            let settings = Settings {
                enabled: false,
                ..Settings::default()
            };
            workers::update_settings(tx, NOW, &actor, pc, None, &settings)
        })
        .await
        .unwrap();
    assert!(claim(&w.store, pc, NOW + 1).await.is_none());
    let reason = w
        .store
        .read(|c| remote_runs::wait_reason(c, NOW + 1, 1))
        .await
        .unwrap();
    assert_eq!(reason, "worker pc paused");
    // With a second paused worker the text names both.
    let laptop = worker(&w.store, "laptop").await;
    w.store
        .write(move |tx| {
            let actor = owner(tx);
            let settings = Settings {
                enabled: false,
                ..Settings::default()
            };
            workers::update_settings(tx, NOW, &actor, laptop, None, &settings)
        })
        .await
        .unwrap();
    for id in [pc, laptop] {
        beat(&w.store, id, NOW + 2, Vec::new()).await;
    }
    let reason = w
        .store
        .read(|c| remote_runs::wait_reason(c, NOW + 3, 1))
        .await
        .unwrap();
    assert_eq!(reason, "workers pc, laptop paused");
}

async fn report_claude(store: &Store, worker: i64, status: ToolStatus) {
    store
        .write(move |tx| {
            workers::record_tools(
                tx,
                NOW,
                worker,
                &[Tool {
                    name: "claude".into(),
                    version: String::new(),
                    path: String::new(),
                    status,
                    signed_in: SignedIn::Unknown,
                }],
            )
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn only_a_tool_reported_working_matches() {
    let w = world().await;
    queue(&w, 1).await;
    let pc = worker(&w.store, "pc").await;
    beat(&w.store, pc, NOW, Vec::new()).await;
    for status in [ToolStatus::Missing, ToolStatus::Broken] {
        report_claude(&w.store, pc, status).await;
        assert!(claim(&w.store, pc, NOW + 1).await.is_none(), "{status:?}");
        let (worth, reason) = w
            .store
            .read(move |c| {
                Ok((
                    remote_runs::worth_polling(c, NOW + 1, pc, &[])?,
                    remote_runs::wait_reason(c, NOW + 1, 1)?,
                ))
            })
            .await
            .unwrap();
        assert!(!worth, "{status:?}");
        assert_eq!(reason, "no worker has claude", "{status:?}");
    }
    report_claude(&w.store, pc, ToolStatus::Ok).await;
    assert!(claim(&w.store, pc, NOW + 1).await.is_some());
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_tool_limit_keeps_a_free_worker_from_taking_more_of_that_tool() {
    let w = world().await;
    w.store
        .write({
            let agent = w.agent;
            move |tx| {
                let actor = owner(tx);
                agents::update_agent(
                    tx,
                    4,
                    &actor,
                    agent,
                    AgentPatch {
                        max_concurrent: Some(5),
                        ..AgentPatch::default()
                    },
                )
            }
        })
        .await
        .unwrap();
    queue(&w, 1).await;
    let second = queue(&w, 2).await;
    let pc = worker(&w.store, "pc").await;
    w.store
        .write(move |tx| {
            let actor = owner(tx);
            let settings = Settings {
                max_runs: 3,
                tool_runs: [("claude".to_string(), 1)].into(),
                ..Settings::default()
            };
            workers::update_settings(tx, NOW, &actor, pc, None, &settings)
        })
        .await
        .unwrap();
    beat(&w.store, pc, NOW, Vec::new()).await;
    assert!(claim(&w.store, pc, NOW + 1).await.is_some());
    // Two of three slots are free, but the one claude slot is taken.
    assert!(claim(&w.store, pc, NOW + 2).await.is_none());
    let reason = w
        .store
        .read(move |c| remote_runs::wait_reason(c, NOW + 2, second))
        .await
        .unwrap();
    assert_eq!(reason, "all workers with claude are busy");
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_lease_is_renewed_by_heartbeats_and_runs_out_without_them() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let pc = worker(&w.store, "pc").await;
    let claimed = claim(&w.store, pc, NOW).await.unwrap();
    let lease = claimed.lease_id.clone();
    assert!(started(&w.store, pc, run, &lease, NOW + 10).await.unwrap());
    // A repeated start changes nothing.
    assert!(!started(&w.store, pc, run, &lease, NOW + 11).await.unwrap());
    let held = vec![Held {
        run_id: run,
        lease_id: lease.clone(),
    }];
    let answer = beat(&w.store, pc, NOW + 200_000, held.clone()).await;
    assert_eq!(answer.renewed, vec![run]);
    assert!(answer.abandon.is_empty() && answer.cancel.is_empty());
    assert_eq!(
        status(&w.store, run).await.lease_until,
        Some(NOW + 200_000 + LEASE)
    );
    // The old end has passed, the renewed one not.
    let expired = w
        .store
        .write(|tx| remote_runs::expire_leases(tx, NOW + LEASE + 1))
        .await
        .unwrap();
    assert!(expired.is_empty());
    // A wrong lease id is told to abandon and renews nothing.
    let wrong = beat(
        &w.store,
        pc,
        NOW + 250_000,
        vec![Held {
            run_id: run,
            lease_id: "other".into(),
        }],
    )
    .await;
    assert_eq!(wrong.abandon, vec![run]);
    // No heartbeat: the lease runs out and the run is interrupted.
    let at = NOW + 200_000 + LEASE + 1;
    let expired = w
        .store
        .write(move |tx| remote_runs::expire_leases(tx, at))
        .await
        .unwrap();
    assert_eq!(expired, vec![run]);
    let row = status(&w.store, run).await;
    assert_eq!(row.status, RunStatus::Interrupted);
    assert_eq!(row.error.as_deref(), Some(remote_runs::WORKER_LOST));
    let secret = claimed.promotion.created.key.clone().unwrap();
    assert!(
        !w.store
            .read(move |c| Ok(key_live(c, &secret)))
            .await
            .unwrap()
    );
    // A second pass finds nothing; the late worker is told to abandon, and
    // its finish changes nothing: an ended run is never taken back.
    let again = w
        .store
        .write(move |tx| remote_runs::expire_leases(tx, at + 1))
        .await
        .unwrap();
    assert!(again.is_empty());
    assert_eq!(beat(&w.store, pc, at + 2, held).await.abandon, vec![run]);
    assert!(
        !finish(&w.store, pc, run, &lease, at + 3, RunStatus::Succeeded)
            .await
            .unwrap()
    );
    assert_eq!(status(&w.store, run).await.status, RunStatus::Interrupted);
    let comments: i64 = w
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM comment WHERE body LIKE '%stopped answering%'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(comments, 1);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn the_lease_length_comes_from_the_worker_settings() {
    let w = world().await;
    queue(&w, 1).await;
    let pc = worker(&w.store, "pc").await;
    w.store
        .write(move |tx| {
            let actor = owner(tx);
            let settings = Settings {
                lease_secs: 60,
                ..Settings::default()
            };
            workers::update_settings(tx, NOW, &actor, pc, None, &settings)
        })
        .await
        .unwrap();
    let claimed = claim(&w.store, pc, NOW).await.unwrap();
    assert_eq!(claimed.lease_until, NOW + 60_000);
}

#[tokio::test]
async fn a_heartbeat_after_the_lease_ran_out_ends_the_run() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let pc = worker(&w.store, "pc").await;
    let claimed = claim(&w.store, pc, NOW).await.unwrap();
    let held = vec![Held {
        run_id: run,
        lease_id: claimed.lease_id.clone(),
    }];
    let answer = beat(&w.store, pc, NOW + LEASE + 1, held).await;
    assert_eq!(answer.abandon, vec![run]);
    assert_eq!(status(&w.store, run).await.status, RunStatus::Interrupted);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_cancel_request_reaches_the_worker_and_names_the_person() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let pc = worker(&w.store, "pc").await;
    let claimed = claim(&w.store, pc, NOW).await.unwrap();
    let lease = claimed.lease_id.clone();
    started(&w.store, pc, run, &lease, NOW + 1).await.unwrap();
    let person = crate::tests_support::TEST_USER_ID;
    let asked = w
        .store
        .write(move |tx| remote_runs::request_cancel(tx, NOW + 2, Some(person), run))
        .await
        .unwrap();
    assert!(asked);
    let repeat = w
        .store
        .write(move |tx| remote_runs::request_cancel(tx, NOW + 3, Some(person), run))
        .await
        .unwrap();
    assert!(!repeat);
    let answer = beat(
        &w.store,
        pc,
        NOW + 4,
        vec![Held {
            run_id: run,
            lease_id: lease.clone(),
        }],
    )
    .await;
    assert_eq!(answer.cancel, vec![run]);
    assert!(
        finish(&w.store, pc, run, &lease, NOW + 5, RunStatus::Canceled)
            .await
            .unwrap()
    );
    let events = run_events(&w.store, run).await;
    let kinds: Vec<_> = events.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(
        kinds
            .iter()
            .filter(|k| **k == "run.cancel_requested")
            .count(),
        1
    );
    let finished = events.iter().find(|e| e.kind == "run.finished").unwrap();
    assert_eq!(finished.actor, Some(person));
    assert_eq!(finished.payload["status"], "canceled");
    // Asking again after the end changes nothing.
    let late = w
        .store
        .write(move |tx| remote_runs::request_cancel(tx, NOW + 6, Some(person), run))
        .await
        .unwrap();
    assert!(!late);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_canceled_run_whose_worker_never_confirms_ends_canceled() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let pc = worker(&w.store, "pc").await;
    let claimed = claim(&w.store, pc, NOW).await.unwrap();
    started(&w.store, pc, run, &claimed.lease_id, NOW + 1)
        .await
        .unwrap();
    w.store
        .write(move |tx| remote_runs::request_cancel(tx, NOW + 2, None, run))
        .await
        .unwrap();
    w.store
        .write(|tx| remote_runs::expire_leases(tx, NOW + LEASE + 10))
        .await
        .unwrap();
    assert_eq!(status(&w.store, run).await.status, RunStatus::Canceled);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_local_or_queued_run_cannot_be_asked_to_stop_on_a_worker() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let refused = w
        .store
        .write(move |tx| remote_runs::request_cancel(tx, NOW, None, run))
        .await;
    assert!(matches!(
        rejection(refused.unwrap_err()),
        Rejection::Conflict(_)
    ));
}

#[tokio::test]
async fn a_repeated_finish_changes_nothing() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let pc = worker(&w.store, "pc").await;
    let claimed = claim(&w.store, pc, NOW).await.unwrap();
    let lease = claimed.lease_id.clone();
    started(&w.store, pc, run, &lease, NOW + 1).await.unwrap();
    assert!(
        finish(&w.store, pc, run, &lease, NOW + 2, RunStatus::Succeeded)
            .await
            .unwrap()
    );
    assert!(
        !finish(&w.store, pc, run, &lease, NOW + 3, RunStatus::Succeeded)
            .await
            .unwrap()
    );
    let finished = run_events(&w.store, run)
        .await
        .into_iter()
        .filter(|e| e.kind == "run.finished")
        .count();
    assert_eq!(finished, 1);
    let row = status(&w.store, run).await;
    assert_eq!(row.status, RunStatus::Succeeded);
    // The history keeps where it ran.
    assert_eq!(row.worker_id, Some(pc));
    // A started report after the end tells the worker to stop.
    let late = started(&w.store, pc, run, &lease, NOW + 4).await;
    assert!(matches!(
        rejection(late.unwrap_err()),
        Rejection::Conflict(_)
    ));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn revoking_a_worker_interrupts_its_runs() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let pc = worker(&w.store, "pc").await;
    let claimed = claim(&w.store, pc, NOW).await.unwrap();
    let lease = claimed.lease_id.clone();
    started(&w.store, pc, run, &lease, NOW + 1).await.unwrap();
    w.store
        .write(move |tx| {
            let actor = owner(tx);
            workers::revoke(tx, NOW + 2, &actor, pc)
        })
        .await
        .unwrap();
    let row = status(&w.store, run).await;
    assert_eq!(row.status, RunStatus::Interrupted);
    assert_eq!(row.error.as_deref(), Some(remote_runs::WORKER_REVOKED));
    let secret = claimed.promotion.created.key.clone().unwrap();
    assert!(
        !w.store
            .read(move |c| Ok(key_live(c, &secret)))
            .await
            .unwrap()
    );
    let revoked = w
        .store
        .read(|c| {
            events::read_events(
                c,
                0,
                None,
                &EventFilter {
                    kind_prefix: Some("worker.revoked".into()),
                    ..EventFilter::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(
        revoked[0].payload["interrupted_runs"],
        serde_json::json!([run])
    );
    // The revoked worker can neither report nor claim.
    let refused = w
        .store
        .write(move |tx| remote_runs::heartbeat(tx, NOW + 3, pc, None, &[]))
        .await;
    assert!(matches!(
        rejection(refused.unwrap_err()),
        Rejection::Conflict(_)
    ));
    assert!(
        !finish(&w.store, pc, run, &lease, NOW + 4, RunStatus::Succeeded)
            .await
            .unwrap()
    );
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_claimed_run_that_never_started_is_interrupted_when_the_lease_runs_out() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let pc = worker(&w.store, "pc").await;
    claim(&w.store, pc, NOW).await.unwrap();
    let expired = w
        .store
        .write(|tx| remote_runs::expire_leases(tx, NOW + LEASE + 1))
        .await
        .unwrap();
    assert_eq!(expired, vec![run]);
    assert_eq!(status(&w.store, run).await.status, RunStatus::Interrupted);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_claimed_run_that_never_started_can_go_back_to_the_queue() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let a = worker(&w.store, "pc-a").await;
    let b = worker(&w.store, "pc-b").await;
    let claimed = claim(&w.store, a, NOW).await.unwrap();
    let lease = claimed.lease_id.clone();
    let requeue = |worker: i64, lease: String, now: i64| {
        let store = w.store.clone();
        async move {
            store
                .write(move |tx| remote_runs::requeue(tx, now, worker, run, &lease, "clone failed"))
                .await
        }
    };
    assert!(requeue(a, lease.clone(), NOW + 1).await.unwrap());
    let row = status(&w.store, run).await;
    assert_eq!(row.status, RunStatus::Queued);
    assert_eq!((row.worker_id, row.lease_until), (None, None));
    let secret = claimed.promotion.created.key.clone().unwrap();
    assert!(
        !w.store
            .read(move |c| Ok(key_live(c, &secret)))
            .await
            .unwrap()
    );
    checks_green(&w.store).await;
    // A repeat changes nothing.
    assert!(!requeue(a, lease.clone(), NOW + 2).await.unwrap());
    // Another worker claims it; it starts and cannot go back.
    let second = claim(&w.store, b, NOW + 3).await.unwrap();
    assert_eq!(second.promotion.created.run.id, run);
    assert!(!requeue(a, lease, NOW + 4).await.unwrap());
    started(&w.store, b, run, &second.lease_id, NOW + 5)
        .await
        .unwrap();
    let refused = requeue(b, second.lease_id.clone(), NOW + 6).await;
    assert!(matches!(
        rejection(refused.unwrap_err()),
        Rejection::Conflict(_)
    ));
    let kinds: Vec<String> = run_events(&w.store, run)
        .await
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            "run.created",
            "run.promoted",
            "run.requeued",
            "run.promoted",
            "run.started"
        ]
    );
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_restart_leaves_a_leased_run_alone_and_extends_its_lease() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let pc = worker(&w.store, "pc").await;
    let claimed = claim(&w.store, pc, NOW).await.unwrap();
    started(&w.store, pc, run, &claimed.lease_id, NOW + 1)
        .await
        .unwrap();
    let later = NOW + 250_000;
    let reconciled = w
        .store
        .write(move |tx| runs::reconcile_startup(tx, later, "boot-2"))
        .await
        .unwrap();
    assert!(reconciled.is_empty());
    let row = status(&w.store, run).await;
    assert_eq!(row.status, RunStatus::Running);
    assert_eq!(row.lease_until, Some(later + LEASE));
    let leftovers = w
        .store
        .read(|c| runs::leftover_runs(c, "boot-2"))
        .await
        .unwrap();
    assert!(leftovers.is_empty());
    let foreign = w
        .store
        .read(|c| Ok(invariants::check_with_boot(c, "boot-2")))
        .await
        .unwrap();
    assert!(foreign.ok(), "{:#?}", foreign.failed());
    checks_green(&w.store).await;
}

#[tokio::test]
async fn invariants_catch_a_queued_run_that_a_worker_holds() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let pc = worker(&w.store, "pc").await;
    w.store
        .write(move |tx| {
            tx.execute(
                "UPDATE run SET worker_id = ?1, lease_id = 'x', lease_until = 1 WHERE id = ?2",
                [pc, run],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let report = w.store.read(|c| Ok(invariants::check(c))).await.unwrap();
    let failed: Vec<_> = report.failed().iter().map(|f| f.name).collect();
    assert!(failed.contains(&"runs.remote"), "{failed:?}");
}

#[tokio::test]
async fn a_run_whose_context_lives_on_an_offline_worker_waits_for_it() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let a = worker(&w.store, "pc-a").await;
    let b = worker(&w.store, "pc-b").await;
    let agent = w.agent;
    // Set up by hand: the run's context saved its session on worker a.
    w.store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO agent_context (id, agent_id, name, created_by, created, updated,
                                            instructions_by, worker_id)
                 VALUES (9, ?1, 'main', ?3, 1, 1, ?3, ?2)",
                [agent, a, crate::tests_support::TEST_USER_ID],
            )?;
            tx.execute("UPDATE run SET context_id = 9 WHERE id = ?1", [run])?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(claim(&w.store, b, NOW).await.is_none());
    let reason = w
        .store
        .read(move |c| remote_runs::wait_reason(c, NOW + 10 * 60_000, run))
        .await
        .unwrap();
    assert_eq!(
        reason,
        "its context's session is on worker pc-a, which is offline"
    );
    let claimed = claim(&w.store, a, NOW).await.unwrap();
    assert_eq!(claimed.promotion.created.run.id, run);
}

#[tokio::test]
async fn the_previous_schema_migrates_and_every_agent_stays_on_the_server() {
    use crate::OpenOptions;
    use crate::migrations::MIGRATIONS;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let before = MIGRATIONS.iter().position(|m| m.version == 74).unwrap();
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..before]).unwrap();
    assert_eq!(old.schema_version(), 73);
    old.write(|tx| {
        tx.execute_batch(
            "INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner');
             INSERT INTO user (id, name, kind, role) VALUES (2, 'bot', 'agent', 'agent');
             INSERT INTO agent (user_id, command, created, updated) VALUES (2, 'x', 1, 1);",
        )?;
        Ok(())
    })
    .await
    .unwrap();
    old.close().await;
    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::migrations::latest_version());
    let (placement, tool): (String, Option<String>) = store
        .read(|c| {
            Ok(c.query_row("SELECT placement, tool FROM agent", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?)
        })
        .await
        .unwrap();
    assert_eq!((placement.as_str(), tool), ("server", None));
    let refused = store
        .write(|tx| {
            tx.execute("UPDATE agent SET placement = 'moon'", [])?;
            Ok(())
        })
        .await;
    assert!(refused.is_err(), "the placement is checked by the schema");
}

#[tokio::test]
async fn a_thread_of_a_gone_worker_is_replaced_and_its_run_does_not_wait() {
    let w = world().await;
    let a = worker(&w.store, "pc-a").await;
    let b = worker(&w.store, "pc-b").await;
    let first = queue(&w, 1).await;
    w.store
        .write(move |tx| crate::threads::attach(tx, NOW, first))
        .await
        .unwrap();
    // The thread saved its session on worker a, and a run queued with it.
    let thread: i64 = w
        .store
        .write(move |tx| {
            let thread =
                tx.query_row("SELECT context_id FROM run WHERE id = ?1", [first], |r| {
                    r.get(0)
                })?;
            tx.execute(
                "UPDATE agent_context SET session_ref = 's', worker_id = ?1 WHERE id = ?2",
                [a, thread],
            )?;
            Ok(thread)
        })
        .await
        .unwrap();
    assert!(claim(&w.store, b, NOW).await.is_none(), "a is only offline");

    w.store
        .write(move |tx| {
            let who = owner(tx);
            workers::revoke(tx, NOW, &who, a)
        })
        .await
        .unwrap();
    let claimed = claim(&w.store, b, NOW).await.unwrap();
    assert_eq!(claimed.promotion.created.run.id, first);
    let (next, why): (i64, Option<String>) = w
        .store
        .write(move |tx| {
            crate::threads::attach(tx, NOW, first)?;
            let next = tx.query_row("SELECT context_id FROM run WHERE id = ?1", [first], |r| {
                r.get(0)
            })?;
            Ok((next, crate::threads::replaced(tx, next)?))
        })
        .await
        .unwrap();
    assert_ne!(next, thread);
    assert_eq!(
        why.as_deref(),
        Some("the worker pc-a, which the team's thread on this card was made on, was removed")
    );
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_first_thread_takes_over_the_session_of_the_teams_last_run_on_the_card() {
    let w = world().await;
    let a = worker(&w.store, "pc-a").await;
    let first = queue(&w, 1).await;
    let second = queue(&w, 2).await;
    let agent = w.agent;
    let (earlier, later) = w
        .store
        .write(move |tx| {
            // A run from when sessions were kept per project context.
            let config = agents::agent_config(tx, agent)?;
            let user = config.user_id;
            tx.execute(
                "INSERT INTO project_context (id, project_id, name, instructions)
                 VALUES (1, 1, 'area', '')",
                [],
            )?;
            tx.execute(
                "INSERT INTO agent_context (id, agent_id, name, created_by, created, updated,
                     instructions_by, project_owned, session_ref, worker_id)
                 VALUES (900, ?1, 'area', ?2, 1, 1, ?2, 1, 'saved', ?3)",
                [agent, user, a],
            )?;
            tx.execute(
                "INSERT INTO project_context_session
                     (session_id, context_id, agent_id, revision, generation, profile)
                 VALUES (900, 1, ?1, 1, 0, ?2)",
                rusqlite::params![agent, crate::project_contexts::launch_profile(&config)],
            )?;
            tx.execute(
                "UPDATE run SET status = 'succeeded', finished = ?2, context_id = 900
                 WHERE id = ?1",
                [first, NOW],
            )?;
            // The next run of the team is on the same card.
            tx.execute(
                "UPDATE run SET issue_id = (SELECT issue_id FROM run WHERE id = ?1),
                     worker_id = ?3 WHERE id = ?2",
                [first, second, a],
            )?;
            crate::threads::attach(tx, NOW, second)?;
            let thread = |id: i64| {
                tx.query_row(
                    "SELECT c.id, c.session_ref FROM run r
                     JOIN agent_context c ON c.id = r.context_id WHERE r.id = ?1",
                    [id],
                    |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)),
                )
            };
            Ok((thread(first)?, thread(second)?))
        })
        .await
        .unwrap();
    assert_ne!(later.0, earlier.0);
    assert_eq!(later.1.as_deref(), Some("saved"));
}

#[tokio::test]
async fn a_queued_question_says_which_team_will_answer_and_that_it_waits_for_a_runner() {
    let w = world().await;
    let run = queue(&w, 1).await;
    let comment = w
        .store
        .write(move |tx| {
            let author = owner(tx).user_id;
            tx.execute(
                "INSERT INTO comment (issue_id, author_id, body, created)
                 SELECT issue_id, ?2, 'why?', 1 FROM run WHERE id = ?1",
                [run, author],
            )?;
            let comment = tx.last_insert_rowid();
            tx.execute(
                "UPDATE run SET question_id = ?2 WHERE id = ?1",
                [run, comment],
            )?;
            Ok(comment)
        })
        .await
        .unwrap();
    let found = w
        .store
        .read(|c| crate::questions::on_card(c, NOW, "TRK", 1))
        .await
        .unwrap();
    let pending = &found.pending[&comment][0];
    assert_eq!((pending.run_id, pending.team.as_str()), (run, "remote"));
    assert_eq!(pending.waiting.as_deref(), Some("no worker has claude"));
}
