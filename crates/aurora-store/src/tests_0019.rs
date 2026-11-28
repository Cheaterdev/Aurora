//! Migration 0019 and the usage of runs: what an agent reported and how long
//! the run took, written with the end of the run, summed per project, agent
//! and day, and the agent's budget settings.

use rusqlite::Connection;

use crate::agents::{self, AgentPatch, NewAgent};
use crate::migrations::MIGRATIONS;
use crate::runs::{
    self, BudgetLimit, BudgetStop, Limits, NewRun, Outcome, RunReason, RunStatus, Usage,
    create_run, finish_run, get_run, mark_running_process,
};
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::{projects, test_actor};
use crate::{OpenOptions, Store};

const DAY: i64 = 86_400_000;

#[tokio::test]
async fn populated_version_eighteen_database_gets_the_usage_columns_as_not_reported() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let v18 =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..18]).unwrap();
    assert_eq!(v18.schema_version(), 18);
    v18.close().await;
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO user (id, name, kind, role) VALUES
             (1, 'Owner', 'human', 'owner'), (2, 'bot', 'agent', 'agent');
         INSERT INTO project (id, key, name, created, next_issue_number) VALUES (1, 'AA', 'First', 10, 2);
         INSERT INTO \"column\" (id, project_id, name, state_type, position)
             VALUES (1, 1, 'Todo', 'unstarted', 0);
         INSERT INTO issue_type (id, project_id, name) VALUES (1, 1, 'Task');
         INSERT INTO issue (id, project_id, number, type_id, column_id, title, position, created, updated)
             VALUES (1, 1, 1, 1, 1, 'one', 1.0, 1, 1);
         INSERT INTO agent (id, user_id, command, created, updated) VALUES (1, 2, 'x', 1, 1);
         INSERT INTO run (id, agent_id, issue_id, project_id, reason, status, boot_id, message,
                          created, started, finished)
             VALUES (8, 1, 1, 1, 'manual', 'succeeded', 'old', 'again', 13, 14, 20);",
    )
    .unwrap();
    drop(raw);

    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    let run = store.read(|c| get_run(c, 8)).await.unwrap().run;
    assert_eq!(
        (
            run.input_tokens,
            run.output_tokens,
            run.cost_micros,
            run.duration_ms,
            run.budget_stop
        ),
        (None, None, None, None, None),
        "old runs have no usage, which is not zero"
    );
    let agent = store.read(|c| agents::agent_config(c, 1)).await.unwrap();
    assert_eq!((agent.max_cost_micros, agent.max_run_seconds), (None, None));
    store.close().await;
}

