//! Runs the model provider's usage limit ended: the end reason, its event, the
//! failure count, the per-agent and per-day totals and the dashboard's rows.

use crate::dashboard::{self, DAY_MS, Outcome as DashOutcome};
use crate::runs::{self, LimitHit, Outcome, RunStatus, Usage, failed_runs, get_run};
use crate::tests_0019::{finish, started, world};

/// 2024-10-04 00:00 UTC.
const DAY_START: i64 = 20_000 * DAY_MS;

fn limit(reset_at: Option<i64>) -> Outcome {
    let mut outcome = Outcome::new(RunStatus::Canceled).error("usage limit reached");
    outcome.limit_hit = Some(LimitHit { reset_at });
    outcome
}

async fn events(store: &crate::Store, kind: &'static str) -> Vec<serde_json::Value> {
    store
        .read(move |c| {
            let mut stmt =
                c.prepare("SELECT payload_json FROM event WHERE kind = ?1 ORDER BY id")?;
            let rows = stmt.query_map([kind], |r| r.get::<_, String>(0))?;
            Ok(rows
                .map(|text| serde_json::from_str(&text.unwrap()).unwrap())
                .collect())
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_limit_hit_is_stored_with_its_reset_and_written_with_an_event_once() {
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    let reset = DAY_START + 5 * 3_600_000;
    assert!(finish(&store, run, DAY_START, limit(Some(reset))).await);

    let got = store.read(move |c| get_run(c, run)).await.unwrap().run;
    assert_eq!(got.status, RunStatus::Canceled);
    assert!(got.limit_hit);
    assert_eq!(got.limit_reset_at, Some(reset));
    assert_eq!(got.budget_stop, None);

    let hits = events(&store, "run.limit_hit").await;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["agent_id"], agent);
    assert_eq!(hits[0]["reset_at"], reset);
    let finished = events(&store, "run.finished").await;
    assert_eq!(finished[0]["limit_hit"]["reset_at"], reset);

    // A repeated end changes nothing and writes no second event.
    assert!(!finish(&store, run, DAY_START + 1, limit(Some(reset + 1))).await);
    assert_eq!(events(&store, "run.limit_hit").await.len(), 1);
    store.close().await;
}

#[tokio::test]
async fn a_limit_hit_without_a_reset_time_says_so_and_a_normal_run_has_no_event() {
    let (_dir, store, agent, _) = world().await;
    let hit = started(&store, agent, "TRK", 1).await;
    assert!(finish(&store, hit, DAY_START, limit(None)).await);
    let ok = started(&store, agent, "TRK", 2).await;
    assert!(finish(&store, ok, DAY_START, Outcome::new(RunStatus::Succeeded)).await);

    let got = store.read(move |c| get_run(c, hit)).await.unwrap().run;
    assert_eq!((got.limit_hit, got.limit_reset_at), (true, None));
    let plain = store.read(move |c| get_run(c, ok)).await.unwrap().run;
    assert_eq!((plain.limit_hit, plain.limit_reset_at), (false, None));
    let hits = events(&store, "run.limit_hit").await;
    assert_eq!(hits.len(), 1);
    assert!(hits[0]["reset_at"].is_null());
    store.close().await;
}

#[tokio::test]
async fn a_limit_hit_must_end_canceled() {
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    let mut outcome = Outcome::new(RunStatus::Failed);
    outcome.limit_hit = Some(LimitHit { reset_at: None });
    let refused = store
        .write(move |tx| runs::finish_run(tx, DAY_START, None, run, outcome))
        .await;
    assert!(refused.is_err());
    store.close().await;
}

#[tokio::test]
async fn a_limit_hit_is_not_counted_as_a_failed_run_of_the_card() {
    let (_dir, store, agent, _) = world().await;
    let issue = 1;
    // Each hit would otherwise leave a waiting restart on the card.
    store
        .write(move |tx| {
            let actor = crate::tests_support::test_actor(tx);
            crate::agents::update_agent(
                tx,
                5,
                &actor,
                agent,
                crate::agents::AgentPatch {
                    auto_restart: Some(false),
                    ..Default::default()
                },
            )
            .map(|_| ())
        })
        .await
        .unwrap();
    for status in [RunStatus::Failed, RunStatus::Failed] {
        let run = started(&store, agent, "TRK", 1).await;
        assert!(finish(&store, run, DAY_START, Outcome::new(status)).await);
    }
    for _ in 0..3 {
        let run = started(&store, agent, "TRK", 1).await;
        assert!(finish(&store, run, DAY_START, limit(None)).await);
    }
    let failed = store.read(move |c| failed_runs(c, issue)).await.unwrap();
    assert_eq!(failed, 2, "the three limit hits are not failures");
    store.close().await;
}

#[tokio::test]
async fn totals_per_agent_day_and_project_count_limit_hits_and_working_time() {
    let (_dir, store, bot, helper) = world().await;
    let mut with_usage = Outcome::new(RunStatus::Succeeded);
    with_usage.usage = Some(Usage {
        input_tokens: Some(100),
        output_tokens: Some(40),
        cost_micros: Some(10_000),
        duration_ms: None,
    });
    // bot: a good run and a limit hit on day 1, a limit hit on day 2 (other project).
    let a = started(&store, bot, "TRK", 1).await;
    finish(&store, a, DAY_START + 1_011, with_usage).await;
    let b = started(&store, bot, "TRK", 2).await;
    finish(&store, b, DAY_START + 2_011, limit(None)).await;
    let c = started(&store, bot, "OTH", 1).await;
    finish(&store, c, DAY_START + DAY_MS + 3_011, limit(None)).await;
    // helper: one good run on day 2.
    let d = started(&store, helper, "TRK", 3).await;
    finish(
        &store,
        d,
        DAY_START + DAY_MS + 4_011,
        Outcome::new(RunStatus::Succeeded),
    )
    .await;

    let from = "2024-10-04";
    let report = store
        .read(move |c| runs::usage_report(c, Some(from), Some("2024-10-05"), None))
        .await
        .unwrap();
    assert_eq!(report.total.runs, 4);
    assert_eq!(report.total.limit_hits, 2);
    let agent = |name: &str| {
        report
            .by_agent
            .iter()
            .find(|g| g.name == name)
            .map(|g| g.totals.clone())
            .unwrap()
    };
    let bot_totals = agent("bot");
    assert_eq!((bot_totals.runs, bot_totals.limit_hits), (3, 2));
    assert_eq!(bot_totals.input_tokens, 100);
    // Each run started at 11 ms and ended 1, 2 and 3 s after DAY_START (the
    // third a day later): its time is end minus start.
    let expected = [1_011, 2_011, DAY_MS + 3_011]
        .iter()
        .map(|end| DAY_START + end - 11)
        .sum::<i64>();
    assert_eq!(bot_totals.duration_ms, expected);
    assert_eq!(agent("helper").limit_hits, 0);
    let days: Vec<_> = report
        .by_day
        .iter()
        .map(|g| (g.name.as_str(), g.totals.runs, g.totals.limit_hits))
        .collect();
    assert_eq!(days, vec![("2024-10-04", 2, 1), ("2024-10-05", 2, 1)]);
    let projects: Vec<_> = report
        .by_project
        .iter()
        .map(|g| (g.name.as_str(), g.totals.limit_hits))
        .collect();
    assert_eq!(projects, vec![("OTH", 1), ("TRK", 1)]);
    store.close().await;
}

#[tokio::test]
async fn the_dashboard_gives_each_agent_today_and_seven_days_with_the_last_hit_and_reset() {
    let (_dir, store, bot, helper) = world().await;
    let now = DAY_START + 12 * 3_600_000;
    // bot: ended 6 days ago (inside the 7 days), 7 days ago (outside), and a
    // limit hit today whose reset is still ahead.
    let old = started(&store, bot, "TRK", 1).await;
    finish(
        &store,
        old,
        DAY_START - 7 * DAY_MS + 1_011,
        Outcome::new(RunStatus::Succeeded),
    )
    .await;
    let inside = started(&store, bot, "TRK", 1).await;
    finish(
        &store,
        inside,
        DAY_START - 6 * DAY_MS + 1_011,
        Outcome::new(RunStatus::Failed),
    )
    .await;
    let hit = started(&store, bot, "TRK", 1).await;
    let reset = now + 3_600_000;
    finish(&store, hit, now - 60_000, limit(Some(reset))).await;
    // helper: a limit hit three days ago whose reset has passed.
    let past = started(&store, helper, "TRK", 2).await;
    finish(
        &store,
        past,
        DAY_START - 3 * DAY_MS + 5_011,
        limit(Some(DAY_START - 2 * DAY_MS)),
    )
    .await;

    let d = store
        .read(move |c| dashboard::dashboard(c, now, None))
        .await
        .unwrap();
    let by_name = |name: &str| d.agents.iter().find(|a| a.agent == name).unwrap().clone();
    let bot_row = by_name("bot");
    assert_eq!((bot_row.today.runs, bot_row.today.limit_hits), (1, 1));
    assert_eq!(
        (bot_row.week.runs, bot_row.week.limit_hits),
        (2, 1),
        "the run from 7 days ago is outside"
    );
    assert_eq!(bot_row.last_limit_hit, Some(now - 60_000));
    assert_eq!(bot_row.expected_reset, Some(reset));
    let helper_row = by_name("helper");
    assert_eq!(helper_row.today.runs, 0);
    assert_eq!((helper_row.week.runs, helper_row.week.limit_hits), (1, 1));
    assert_eq!(
        helper_row.last_limit_hit,
        Some(DAY_START - 3 * DAY_MS + 5_011)
    );
    assert_eq!(
        helper_row.expected_reset, None,
        "that reset time has passed"
    );

    let outcomes: Vec<_> = d.recent.iter().map(|r| r.outcome).collect();
    assert!(outcomes.contains(&DashOutcome::LimitHit));
    store.close().await;
}

#[tokio::test]
async fn a_restricted_key_sees_agent_usage_of_its_projects_only() {
    let (_dir, store, bot, _) = world().await;
    let now = DAY_START + 3_600_000;
    let run = started(&store, bot, "OTH", 1).await;
    finish(&store, run, now - 1_000, limit(None)).await;
    let d = store
        .read(move |c| dashboard::dashboard(c, now, Some(&["TRK".to_string()])))
        .await
        .unwrap();
    assert!(d.agents.is_empty());
    store.close().await;
}
