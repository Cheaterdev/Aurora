//! The dashboard's queries: active runs, the queue, the last finished runs,
//! cost of the UTC day and throughput buckets. Runs are inserted as rows so
//! the tests control every timestamp.

use crate::Store;
use crate::agents::{self, NewAgent};
use crate::dashboard::{self, DAY_MS, HOUR_MS, Outcome};
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::{projects, test_actor};

/// 2024-10-04 00:00 UTC.
const DAY_START: i64 = 20_000 * DAY_MS;
const NOW: i64 = DAY_START + 30 * 60_000;

/// Projects TRK (issues 1 to 3) and OTH (issue 1), agents `bot` and `helper`
/// allowed in both. Returns the store and the agent ids.
async fn world() -> (tempfile::TempDir, Store, i64, i64) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (a, b) = store
        .write(|tx| {
            let actor = test_actor(tx);
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_project(tx, 1, "OTH", "Other", None)?;
            projects::create_issue_type(tx, 1, "TRK", "Task")?;
            projects::create_issue_type(tx, 1, "OTH", "Task")?;
            for (key, title) in [
                ("TRK", "first issue"),
                ("TRK", "second issue"),
                ("TRK", "third issue"),
                ("OTH", "other issue"),
            ] {
                issues::create_issue(
                    tx,
                    2,
                    key,
                    NewIssue {
                        title: title.into(),
                        ..NewIssue::default()
                    },
                )?;
            }
            let mut ids = Vec::new();
            for name in ["bot", "helper"] {
                ids.push(
                    agents::create_agent(
                        tx,
                        3,
                        &actor,
                        NewAgent {
                            name: Some(name.into()),
                            command: "x".into(),
                            projects: vec!["TRK".into(), "OTH".into()],
                            max_concurrent: Some(1),
                            ..NewAgent::default()
                        },
                    )?
                    .id,
                );
            }
            Ok((ids[0], ids[1]))
        })
        .await
        .unwrap();
    (dir, store, a, b)
}

/// One run row. Issue ids follow creation order: TRK-1..3 are 1..3, OTH-1 is 4.
#[derive(Clone, Copy)]
struct Row {
    agent: i64,
    issue: i64,
    status: &'static str,
    started: Option<i64>,
    finished: Option<i64>,
    queued_at: Option<i64>,
    duration_ms: Option<i64>,
    cost_micros: Option<i64>,
    budget_stop: Option<&'static str>,
}

impl Row {
    fn new(agent: i64, issue: i64, status: &'static str) -> Row {
        Row {
            agent,
            issue,
            status,
            started: None,
            finished: None,
            queued_at: None,
            duration_ms: None,
            cost_micros: None,
            budget_stop: None,
        }
    }

    fn ended(agent: i64, issue: i64, status: &'static str, finished: i64) -> Row {
        Row {
            started: Some(finished - 1000),
            finished: Some(finished),
            duration_ms: Some(1000),
            ..Row::new(agent, issue, status)
        }
    }

    fn cost(self, micros: i64) -> Row {
        Row {
            cost_micros: Some(micros),
            ..self
        }
    }
}

