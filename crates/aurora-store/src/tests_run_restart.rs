//! A run that ended at the provider's usage limit is followed by one waiting
//! run: when it is queued, when it starts, when it is not made, and that it is
//! never made twice.

use crate::Store;
use crate::agents::{self, AgentPatch};
use crate::run_restart::{self, MARGIN_MS};
use crate::runs::{self, LimitHit, Limits, Outcome, RunStatus, get_run};
use crate::tests_0019::{finish, started, world};

const T0: i64 = 1_000_000_000;
const HOUR: i64 = 3_600_000;

fn limit(reset_at: Option<i64>) -> Outcome {
    let mut outcome = Outcome::new(RunStatus::Canceled).error("usage limit reached");
    outcome.limit_hit = Some(LimitHit { reset_at });
    outcome
}

/// The runs of the issue, oldest first: (id, status, restart_of, not_before,
/// restart_attempt).
async fn runs_of(store: &Store, number: i64) -> Vec<(i64, String, Option<i64>, Option<i64>, i64)> {
    store
        .read(move |c| {
            let mut stmt = c.prepare(
                "SELECT r.id, r.status, r.restart_of, r.not_before, r.restart_attempt
                 FROM run r JOIN issue i ON i.id = r.issue_id
                 WHERE i.number = ?1 AND i.project_id = (SELECT id FROM project WHERE key = 'TRK')
                 ORDER BY r.id",
            )?;
            let rows = stmt.query_map([number], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .unwrap()
}

async fn limit_notices(store: &Store) -> i64 {
    store
        .read(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM notification WHERE kind = 'limit_reached'",
                [],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap()
}

async fn sql(store: &Store, text: &'static str) {
    store
        .write(move |tx| {
            tx.execute_batch(text)?;
            Ok(())
        })
        .await
        .unwrap();
}

/// A scheduler pass at `now`; the ids of the runs it started.
async fn pass(store: &Store, now: i64) -> Vec<i64> {
    store
        .write(move |tx| {
            let done = runs::schedule(tx, now, "boot-2", None, &Limits::default(), true)?;
            Ok(done
                .promoted
                .iter()
                .map(|p| p.created.run.id)
                .collect::<Vec<_>>())
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_known_reset_queues_one_run_that_waits_for_it() {
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    let reset = T0 + 5 * HOUR;
    assert!(finish(&store, run, T0, limit(Some(reset))).await);

    let all = runs_of(&store, 1).await;
    assert_eq!(all.len(), 2, "{all:?}");
    let (id, status, of, not_before, attempt) = all[1].clone();
    assert_eq!(
        (status.as_str(), of, not_before, attempt),
        ("queued", Some(run), Some(reset + MARGIN_MS), 1)
    );
    let restart = store.read(move |c| get_run(c, id)).await.unwrap();
    assert_eq!(restart.run.agent_id, agent);
    assert_eq!(restart.message, "hello", "a person's own message is kept");
    assert_eq!(limit_notices(&store).await, 0, "no one is asked yet");

    assert!(pass(&store, T0 + HOUR).await.is_empty());
    assert!(pass(&store, reset + MARGIN_MS - 1).await.is_empty());
    assert_eq!(pass(&store, reset + MARGIN_MS).await, vec![id]);
    store.close().await;
}

#[tokio::test]
async fn an_unknown_reset_waits_the_configured_time_and_gives_up_after_the_tries() {
    let (_dir, store, agent, _) = world().await;
    let mut run = started(&store, agent, "TRK", 1).await;
    let mut now = T0;
    for attempt in 1..=3 {
        assert!(finish(&store, run, now, limit(None)).await);
        let all = runs_of(&store, 1).await;
        let last = all.last().cloned().unwrap();
        assert_eq!(all.len(), attempt + 1, "{all:?}");
        assert_eq!(
            (last.1.as_str(), last.2, last.3, last.4),
            (
                "queued",
                Some(run),
                Some(now + run_restart::DEFAULT_UNKNOWN_WAIT_MS),
                attempt as i64
            )
        );
        run = last.0;
        now += HOUR + 1;
    }
    // The fourth hit is the last: nothing more is queued and a person is told.
    assert_eq!(limit_notices(&store).await, 0);
    assert!(finish(&store, run, now, limit(None)).await);
    assert_eq!(runs_of(&store, 1).await.len(), 4);
    assert_eq!(limit_notices(&store).await, 1);
    store.close().await;
}

#[tokio::test]
async fn a_repeated_end_makes_no_second_restart() {
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    assert!(finish(&store, run, T0, limit(Some(T0 + HOUR))).await);
    assert!(!finish(&store, run, T0 + 1, limit(Some(T0 + HOUR))).await);
    assert_eq!(runs_of(&store, 1).await.len(), 2);
    // Even a direct second attempt is refused by the database.
    let again = store
        .write(move |tx| {
            tx.execute(
                "UPDATE run SET restart_of = ?1 WHERE id = (SELECT MAX(id) FROM run)",
                [run],
            )?;
            tx.execute(
                "INSERT INTO run (agent_id, issue_id, project_id, reason, status, boot_id, message,
                                  created, restart_of)
                 SELECT agent_id, issue_id, project_id, reason, 'canceled', boot_id, message,
                        created, ?1 FROM run WHERE id = ?1",
                [run],
            )?;
            Ok(())
        })
        .await;
    assert!(again.is_err());
    store.close().await;
}

#[tokio::test]
async fn a_waiting_restart_survives_a_restart_of_the_server() {
    let (dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    let reset = T0 + 2 * HOUR;
    assert!(finish(&store, run, T0, limit(Some(reset))).await);
    store.close().await;

    let store = Store::open(dir.path().join("test.db")).unwrap();
    let all = runs_of(&store, 1).await;
    assert_eq!(all.len(), 2);
    assert!(pass(&store, reset).await.is_empty());
    assert_eq!(pass(&store, reset + MARGIN_MS).await, vec![all[1].0]);
    store.close().await;
}

#[tokio::test]
async fn a_person_can_cancel_or_start_a_waiting_run_now() {
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    assert!(finish(&store, run, T0, limit(Some(T0 + 5 * HOUR))).await);
    let waiting = runs_of(&store, 1).await[1].0;

    let refused = store.write(move |tx| run_restart::start_now(tx, run)).await;
    assert!(refused.is_err(), "a finished run is not waiting");
    assert!(pass(&store, T0 + 1).await.is_empty());
    store
        .write(move |tx| run_restart::start_now(tx, waiting))
        .await
        .unwrap();
    assert_eq!(pass(&store, T0 + 1).await, vec![waiting]);
    store.close().await;
}

#[tokio::test]
async fn cancel_ends_the_waiting_run_and_makes_no_new_one() {
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    assert!(finish(&store, run, T0, limit(Some(T0 + 5 * HOUR))).await);
    let waiting = runs_of(&store, 1).await[1].0;
    assert!(finish(&store, waiting, T0 + 1, Outcome::new(RunStatus::Canceled)).await);
    let all = runs_of(&store, 1).await;
    assert_eq!(all.len(), 2);
    assert_eq!(all[1].1, "canceled");
    assert!(pass(&store, T0 + 10 * HOUR).await.is_empty());
    store.close().await;
}

#[tokio::test]
async fn no_restart_when_the_card_agent_or_setting_says_no() {
    // Completed card.
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    sql(
        &store,
        "UPDATE issue SET column_id = (SELECT c.id FROM \"column\" c
                                       WHERE c.project_id = issue.project_id
                                         AND c.state_type = 'completed')
         WHERE number = 1 AND project_id = (SELECT id FROM project WHERE key = 'TRK')",
    )
    .await;
    assert!(finish(&store, run, T0, limit(Some(T0 + HOUR))).await);
    assert_eq!(runs_of(&store, 1).await.len(), 1, "completed card");
    assert_eq!(limit_notices(&store).await, 1);

    // Archived card.
    let run = started(&store, agent, "TRK", 2).await;
    sql(
        &store,
        "UPDATE issue SET archived = 1 WHERE number = 2
           AND project_id = (SELECT id FROM project WHERE key = 'TRK')",
    )
    .await;
    assert!(finish(&store, run, T0, limit(Some(T0 + HOUR))).await);
    assert_eq!(runs_of(&store, 2).await.len(), 1, "archived card");

    // Reassigned: the run was started by the assignment, and the card now has
    // nobody on it.
    let run = started(&store, agent, "TRK", 3).await;
    sql(
        &store,
        "UPDATE run SET reason = 'assigned' WHERE id = (SELECT MAX(id) FROM run)",
    )
    .await;
    assert!(finish(&store, run, T0, limit(Some(T0 + HOUR))).await);
    assert_eq!(runs_of(&store, 3).await.len(), 1, "reassigned card");
    store.close().await;
}

#[tokio::test]
async fn no_restart_for_a_disabled_agent_or_one_with_the_setting_off() {
    let (_dir, store, bot, helper) = world().await;
    store
        .write(move |tx| {
            agents::update_agent(
                tx,
                T0,
                &crate::tests_support::test_actor(tx),
                bot,
                AgentPatch {
                    auto_restart: Some(false),
                    ..AgentPatch::default()
                },
            )
            .map(|_| ())
        })
        .await
        .unwrap();
    let run = started(&store, bot, "TRK", 1).await;
    assert!(finish(&store, run, T0, limit(Some(T0 + HOUR))).await);
    assert_eq!(runs_of(&store, 1).await.len(), 1, "setting off");
    assert_eq!(limit_notices(&store).await, 1);

    let run = started(&store, helper, "TRK", 2).await;
    store
        .write(move |tx| {
            agents::update_agent(
                tx,
                T0,
                &crate::tests_support::test_actor(tx),
                helper,
                AgentPatch {
                    enabled: Some(false),
                    ..AgentPatch::default()
                },
            )
            .map(|_| ())
        })
        .await
        .unwrap();
    assert!(finish(&store, run, T0, limit(Some(T0 + HOUR))).await);
    assert_eq!(runs_of(&store, 2).await.len(), 1, "disabled agent");
    store.close().await;
}

#[tokio::test]
async fn a_waiting_restart_is_canceled_when_the_card_is_done_meanwhile() {
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    assert!(finish(&store, run, T0, limit(Some(T0 + HOUR))).await);
    let waiting = runs_of(&store, 1).await[1].0;
    sql(
        &store,
        "UPDATE issue SET column_id = (SELECT c.id FROM \"column\" c
                                       WHERE c.project_id = issue.project_id
                                         AND c.state_type = 'completed')
         WHERE number = 1 AND project_id = (SELECT id FROM project WHERE key = 'TRK')",
    )
    .await;
    assert!(pass(&store, T0 + 2 * HOUR).await.is_empty());
    let got = store.read(move |c| get_run(c, waiting)).await.unwrap().run;
    assert_eq!(got.status, RunStatus::Canceled);
    assert_eq!(got.error.as_deref(), Some("card completed"));
    store.close().await;
}

#[tokio::test]
async fn a_newer_run_of_the_card_stops_a_restart() {
    let (_dir, store, agent, _) = world().await;
    let old = started(&store, agent, "TRK", 1).await;
    assert!(finish(&store, old, T0, Outcome::new(RunStatus::Succeeded)).await);
    let newer = started(&store, agent, "TRK", 1).await;
    assert!(finish(&store, newer, T0 + 1, Outcome::new(RunStatus::Succeeded)).await);
    // Restarting the older run would now be a second run after the newer one.
    let problem = store
        .write(move |tx| run_restart::problem(tx, old, None))
        .await
        .unwrap();
    assert_eq!(problem.as_deref(), Some("a newer run exists"));
    store.close().await;
}

#[tokio::test]
async fn other_queued_runs_of_the_agent_wait_for_the_reset_too() {
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    let reset = T0 + 3 * HOUR;
    assert!(finish(&store, run, T0, limit(Some(reset))).await);
    // A queued run of another card: no room is the reason it waits.
    let other = store
        .write(move |tx| {
            let created = runs::create_run(
                tx,
                T0 + 1,
                None,
                runs::NewRun {
                    agent_id: agent,
                    project: "TRK".into(),
                    number: 2,
                    reason: runs::RunReason::Manual,
                    trigger_event_id: None,
                    message: Some("hi".into()),
                    template_source: Some("inline".into()),
                    template_id: None,
                    edited: true,
                    boot_id: "boot-1".into(),
                    failed: None,
                    worktree_root: None,
                    base_branch: None,
                    comment_id: None,
                    limits: Some(Limits {
                        max_runs: 0,
                        max_queued_per_agent: 10,
                        max_queue_wait_ms: 0,
                    }),
                },
            )?;
            Ok(created.run.id)
        })
        .await
        .unwrap();
    assert_eq!(get_status(&store, other).await, RunStatus::Queued);
    assert!(
        pass(&store, T0 + HOUR).await.is_empty(),
        "the limit still holds"
    );
    assert_eq!(
        pass(&store, reset + 1).await,
        vec![other],
        "after the reset it goes first; the restart waits for its own time"
    );
    store.close().await;
}

async fn get_status(store: &Store, id: i64) -> RunStatus {
    store
        .read(move |c| get_run(c, id))
        .await
        .unwrap()
        .run
        .status
}