pub(crate) async fn world() -> (tempfile::TempDir, Store, i64, i64) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (a, b) = store
        .write(|tx| {
            let actor = test_actor(tx);
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_project(tx, 1, "OTH", "Other", None)?;
            projects::create_issue_type(tx, 1, "TRK", "Task")?;
            projects::create_issue_type(tx, 1, "OTH", "Task")?;
            for key in ["TRK", "TRK", "TRK", "OTH"] {
                issues::create_issue(
                    tx,
                    2,
                    key,
                    NewIssue {
                        title: "an issue".into(),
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
                            max_concurrent: Some(4),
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

/// A run on `project`'s issue `number` that started at 11 ms.
pub(crate) async fn started(store: &Store, agent: i64, project: &str, number: i64) -> i64 {
    let project = project.to_string();
    store
        .write(move |tx| {
            let created = create_run(
                tx,
                10,
                None,
                NewRun {
                    agent_id: agent,
                    project,
                    number,
                    reason: RunReason::Manual,
                    trigger_event_id: None,
                    message: Some("hello".into()),
                    template_source: Some("inline".into()),
                    template_id: None,
                    edited: true,
                    boot_id: "boot-1".into(),
                    failed: None,
                    worktree_root: None,
                    base_branch: None,
                    comment_id: None,
                    limits: Some(Limits::default()),
                },
            )?;
            mark_running_process(tx, 11, created.run.id, 4242, None)?;
            Ok(created.run.id)
        })
        .await
        .unwrap()
}

pub(crate) async fn finish(store: &Store, run: i64, at: i64, outcome: Outcome) -> bool {
    store
        .write(move |tx| finish_run(tx, at, None, run, outcome))
        .await
        .unwrap()
}

fn usage(input: i64, output: i64, cost: i64) -> Usage {
    Usage {
        input_tokens: Some(input),
        output_tokens: Some(output),
        cost_micros: Some(cost),
        duration_ms: Some(900),
    }
}

#[tokio::test]
async fn the_end_of_a_run_records_usage_and_the_measured_duration_with_its_event() {
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    let mut outcome = Outcome::new(RunStatus::Succeeded);
    outcome.usage = Some(usage(100, 40, 25_000));
    assert!(finish(&store, run, 5_011, outcome).await);

    let got = store.read(move |c| get_run(c, run)).await.unwrap().run;
    assert_eq!(got.input_tokens, Some(100));
    assert_eq!(got.output_tokens, Some(40));
    assert_eq!(got.cost_micros, Some(25_000));
    assert_eq!(got.reported_duration_ms, Some(900));
    assert_eq!(got.duration_ms, Some(5_000), "measured: 5011 - 11");

    let payload: String = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT payload_json FROM event WHERE kind = 'run.finished'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["usage"]["cost_micros"], 25_000);
    assert_eq!(payload["duration_ms"], 5_000);
    assert!(payload.get("budget_stop").is_none());
}

#[tokio::test]
async fn a_run_that_reports_nothing_has_no_usage_but_still_a_duration() {
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    assert!(finish(&store, run, 2_011, Outcome::new(RunStatus::Succeeded)).await);
    let got = store.read(move |c| get_run(c, run)).await.unwrap().run;
    assert_eq!(
        (got.input_tokens, got.output_tokens, got.cost_micros),
        (None, None, None)
    );
    assert_eq!(got.duration_ms, Some(2_000));
    let payload: String = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT payload_json FROM event WHERE kind = 'run.finished'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert!(!payload.contains("usage"), "{payload}");
}

#[tokio::test]
async fn a_repeated_final_report_changes_nothing_and_counts_once() {
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    let make = || {
        let mut outcome = Outcome::new(RunStatus::Succeeded);
        outcome.usage = Some(usage(100, 40, 25_000));
        outcome
    };
    assert!(finish(&store, run, 3_011, make()).await);
    assert!(
        !finish(&store, run, 4_011, make()).await,
        "the second finish is refused"
    );
    let again = store
        .write(move |tx| runs::record_usage(tx, run, usage(999, 999, 999_999)))
        .await
        .unwrap();
    assert!(
        !again,
        "usage that is recorded is never overwritten or added to"
    );
    let totals = store
        .read(|c| runs::issue_usage(c, "TRK", 1))
        .await
        .unwrap();
    assert_eq!(
        (
            totals.runs,
            totals.input_tokens,
            totals.cost_micros,
            totals.duration_ms
        ),
        (1, 100, 25_000, 3_000)
    );
}

#[tokio::test]
async fn usage_arriving_after_a_persons_cancel_is_recorded_once() {
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    assert!(finish(&store, run, 1_011, Outcome::new(RunStatus::Canceled)).await);
    let first = store
        .write(move |tx| runs::record_usage(tx, run, usage(7, 8, 9)))
        .await
        .unwrap();
    let second = store
        .write(move |tx| runs::record_usage(tx, run, usage(7, 8, 9)))
        .await
        .unwrap();
    assert!((first, second) == (true, false));
    let got = store.read(move |c| get_run(c, run)).await.unwrap().run;
    assert_eq!(got.cost_micros, Some(9));
    // An active run takes no usage this way.
    let active = started(&store, agent, "TRK", 2).await;
    let recorded = store
        .write(move |tx| runs::record_usage(tx, active, usage(1, 1, 1)))
        .await
        .unwrap();
    assert!(!recorded);
}

#[tokio::test]
async fn negative_numbers_are_not_usage() {
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    let mut outcome = Outcome::new(RunStatus::Succeeded);
    outcome.usage = Some(usage(-1, 5, -3));
    finish(&store, run, 1_011, outcome).await;
    let got = store.read(move |c| get_run(c, run)).await.unwrap().run;
    assert_eq!(
        (got.input_tokens, got.output_tokens, got.cost_micros),
        (None, Some(5), None)
    );
}

#[tokio::test]
async fn a_budget_stop_is_recorded_as_canceled_with_the_limit_in_the_event() {
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    let mut outcome = Outcome::new(RunStatus::Canceled).error("stopped by budget limit");
    outcome.budget_stop = Some(BudgetStop {
        limit: BudgetLimit::Duration,
        max: 1_000,
        observed: 1_020,
    });
    assert!(finish(&store, run, 1_031, outcome).await);
    let got = store.read(move |c| get_run(c, run)).await.unwrap().run;
    assert_eq!(got.status, RunStatus::Canceled);
    assert_eq!(got.budget_stop, Some(BudgetLimit::Duration));
    let payload: String = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT payload_json FROM event WHERE kind = 'run.finished'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(payload["status"], "canceled");
    assert_eq!(payload["budget_stop"]["limit"], "duration");
    assert_eq!(payload["budget_stop"]["max"], 1_000);
}

#[tokio::test]
async fn sums_per_project_agent_and_day_ignore_missing_cost_but_count_the_run() {
    let (_dir, store, bot, helper) = world().await;
    // Day 2 (1970-01-02): bot on TRK-1 with cost, bot on TRK-2 without usage,
    // helper on OTH-1 with cost. Day 3: bot on TRK-1 again.
    let r1 = started(&store, bot, "TRK", 1).await;
    let mut o = Outcome::new(RunStatus::Succeeded);
    o.usage = Some(usage(100, 10, 1_000_000));
    finish(&store, r1, DAY + 1_011, o).await;
    let r2 = started(&store, bot, "TRK", 2).await;
    finish(&store, r2, DAY + 2_011, Outcome::new(RunStatus::Failed)).await;
    let r3 = started(&store, helper, "OTH", 1).await;
    let mut o = Outcome::new(RunStatus::Succeeded);
    o.usage = Some(usage(5, 6, 250_000));
    finish(&store, r3, DAY + 3_011, o).await;
    let r4 = started(&store, bot, "TRK", 1).await;
    let mut o = Outcome::new(RunStatus::Succeeded);
    o.usage = Some(usage(1, 2, 500_000));
    finish(&store, r4, 2 * DAY + 4_011, o).await;

    let all = store
        .read(|c| runs::usage_report(c, Some("1970-01-02"), Some("1970-01-03"), None))
        .await
        .unwrap();
    assert_eq!(all.total.runs, 4);
    assert_eq!(all.total.runs_with_cost, 3);
    assert_eq!(all.total.cost_micros, 1_750_000);
    assert_eq!(all.total.input_tokens, 106);
    assert_eq!(
        all.total.duration_ms,
        (DAY + 1_000) + (DAY + 2_000) + (DAY + 3_000) + (2 * DAY + 4_000)
    );

    let by = |groups: &[runs::UsageGroup]| -> Vec<(String, i64, i64, i64)> {
        groups
            .iter()
            .map(|g| {
                (
                    g.name.clone(),
                    g.totals.runs,
                    g.totals.runs_with_cost,
                    g.totals.cost_micros,
                )
            })
            .collect()
    };
    assert_eq!(
        by(&all.by_project),
        vec![
            ("OTH".to_string(), 1, 1, 250_000),
            ("TRK".to_string(), 3, 2, 1_500_000)
        ]
    );
    assert_eq!(
        by(&all.by_agent),
        vec![
            ("bot".to_string(), 3, 2, 1_500_000),
            ("helper".to_string(), 1, 1, 250_000)
        ]
    );
    assert_eq!(
        by(&all.by_day),
        vec![
            ("1970-01-02".to_string(), 3, 2, 1_250_000),
            ("1970-01-03".to_string(), 1, 1, 500_000)
        ]
    );

    let narrow = store
        .read(|c| runs::usage_report(c, Some("1970-01-03"), Some("1970-01-03"), None))
        .await
        .unwrap();
    assert_eq!((narrow.total.runs, narrow.total.cost_micros), (1, 500_000));

    let restricted = store
        .read(|c| {
            runs::usage_report(
                c,
                Some("1970-01-02"),
                Some("1970-01-03"),
                Some(&["OTH".to_string()]),
            )
        })
        .await
        .unwrap();
    assert_eq!(restricted.total.runs, 1);
    let none = store
        .read(|c| runs::usage_report(c, Some("1970-01-02"), Some("1970-01-03"), Some(&[])))
        .await
        .unwrap();
    assert_eq!(none.total.runs, 0);

    let issue = store
        .read(|c| runs::issue_usage(c, "TRK", 1))
        .await
        .unwrap();
    assert_eq!((issue.runs, issue.cost_micros), (2, 1_500_000));
}

#[tokio::test]
async fn the_range_is_checked() {
    let (_dir, store, ..) = world().await;
    for (from, to) in [
        (Some("yesterday"), None),
        (Some("2026-13-01"), None),
        (Some("2026-02-30"), None),
        (None, Some("2026-1-1")),
        (Some("2026-02-02"), Some("2026-02-01")),
    ] {
        let result = store
            .read(move |c| runs::usage_report(c, from, to, None))
            .await;
        assert!(result.is_err(), "{from:?} {to:?}");
    }
    let default = store
        .read(|c| runs::usage_report(c, None, None, None))
        .await
        .unwrap();
    assert!(default.from < default.to);
}

#[tokio::test]
async fn an_agents_budget_is_set_changed_cleared_and_checked() {
    let (_dir, store, bot, _) = world().await;
    let actor_patch = |patch: AgentPatch| {
        store.write(move |tx| {
            let actor = test_actor(tx);
            agents::update_agent(tx, 50, &actor, bot, patch)
        })
    };
    let set = actor_patch(AgentPatch {
        max_cost_micros: Some(Some(2_000_000)),
        max_run_seconds: Some(Some(90)),
        ..AgentPatch::default()
    })
    .await
    .unwrap();
    assert_eq!(
        (set.max_cost_micros, set.max_run_seconds),
        (Some(2_000_000), Some(90))
    );
    let untouched = actor_patch(AgentPatch {
        description: Some("hello".into()),
        ..AgentPatch::default()
    })
    .await
    .unwrap();
    assert_eq!(
        untouched.max_run_seconds,
        Some(90),
        "absent means unchanged"
    );
    let cleared = actor_patch(AgentPatch {
        max_cost_micros: Some(None),
        ..AgentPatch::default()
    })
    .await
    .unwrap();
    assert_eq!(
        (cleared.max_cost_micros, cleared.max_run_seconds),
        (None, Some(90))
    );
    for bad in [
        AgentPatch {
            max_run_seconds: Some(Some(0)),
            ..AgentPatch::default()
        },
        AgentPatch {
            max_cost_micros: Some(Some(0)),
            ..AgentPatch::default()
        },
        AgentPatch {
            max_run_seconds: Some(Some(86_401)),
            ..AgentPatch::default()
        },
    ] {
        assert!(actor_patch(bad).await.is_err());
    }
    let changes: String = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT payload_json FROM event WHERE kind = 'agent.updated' ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert!(changes.contains("max_cost_micros"), "{changes}");
}