async fn insert(store: &Store, rows: Vec<Row>) {
    store
        .write(move |tx| {
            for row in rows {
                let project: i64 = if row.issue == 4 { 2 } else { 1 };
                tx.execute(
                    "INSERT INTO run (agent_id, issue_id, project_id, reason, status, boot_id,
                                      message, created, queued_at, started, finished, duration_ms,
                                      cost_micros, budget_stop)
                     VALUES (?1, ?2, ?3, 'manual', ?4, 'boot', 'hi', ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    rusqlite::params![
                        row.agent,
                        row.issue,
                        project,
                        row.status,
                        row.started
                            .or(row.finished)
                            .unwrap_or(row.queued_at.unwrap_or(1))
                            - 1,
                        row.queued_at,
                        row.started,
                        row.finished,
                        row.duration_ms,
                        row.cost_micros,
                        row.budget_stop,
                    ],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
}

async fn dash(store: &Store, now: i64, allowed: Option<Vec<String>>) -> dashboard::Dashboard {
    store
        .read(move |c| dashboard::dashboard(c, now, allowed.as_deref()))
        .await
        .unwrap()
}

#[tokio::test]
async fn an_empty_database_gives_empty_sections_and_zero_buckets() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let d = dash(&store, NOW, None).await;
    assert!(d.active.is_empty() && d.queued.is_empty() && d.recent.is_empty());
    assert_eq!(d.queued_total, 0);
    assert_eq!(d.cost_today.day, "2024-10-04");
    assert_eq!(d.cost_today.total.runs, 0);
    assert!(d.cost_today.by_agent.is_empty());
    assert_eq!(d.throughput.hourly.len(), 24);
    assert_eq!(d.throughput.daily.len(), 14);
    assert!(
        d.throughput
            .hourly
            .iter()
            .chain(&d.throughput.daily)
            .all(|b| b.finished == 0 && b.succeeded == 0)
    );
    assert_eq!(d.throughput.hourly[23].start, DAY_START);
    assert_eq!(d.throughput.daily[13].start, DAY_START);
    assert_eq!(d.throughput.daily[0].start, DAY_START - 13 * DAY_MS);
    store.close().await;
}

#[tokio::test]
async fn active_queued_and_finished_runs_are_listed_with_their_issue_titles() {
    let (_dir, store, bot, helper) = world().await;
    insert(
        &store,
        vec![
            Row {
                started: Some(NOW - 5000),
                ..Row::new(bot, 1, "running")
            },
            Row {
                started: Some(NOW - 9000),
                ..Row::new(helper, 4, "running")
            },
            Row {
                queued_at: Some(NOW - 3000),
                ..Row::new(bot, 2, "queued")
            },
            Row {
                queued_at: Some(NOW - 2000),
                ..Row::new(bot, 3, "queued")
            },
            Row::ended(bot, 1, "succeeded", NOW - 40_000).cost(250_000),
            Row::ended(bot, 2, "failed", NOW - 30_000),
            Row::ended(bot, 2, "interrupted", NOW - 20_000),
            Row::ended(bot, 3, "canceled", NOW - 10_000),
            Row {
                budget_stop: Some("duration"),
                ..Row::ended(bot, 3, "canceled", NOW - 5_000)
            },
        ],
    )
    .await;
    let d = dash(&store, NOW, None).await;

    let active: Vec<_> = d
        .active
        .iter()
        .map(|r| {
            (
                r.issue.as_str(),
                r.title.as_str(),
                r.agent.as_str(),
                r.since,
            )
        })
        .collect();
    assert_eq!(
        active,
        vec![
            ("OTH-1", "other issue", "helper", NOW - 9000),
            ("TRK-1", "first issue", "bot", NOW - 5000),
        ],
        "oldest first"
    );

    let queue: Vec<_> = d
        .queued
        .iter()
        .map(|q| (q.issue.as_str(), q.title.as_str(), q.position, q.waiting_on))
        .collect();
    assert_eq!(
        queue,
        vec![
            ("TRK-2", "second issue", 1, "agent"),
            ("TRK-3", "third issue", 2, "agent"),
        ]
    );
    assert_eq!(d.queued[0].queued_at, NOW - 3000);

    let outcomes: Vec<_> = d.recent.iter().map(|r| r.outcome).collect();
    assert_eq!(
        outcomes,
        vec![
            Outcome::StoppedByBudget,
            Outcome::Canceled,
            Outcome::Interrupted,
            Outcome::Failed,
            Outcome::Finished,
        ],
        "newest first"
    );
    assert_eq!(d.recent[4].cost_micros, Some(250_000));
    assert_eq!(d.recent[3].cost_micros, None, "not reported is not 0");
    assert_eq!(d.recent[4].duration_ms, Some(1000));
    store.close().await;
}

#[tokio::test]
async fn only_the_last_twenty_finished_runs_are_listed() {
    let (_dir, store, bot, _) = world().await;
    let rows = (0..25)
        .map(|n| Row::ended(bot, 1, "succeeded", NOW - 100_000 + n * 1000))
        .collect();
    insert(&store, rows).await;
    let d = dash(&store, NOW, None).await;
    assert_eq!(d.recent.len(), 20);
    assert_eq!(d.recent[0].finished, NOW - 100_000 + 24 * 1000);
    assert_eq!(d.recent[19].finished, NOW - 100_000 + 5 * 1000);
    store.close().await;
}

#[tokio::test]
async fn cost_today_counts_the_utc_day_only_and_never_turns_missing_into_zero() {
    let (_dir, store, bot, helper) = world().await;
    insert(
        &store,
        vec![
            // Yesterday's last millisecond and tomorrow's first are outside today.
            Row::ended(bot, 1, "succeeded", DAY_START - 1).cost(900_000),
            Row::ended(bot, 1, "succeeded", DAY_START + DAY_MS).cost(900_000),
            Row::ended(bot, 1, "succeeded", DAY_START).cost(100_000),
            Row::ended(bot, 2, "succeeded", DAY_START + 1000).cost(300_000),
            Row::ended(bot, 2, "failed", DAY_START + 2000),
            Row::ended(helper, 3, "succeeded", DAY_START + 3000),
        ],
    )
    .await;
    let d = dash(&store, NOW, None).await;
    assert_eq!(d.cost_today.total.runs, 4);
    assert_eq!(d.cost_today.total.runs_with_cost, 2);
    assert_eq!(d.cost_today.total.cost_micros, 400_000);
    let by_agent: Vec<_> = d
        .cost_today
        .by_agent
        .iter()
        .map(|g| {
            (
                g.name.as_str(),
                g.totals.runs,
                g.totals.runs_with_cost,
                g.totals.cost_micros,
            )
        })
        .collect();
    assert_eq!(
        by_agent,
        vec![("bot", 3, 2, 400_000), ("helper", 1, 0, 0)],
        "helper reported no cost: it has runs but runs_with_cost 0"
    );

    let none = dash(&store, DAY_START + 10 * DAY_MS, None).await;
    assert_eq!(none.cost_today.total.runs, 0);
    store.close().await;
}

#[tokio::test]
async fn throughput_buckets_split_at_the_utc_hour_and_day_boundaries() {
    let (_dir, store, bot, _) = world().await;
    let mut rows = vec![
        Row::ended(bot, 1, "succeeded", DAY_START - 1),
        Row::ended(bot, 1, "failed", DAY_START),
        Row::ended(bot, 1, "succeeded", DAY_START + 1),
        // Last hour of the window, first millisecond after it, and the old edge.
        Row::ended(bot, 1, "succeeded", NOW - 23 * HOUR_MS - 30 * 60_000),
        Row::ended(bot, 1, "succeeded", DAY_START - 24 * HOUR_MS),
        Row::ended(bot, 1, "succeeded", DAY_START - 13 * DAY_MS),
        Row::ended(bot, 1, "succeeded", DAY_START - 13 * DAY_MS - 1),
        // Not finished: never counted.
        Row {
            started: Some(NOW - 1000),
            ..Row::new(bot, 2, "running")
        },
    ];
    rows.push(Row::ended(bot, 3, "succeeded", DAY_START + DAY_MS));
    insert(&store, rows).await;
    let d = dash(&store, NOW, None).await;
    let t = &d.throughput;

    let hours: Vec<_> = t
        .hourly
        .iter()
        .map(|b| (b.start, b.finished, b.succeeded))
        .collect();
    assert_eq!(hours.len(), 24);
    assert_eq!(
        hours[23],
        (DAY_START, 2, 1),
        "this hour: the 00:00:00.000 and 00:00:00.001 runs"
    );
    assert_eq!(
        hours[22],
        (DAY_START - HOUR_MS, 1, 1),
        "23:59:59.999 is the hour before"
    );
    assert_eq!(hours[0].0, DAY_START - 23 * HOUR_MS);
    assert_eq!(hours[0].1, 1, "the run in the oldest hour of the window");
    let in_hours: i64 = hours.iter().map(|h| h.1).sum();
    assert_eq!(in_hours, 4, "the older runs are outside the 24 hours");

    let days: Vec<_> = t
        .daily
        .iter()
        .map(|b| (b.start, b.finished, b.succeeded))
        .collect();
    assert_eq!(days.len(), 14);
    assert_eq!(
        days[13],
        (DAY_START, 2, 1),
        "today; tomorrow's run is not in the window"
    );
    assert_eq!(days[12].0, DAY_START - DAY_MS);
    assert_eq!(
        days[12].1, 3,
        "yesterday: 23:59:59.999, 24 hours before midnight, and 23:30 yesterday"
    );
    assert_eq!(
        days[0],
        (DAY_START - 13 * DAY_MS, 1, 1),
        "first ms of the oldest day counts"
    );
    store.close().await;
}

#[tokio::test]
async fn a_restricted_key_sees_only_its_projects() {
    let (_dir, store, bot, _) = world().await;
    insert(
        &store,
        vec![
            Row {
                started: Some(NOW - 5000),
                ..Row::new(bot, 1, "running")
            },
            Row {
                started: Some(NOW - 5000),
                ..Row::new(bot, 4, "running")
            },
            Row::ended(bot, 2, "succeeded", NOW - 1000).cost(10),
            Row::ended(bot, 4, "succeeded", NOW - 2000).cost(20),
        ],
    )
    .await;
    let only = dash(&store, NOW, Some(vec!["OTH".into()])).await;
    assert_eq!(only.active.len(), 1);
    assert_eq!(only.active[0].issue, "OTH-1");
    assert_eq!(only.recent.len(), 1);
    assert_eq!(only.cost_today.total.cost_micros, 20);
    assert_eq!(only.throughput.hourly[23].finished, 1);

    let nothing = dash(&store, NOW, Some(Vec::new())).await;
    assert!(nothing.active.is_empty() && nothing.recent.is_empty());
    assert_eq!(nothing.cost_today.total.runs, 0);
    store.close().await;
}
