//! Declarative dashboards: what a definition may say, evaluating each kind of
//! widget over issues and runs, who may save and delete dashboards, extensions
//! shipping their own, and a definition that cannot be read showing an error.

use serde_json::{Value, json};

use crate::agents::{self, NewAgent};
use crate::auth::{Principal, Role, Scope};
use crate::dashboards::eval::{Data, WidgetResult};
use crate::dashboards::{self, definition};
use crate::events::{self, Event, EventFilter, Start};
use crate::extensions::{self, Manifest};
use crate::projects::Rejection;
use crate::replay;
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::{projects, test_actor};
use crate::{Store, StoreError};

const DAY: i64 = 86_400_000;
const HOUR: i64 = 3_600_000;
const MINUTE: i64 = 60_000;
/// 2024-10-04 12:00 UTC.
const NOW: i64 = 20_000 * DAY + 12 * HOUR;

fn owner() -> Principal {
    Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

fn member() -> Principal {
    Principal {
        user_id: 2,
        role: Role::Member,
        scope: Scope::Write,
    }
}

fn bot() -> Principal {
    Principal {
        user_id: 3,
        role: Role::Agent,
        scope: Scope::Write,
    }
}

fn rejection(err: StoreError) -> Rejection {
    match err {
        StoreError::Rejected(r) => r,
        other => panic!("expected a rejection, got {other}"),
    }
}

struct World {
    store: Store,
    _dir: tempfile::TempDir,
}

/// Projects TRK (issues 1 to 3) and OTH (issue 4); agents `robot` and `helper`.
///
/// | issue | state | other |
/// |-------|-------|-------|
/// | TRK-1 | Backlog | priority high, assigned to the member, label `urgent` |
/// | TRK-2 | Done | label `urgent` |
/// | TRK-3 | Backlog | archived |
/// | OTH-1 | Backlog | |
///
/// Runs (NOW is 12:00 UTC on 2024-10-04):
///
/// | run | agent | issue | ended | outcome | cost |
/// |-----|-------|-------|-------|---------|------|
/// | 1 | robot | TRK-1 | 60 min ago | succeeded | 1 000 000 |
/// | 2 | robot | TRK-2 | 125 min ago | failed | not reported |
/// | 3 | helper | TRK-1 | 3 h ago | canceled by a budget | 500 000 |
/// | 4 | helper | OTH-1 | 30 h ago | succeeded | 250 000 |
/// | 5 | helper | TRK-2 | still running | | |
/// | 6 | robot | OTH-1 | 10 days ago | succeeded | 9 |
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                     (1, 'owner', 'human', 'owner'),
                     (2, 'Member', 'human', 'member'),
                     (3, 'bot', 'agent', 'agent');",
            )?;
            let actor = test_actor(tx);
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_project(tx, 1, "OTH", "Other", None)?;
            projects::create_issue_type(tx, 1, "TRK", "Task")?;
            projects::create_issue_type(tx, 1, "OTH", "Task")?;
            let urgent = crate::projects::create_label(tx, 1, &owner(), "TRK", "urgent", "#ff0000")?;
            for (key, title, priority, assignee, labels) in [
                (
                    "TRK",
                    "Fix login",
                    Some(issues::Priority::High),
                    Some(2),
                    vec![urgent.id],
                ),
                ("TRK", "Add search", None, None, vec![urgent.id]),
                ("TRK", "Old idea 100%", None, None, vec![]),
                ("OTH", "Other work", None, None, vec![]),
            ] {
                issues::create_issue(
                    tx,
                    2,
                    key,
                    NewIssue {
                        title: title.into(),
                        priority,
                        assignee_id: assignee,
                        labels,
                        ..NewIssue::default()
                    },
                )?;
            }
            tx.execute_batch(
                "UPDATE issue SET column_id = (SELECT id FROM \"column\" WHERE project_id = 1 AND name = 'Done')
                 WHERE id = 2;
                 UPDATE issue SET archived = 1 WHERE id = 3;",
            )?;
            let mut ids = Vec::new();
            for name in ["robot", "helper"] {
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
            let (robot, helper) = (ids[0], ids[1]);
            // (agent, issue, project, status, finished, duration, cost, budget_stop)
            type Run = (
                i64,
                i64,
                i64,
                &'static str,
                Option<i64>,
                Option<i64>,
                Option<i64>,
                Option<&'static str>,
            );
            let runs: [Run; 6] = [
                (robot, 1, 1, "succeeded", Some(NOW - 60 * MINUTE), Some(2000), Some(1_000_000), None),
                (robot, 2, 1, "failed", Some(NOW - 125 * MINUTE), Some(1000), None, None),
                (helper, 1, 1, "canceled", Some(NOW - 3 * HOUR), Some(3000), Some(500_000), Some("cost")),
                (helper, 4, 2, "succeeded", Some(NOW - 30 * HOUR), Some(4000), Some(250_000), None),
                (helper, 2, 1, "running", None, None, None, None),
                (robot, 4, 2, "succeeded", Some(NOW - 10 * DAY), Some(5000), Some(9), None),
            ];
            for (agent, issue, project, status, finished, duration, cost, budget) in runs {
                tx.execute(
                    "INSERT INTO run (agent_id, issue_id, project_id, reason, status, boot_id,
                                      message, created, started, finished, duration_ms,
                                      cost_micros, budget_stop)
                     VALUES (?1, ?2, ?3, 'manual', ?4, 'boot', 'hi', ?5, ?5, ?6, ?7, ?8, ?9)",
                    rusqlite::params![
                        agent,
                        issue,
                        project,
                        status,
                        finished.unwrap_or(NOW - 5 * MINUTE) - 1000,
                        finished,
                        duration,
                        cost,
                        budget
                    ],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
    World { _dir: dir, store }
}

/// One widget over the shared fixtures, with `extra` keys merged in.
fn widget(kind: &str, source: &str, extra: Value) -> Value {
    let mut base = json!({ "title": "A widget", "type": kind, "source": source });
    if let (Some(base), Some(extra)) = (base.as_object_mut(), extra.as_object()) {
        for (key, value) in extra {
            base.insert(key.clone(), value.clone());
        }
    }
    base
}

fn definition_of(widgets: Vec<Value>) -> Value {
    json!({ "name": "test", "title": "Test", "widgets": widgets })
}

async fn eval(w: &World, widgets: Vec<Value>) -> Vec<WidgetResult> {
    eval_for(w, widgets, None).await
}

async fn eval_for(
    w: &World,
    widgets: Vec<Value>,
    allowed: Option<Vec<String>>,
) -> Vec<WidgetResult> {
    let parsed = dashboards::check(&definition_of(widgets)).unwrap();
    w.store
        .read(move |c| dashboards::eval::evaluate(c, &parsed, NOW, allowed.as_deref()))
        .await
        .unwrap()
}

fn count(result: &WidgetResult) -> (Option<i64>, i64, i64) {
    match &result.data {
        Some(Data::Count(c)) => (c.value, c.rows, c.reported),
        other => panic!("expected a count, got {other:?} / {:?}", result.error),
    }
}

fn chart(result: &WidgetResult) -> Vec<(String, Option<i64>)> {
    match &result.data {
        Some(Data::Chart(c)) => c
            .points
            .iter()
            .map(|p| (p.label.clone(), p.value))
            .collect(),
        other => panic!("expected a chart, got {other:?} / {:?}", result.error),
    }
}

async fn one_count(w: &World, source: &str, extra: Value) -> (Option<i64>, i64, i64) {
    let results = eval(w, vec![widget("count", source, extra)]).await;
    count(&results[0])
}

fn problems(definition: &Value) -> Vec<String> {
    let found = dashboards::validate(definition);
    assert!(!found.valid, "expected a refusal of {definition}");
    found.errors
}

fn refused_with(widget: Value, expected: &str) {
    let all = problems(&definition_of(vec![widget]));
    assert!(
        all.iter().any(|line| line.contains(expected)),
        "no problem mentions {expected:?}: {all:#?}"
    );
}

// ---- the definition ----

#[test]
fn a_full_definition_is_accepted_and_defaults_are_applied() {
    let value = definition_of(vec![
        widget(
            "count",
            "issues",
            json!({ "where": [{ "field": "state_type", "op": "in", "value": ["started", "unstarted"] }] }),
        ),
        widget(
            "chart",
            "runs",
            json!({
                "group_by": "day", "metric": "cost",
                "window": { "field": "finished", "last": "14d" },
                "where": [{ "field": "agent", "op": "ne", "value": "x" }, { "field": "cost", "op": "gt", "value": 5 }]
            }),
        ),
        widget("table", "issues", json!({ "columns": ["issue", "title"] })),
    ]);
    let parsed = dashboards::check(&value).unwrap();
    assert_eq!(parsed.widgets.len(), 3);
    let widths: Vec<_> = parsed.widgets.iter().map(|w| w.width.as_str()).collect();
    assert_eq!(widths, ["third", "half", "full"]);
    assert!(dashboards::validate(&value).valid);
}

#[test]
fn every_refusal_says_where_the_problem_is() {
    refused_with(
        widget("count", "issues", json!({ "colour": "red" })),
        "widgets[0].colour: unknown key",
    );
    refused_with(
        widget(
            "count",
            "issues",
            json!({ "where": [{ "field": "nope", "op": "eq", "value": 1 }] }),
        ),
        "widgets[0].where[0].field: unknown field `nope` for issues",
    );
    refused_with(
        widget(
            "count",
            "issues",
            json!({ "where": [{ "field": "archived", "op": "contains", "value": true }] }),
        ),
        "widgets[0].where[0].op: `contains` does not apply to `archived`",
    );
    refused_with(
        widget(
            "count",
            "issues",
            json!({ "where": [{ "field": "state_type", "op": "eq", "value": "doen" }] }),
        ),
        "`state_type` takes one of: idea, proposal, backlog",
    );
    refused_with(
        widget(
            "count",
            "issues",
            json!({ "where": [{ "field": "title", "op": "in", "value": "x" }] }),
        ),
        "must be a list for `in`",
    );
    refused_with(
        widget("count", "runs", json!({})),
        "widgets[0].window: is required for runs",
    );
    refused_with(
        widget(
            "count",
            "runs",
            json!({ "window": { "field": "status", "last": "1d" } }),
        ),
        "`status` is not a time field of runs",
    );
    refused_with(
        widget(
            "count",
            "runs",
            json!({ "window": { "field": "finished", "last": "401d" } }),
        ),
        "widgets[0].window.last: must be \"today\"",
    );
    refused_with(
        widget(
            "count",
            "runs",
            json!({ "window": { "field": "finished", "last": "0h" } }),
        ),
        "widgets[0].window.last",
    );
    refused_with(
        widget("count", "issues", json!({ "metric": "cost" })),
        "unknown metric `cost` for issues (known: count)",
    );
    refused_with(
        widget(
            "chart",
            "runs",
            json!({ "group_by": "hour", "window": { "field": "finished", "last": "30d" } }),
        ),
        "at most 168 hours",
    );
    refused_with(
        widget("chart", "issues", json!({ "group_by": "day" })),
        "grouping by time needs a `window`",
    );
    refused_with(
        widget("chart", "issues", json!({ "group_by": "title" })),
        "cannot group issues by `title`",
    );
    refused_with(
        widget(
            "chart",
            "issues",
            json!({ "group_by": "type", "limit": 26 }),
        ),
        "widgets[0].limit: must be 1 to 25",
    );
    refused_with(
        widget("table", "issues", json!({ "columns": ["issue", "bogus"] })),
        "widgets[0].columns[1]: unknown column \"bogus\" for issues",
    );
    refused_with(
        widget(
            "table",
            "issues",
            json!({ "columns": ["issue"], "limit": 51 }),
        ),
        "widgets[0].limit: must be 1 to 50",
    );
    refused_with(
        widget(
            "table",
            "issues",
            json!({ "columns": ["issue"], "sort": { "by": "priority" } }),
        ),
        "cannot sort by `priority`",
    );
    refused_with(widget("pie", "issues", json!({})), "unknown type `pie`");
    refused_with(
        widget("count", "events", json!({})),
        "unknown source `events`",
    );
    refused_with(
        widget("count", "issues", json!({ "width": "huge" })),
        "widgets[0].width",
    );
}

#[test]
fn the_top_level_is_checked_and_problems_are_collected() {
    assert!(
        problems(&json!([1]))
            .iter()
            .any(|p| p.contains("must be an object"))
    );
    let all = problems(&json!({ "name": "Not A Slug", "widgets": [] }));
    assert!(all.iter().any(|p| p.contains("definition.name")), "{all:?}");
    assert!(
        all.iter()
            .any(|p| p.contains("definition.title: is required")),
        "{all:?}"
    );
    assert!(
        all.iter().any(|p| p.contains("must list 1 to 24 widgets")),
        "{all:?}"
    );
    // Every widget's problems come back at once, not only the first.
    let many = problems(&definition_of(vec![
        widget("count", "runs", json!({})),
        widget("chart", "issues", json!({ "group_by": "nope" })),
    ]));
    assert!(many.iter().any(|p| p.contains("widgets[0]")));
    assert!(many.iter().any(|p| p.contains("widgets[1]")));
    let too_many = definition_of(
        (0..25)
            .map(|_| widget("count", "issues", json!({})))
            .collect(),
    );
    assert!(
        problems(&too_many)
            .iter()
            .any(|p| p.contains("1 to 24 widgets"))
    );
    let huge =
        json!({ "name": "big", "title": "Big", "description": "x".repeat(70_000), "widgets": [] });
    assert!(problems(&huge)[0].contains("larger than 64 KiB"));
    assert!(definition::valid_name("agent-load-2"));
    assert!(!definition::valid_name("-a"));
    assert!(!definition::valid_name("a--b"));
    assert!(!definition::valid_name(""));
}

// ---- evaluating ----

#[tokio::test]
async fn counting_issues_skips_archived_ones_unless_asked() {
    let w = world().await;
    assert_eq!(one_count(&w, "issues", json!({})).await.0, Some(3));
    assert_eq!(
        one_count(
            &w,
            "issues",
            json!({ "where": [{ "field": "archived", "op": "eq", "value": true }] })
        )
        .await
        .0,
        Some(1)
    );
    assert_eq!(
        one_count(
            &w,
            "issues",
            json!({ "where": [{ "field": "state_type", "op": "eq", "value": "backlog" }] })
        )
        .await
        .0,
        Some(2)
    );
    assert_eq!(
        one_count(
            &w,
            "issues",
            json!({ "where": [
            { "field": "project", "op": "eq", "value": "trk" },
            { "field": "state_type", "op": "ne", "value": "completed" }
        ] })
        )
        .await
        .0,
        Some(1)
    );
}

#[tokio::test]
async fn issue_filters_on_labels_assignees_priority_and_text() {
    let w = world().await;
    let labelled = json!({ "where": [{ "field": "label", "op": "eq", "value": "URGENT" }] });
    assert_eq!(one_count(&w, "issues", labelled).await.0, Some(2));
    let unlabelled = json!({ "where": [{ "field": "label", "op": "eq", "value": null }] });
    assert_eq!(one_count(&w, "issues", unlabelled).await.0, Some(1));
    let not_urgent = json!({ "where": [{ "field": "label", "op": "ne", "value": "urgent" }] });
    assert_eq!(one_count(&w, "issues", not_urgent).await.0, Some(1));
    let unassigned = json!({ "where": [{ "field": "assignee", "op": "eq", "value": null }] });
    assert_eq!(one_count(&w, "issues", unassigned).await.0, Some(2));
    let by_name = json!({ "where": [{ "field": "assignee", "op": "eq", "value": "member" }] });
    assert_eq!(one_count(&w, "issues", by_name).await.0, Some(1));
    // `ne` includes the issues with nobody assigned.
    let not_member = json!({ "where": [{ "field": "assignee", "op": "ne", "value": "member" }] });
    assert_eq!(one_count(&w, "issues", not_member).await.0, Some(2));
    let high =
        json!({ "where": [{ "field": "priority", "op": "in", "value": ["high", "urgent"] }] });
    assert_eq!(one_count(&w, "issues", high).await.0, Some(1));
    // `%` in a search is a character, not a wildcard.
    let percent = json!({ "where": [{ "field": "title", "op": "contains", "value": "%" }],
                          "window": null });
    let mut percent = percent;
    percent.as_object_mut().unwrap().remove("window");
    assert_eq!(one_count(&w, "issues", percent).await.0, Some(0));
    let archived_percent = json!({ "where": [
        { "field": "title", "op": "contains", "value": "100%" },
        { "field": "archived", "op": "eq", "value": true }
    ] });
    assert_eq!(one_count(&w, "issues", archived_percent).await.0, Some(1));
    let quote = json!({ "where": [{ "field": "title", "op": "contains", "value": "'; DROP TABLE issue; --" }] });
    assert_eq!(one_count(&w, "issues", quote).await.0, Some(0));
    assert_eq!(
        one_count(&w, "issues", json!({})).await.0,
        Some(3),
        "the table is still there"
    );
}

#[tokio::test]
async fn counting_runs_in_a_window_and_cost_that_was_not_reported() {
    let w = world().await;
    let week = json!({ "window": { "field": "finished", "last": "7d" } });
    // Runs 1 to 4 ended in the last 7 days; 5 has not ended; 6 is 10 days old.
    assert_eq!(one_count(&w, "runs", week).await, (Some(4), 4, 4));
    let cost = json!({ "metric": "cost", "window": { "field": "finished", "last": "7d" } });
    assert_eq!(
        one_count(&w, "runs", cost).await,
        (Some(1_750_000), 4, 3),
        "three of the four runs reported a cost"
    );
    let failed_cost = json!({ "metric": "cost", "window": { "field": "finished", "last": "7d" },
        "where": [{ "field": "outcome", "op": "eq", "value": "failed" }] });
    assert_eq!(
        one_count(&w, "runs", failed_cost).await,
        (None, 1, 0),
        "no run reported: not reported, never 0"
    );
    let recent = json!({ "metric": "cost", "window": { "field": "finished", "last": "2h" } });
    assert_eq!(one_count(&w, "runs", recent).await.0, Some(1_000_000));
    let unreported = json!({ "window": { "field": "finished", "last": "7d" },
        "where": [{ "field": "cost", "op": "eq", "value": null }] });
    assert_eq!(one_count(&w, "runs", unreported).await.0, Some(1));
    let pricey = json!({ "window": { "field": "finished", "last": "7d" },
        "where": [{ "field": "cost", "op": "ge", "value": 500_000 }] });
    assert_eq!(one_count(&w, "runs", pricey).await.0, Some(2));
    let duration =
        json!({ "metric": "avg_duration", "window": { "field": "finished", "last": "7d" } });
    assert_eq!(one_count(&w, "runs", duration).await.0, Some(2500));
    let today = json!({ "window": { "field": "finished", "last": "today" } });
    assert_eq!(
        one_count(&w, "runs", today).await.0,
        Some(3),
        "runs 1 to 3 ended since midnight"
    );
    let running = json!({ "window": { "field": "created", "last": "1d" },
        "where": [{ "field": "status", "op": "eq", "value": "running" }] });
    assert_eq!(one_count(&w, "runs", running).await.0, Some(1));
}

#[tokio::test]
async fn charts_group_by_a_field_or_by_time() {
    let w = world().await;
    let week = json!({ "field": "finished", "last": "7d" });
    let results = eval(
        &w,
        vec![
            widget(
                "chart",
                "runs",
                json!({ "group_by": "agent", "metric": "cost", "window": week }),
            ),
            widget(
                "chart",
                "runs",
                json!({ "group_by": "outcome", "window": week }),
            ),
            widget(
                "chart",
                "runs",
                json!({ "group_by": "day", "window": { "field": "finished", "last": "3d" } }),
            ),
            widget("chart", "issues", json!({ "group_by": "assignee" })),
            widget(
                "chart",
                "issues",
                json!({ "group_by": "state_type", "limit": 1 }),
            ),
        ],
    )
    .await;
    assert_eq!(
        chart(&results[0]),
        [
            ("robot".to_string(), Some(1_000_000)),
            ("helper".to_string(), Some(750_000))
        ]
    );
    assert_eq!(
        chart(&results[1]),
        [
            ("finished".to_string(), Some(2)),
            ("failed".to_string(), Some(1)),
            ("stopped_by_budget".to_string(), Some(1)),
        ]
    );
    // Run 4 ended 30 hours before noon on 2024-10-04, that is 06:00 on the 3rd;
    // a day with nothing is a zero bar, not a missing one.
    assert_eq!(
        chart(&results[2]),
        [
            ("2024-10-02".to_string(), Some(0)),
            ("2024-10-03".to_string(), Some(1)),
            ("2024-10-04".to_string(), Some(3)),
        ]
    );
    assert_eq!(
        chart(&results[3]),
        [
            ("(none)".to_string(), Some(2)),
            ("Member".to_string(), Some(1))
        ]
    );
    let Some(Data::Chart(limited)) = &results[4].data else {
        panic!("a chart")
    };
    assert_eq!(limited.points.len(), 1);
    assert!(limited.truncated);
}

#[tokio::test]
async fn an_hourly_chart_covers_every_hour_of_the_window_and_marks_empty_ones() {
    let w = world().await;
    let results = eval(&w, vec![
        widget("chart", "runs", json!({ "group_by": "hour", "window": { "field": "finished", "last": "today" } })),
        widget("chart", "runs", json!({ "group_by": "hour", "metric": "cost", "window": { "field": "finished", "last": "4h" } })),
    ])
    .await;
    let today = chart(&results[0]);
    assert_eq!(today.len(), 13, "00:00 to 12:00");
    assert_eq!(today[0].0, "2024-10-04T00:00:00Z");
    // Run 1 ended at 11:00, run 2 at 09:55 and run 3 at 09:00.
    let by_hour: Vec<_> = today.iter().map(|(_, v)| v.unwrap_or(-1)).collect();
    assert_eq!(by_hour, [0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0, 1, 0]);
    let cost = chart(&results[1]);
    assert_eq!(cost.len(), 4);
    let values: Vec<_> = cost.iter().map(|(_, v)| *v).collect();
    assert_eq!(
        values,
        [Some(500_000), None, Some(1_000_000), None],
        "an hour that reported no cost has no value"
    );
}

#[tokio::test]
async fn tables_list_rows_in_the_order_asked_with_links_for_runs() {
    let w = world().await;
    let results = eval(
        &w,
        vec![
            widget(
                "table",
                "runs",
                json!({
                    "columns": ["run", "issue", "agent", "outcome", "cost", "duration"],
                    "window": { "field": "finished", "last": "7d" },
                    "sort": { "by": "finished" }, "limit": 2
                }),
            ),
            widget(
                "table",
                "issues",
                json!({
                    "columns": ["issue", "title", "state", "priority", "assignee"],
                    "sort": { "by": "title", "order": "asc" }
                }),
            ),
        ],
    )
    .await;
    let Some(Data::Table(runs)) = &results[0].data else {
        panic!("{:?}", results[0].error)
    };
    assert_eq!(runs.rows.len(), 2);
    let first = &runs.rows[0];
    assert_eq!(first[0]["project"], "TRK");
    assert!(first[0]["id"].is_i64());
    assert_eq!(
        first[1..],
        [
            json!("TRK-1"),
            json!("robot"),
            json!("finished"),
            json!(1_000_000),
            json!(2000)
        ]
    );
    assert_eq!(runs.rows[1][3], "failed");
    assert_eq!(
        runs.rows[1][4],
        Value::Null,
        "a cost that was not reported is null"
    );
    assert_eq!(runs.columns[0].kind, "run");
    let Some(Data::Table(table)) = &results[1].data else {
        panic!("a table")
    };
    let titles: Vec<_> = table
        .rows
        .iter()
        .map(|r| r[1].as_str().unwrap().to_string())
        .collect();
    assert_eq!(titles, ["Add search", "Fix login", "Other work"]);
    assert_eq!(table.rows[1][3], "high");
    assert_eq!(table.rows[1][4], "Member");
    assert_eq!(table.rows[0][3], Value::Null);
}

#[tokio::test]
async fn a_restricted_reader_sees_only_its_projects() {
    let w = world().await;
    let widgets = || {
        vec![
            widget("count", "issues", json!({})),
            widget(
                "count",
                "runs",
                json!({ "window": { "field": "finished", "last": "30d" } }),
            ),
            widget("table", "issues", json!({ "columns": ["issue"] })),
        ]
    };
    let only_other = eval_for(&w, widgets(), Some(vec!["OTH".into()])).await;
    assert_eq!(count(&only_other[0]).0, Some(1));
    assert_eq!(count(&only_other[1]).0, Some(2));
    let Some(Data::Table(table)) = &only_other[2].data else {
        panic!("a table")
    };
    assert_eq!(table.rows, [[json!("OTH-1")]]);
    let none = eval_for(&w, widgets(), Some(Vec::new())).await;
    assert_eq!(count(&none[0]).0, Some(0));
    assert_eq!(count(&none[1]).0, Some(0));
    // A project the reader may not see cannot be reached by naming it.
    let named = eval_for(
        &w,
        vec![widget(
            "count",
            "issues",
            json!({ "where": [{ "field": "project", "op": "eq", "value": "TRK" }] }),
        )],
        Some(vec!["OTH".into()]),
    )
    .await;
    assert_eq!(count(&named[0]).0, Some(0));
}

#[tokio::test]
async fn a_widget_that_cannot_be_evaluated_shows_its_error_and_the_others_still_show() {
    let w = world().await;
    let results = eval(&w, vec![
        widget("count", "issues", json!({ "title": "Fine" })),
        widget("count", "issues", json!({ "where": [{ "field": "project", "op": "eq", "value": "GONE" }] })),
        widget("chart", "issues", json!({ "group_by": "type", "where": [{ "field": "project", "op": "in", "value": ["TRK", "NOPE"] }] })),
    ])
    .await;
    assert_eq!(count(&results[0]).0, Some(3));
    assert!(results[0].error.is_none());
    assert_eq!(
        results[1].error.as_deref(),
        Some("there is no project `GONE`")
    );
    assert!(results[1].data.is_none());
    assert_eq!(
        results[2].error.as_deref(),
        Some("there is no project `NOPE`")
    );
}

// ---- saving, who may, and events ----

async fn create(
    w: &World,
    who: Principal,
    value: Value,
) -> Result<dashboards::Dashboard, StoreError> {
    w.store
        .write(move |tx| dashboards::create(tx, 100, &who, &value))
        .await
}

fn simple(name: &str) -> Value {
    json!({
        "name": name, "title": format!("Dashboard {name}"),
        "widgets": [widget("count", "issues", json!({}))]
    })
}

async fn all_events(store: &Store) -> Vec<Event> {
    store
        .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
}

async fn agree(store: &Store) {
    // The fixtures write issues and runs as rows without their events, so only
    // what dashboards own is compared: the log and the tables must agree on it.
    let log = all_events(store).await;
    let from_log = replay::replay(&log).unwrap();
    let from_tables = store.read(replay::table_snapshot).await.unwrap();
    let differences: Vec<String> = replay::diff(&from_log, &from_tables)
        .into_iter()
        .filter(|line| line.contains("dashboard") || line.contains("extension"))
        .collect();
    assert_eq!(differences, Vec::<String>::new());
    assert_eq!(from_log.dashboards, from_tables.dashboards);
}

async fn kinds(store: &Store) -> Vec<String> {
    all_events(store)
        .await
        .into_iter()
        .filter(|e| e.kind.starts_with("dashboard."))
        .map(|e| e.kind)
        .collect()
}

#[tokio::test]
async fn people_save_replace_and_delete_dashboards_and_each_change_is_an_event() {
    let w = world().await;
    let made = create(&w, member(), simple("ops")).await.unwrap();
    assert_eq!(
        (made.name.as_str(), made.title.as_str(), made.widgets),
        ("ops", "Dashboard ops", 1)
    );
    assert_eq!(made.extension, None);
    let listed = w.store.read(dashboards::list).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name, "ops");

    // A second one with the same name is a conflict; a bad one is refused whole.
    assert!(matches!(
        rejection(create(&w, owner(), simple("ops")).await.unwrap_err()),
        Rejection::Conflict(_)
    ));
    let bad =
        json!({ "name": "bad", "title": "Bad", "widgets": [widget("pie", "issues", json!({}))] });
    let refusal = rejection(create(&w, owner(), bad).await.unwrap_err());
    assert!(
        matches!(&refusal, Rejection::Invalid(text) if text.contains("widgets[0].type")),
        "{refusal:?}"
    );
    assert_eq!(w.store.read(dashboards::list).await.unwrap().len(), 1);

    // Replacing changes the title and the widgets, and writes one event.
    let mut next = simple("ops");
    next["title"] = json!("Operations");
    next["widgets"] = json!([
        widget("count", "issues", json!({})),
        widget("count", "issues", json!({}))
    ]);
    let value = next.clone();
    let replaced = w
        .store
        .write(move |tx| dashboards::replace(tx, 200, &owner(), "ops", &value))
        .await
        .unwrap();
    assert_eq!(
        (replaced.title.as_str(), replaced.widgets, replaced.updated),
        ("Operations", 2, 200)
    );
    // Saving the same thing again changes nothing and writes no event.
    let value = next.clone();
    w.store
        .write(move |tx| dashboards::replace(tx, 300, &owner(), "ops", &value))
        .await
        .unwrap();
    assert_eq!(
        kinds(&w.store).await,
        ["dashboard.created", "dashboard.updated"]
    );
    // The name cannot change by replacing.
    let mut renamed = next.clone();
    renamed["name"] = json!("other");
    let refusal = rejection(
        w.store
            .write(move |tx| dashboards::replace(tx, 400, &owner(), "ops", &renamed))
            .await
            .unwrap_err(),
    );
    assert!(matches!(refusal, Rejection::Invalid(text) if text.contains("rename")));

    w.store
        .write(|tx| dashboards::delete(tx, 500, &member(), "ops"))
        .await
        .unwrap();
    assert_eq!(
        kinds(&w.store).await,
        [
            "dashboard.created",
            "dashboard.updated",
            "dashboard.deleted"
        ]
    );
    assert!(matches!(
        rejection(
            w.store
                .read(|c| dashboards::get(c, "ops"))
                .await
                .unwrap_err()
        ),
        Rejection::NotFound(_)
    ));
    assert!(matches!(
        rejection(
            w.store
                .write(|tx| dashboards::delete(tx, 600, &owner(), "ops"))
                .await
                .unwrap_err()
        ),
        Rejection::NotFound(_)
    ));
    agree(&w.store).await;
}

#[tokio::test]
async fn an_agent_that_is_not_an_extension_cannot_change_dashboards() {
    let w = world().await;
    create(&w, owner(), simple("ops")).await.unwrap();
    assert!(matches!(
        rejection(create(&w, bot(), simple("mine")).await.unwrap_err()),
        Rejection::Forbidden(_)
    ));
    let value = simple("ops");
    assert!(matches!(
        rejection(
            w.store
                .write(move |tx| dashboards::replace(tx, 3, &bot(), "ops", &value))
                .await
                .unwrap_err()
        ),
        Rejection::Forbidden(_)
    ));
    assert!(matches!(
        rejection(
            w.store
                .write(|tx| dashboards::delete(tx, 3, &bot(), "ops"))
                .await
                .unwrap_err()
        ),
        Rejection::Forbidden(_)
    ));
    // Reading is open: the data of the dashboard.
    let data = w
        .store
        .read(|c| dashboards::data(c, "ops", NOW, Some(&["TRK".to_string()])))
        .await
        .unwrap();
    assert_eq!(data.widgets.len(), 1);
    assert_eq!(count(&data.widgets[0]).0, Some(2));
}

async fn extension(w: &World, name: &str) -> Principal {
    let manifest = Manifest {
        name: name.into(),
        version: "1.0.0".into(),
        api_version: 1,
        description: String::new(),
        permissions: vec!["dashboards.manage".into()],
        subscribes: None,
    };
    let made = w
        .store
        .write(move |tx| extensions::register(tx, 10, &owner(), &manifest, Start::Latest))
        .await
        .unwrap();
    Principal {
        user_id: made.extension.user_id,
        role: Role::Agent,
        scope: Scope::Write,
    }
}

#[tokio::test]
async fn an_extension_ships_its_own_dashboards_and_cannot_touch_anyone_elses() {
    let w = world().await;
    assert!(extensions::is_permission("dashboards.manage"));
    let ext = extension(&w, "reports").await;
    let other = extension(&w, "other").await;
    create(&w, owner(), simple("people-made")).await.unwrap();
    let shipped = create(&w, ext, simple("shipped")).await.unwrap();
    assert_eq!(shipped.extension.as_deref(), Some("reports"));

    // Another extension, and the same one on a person's dashboard, are refused.
    for (who, name) in [(other, "shipped"), (ext, "people-made")] {
        let value = simple(name);
        assert!(matches!(
            rejection(
                w.store
                    .write(move |tx| dashboards::replace(tx, 20, &who, name, &value))
                    .await
                    .unwrap_err()
            ),
            Rejection::Forbidden(text) if text.contains("not shipped by this extension")
        ));
        assert!(matches!(
            rejection(
                w.store
                    .write(move |tx| dashboards::delete(tx, 20, &who, name))
                    .await
                    .unwrap_err()
            ),
            Rejection::Forbidden(_)
        ));
    }
    // It may replace its own, and an owner may replace any.
    let mut next = simple("shipped");
    next["title"] = json!("New title");
    let value = next.clone();
    w.store
        .write(move |tx| dashboards::replace(tx, 30, &ext, "shipped", &value))
        .await
        .unwrap();
    next["title"] = json!("Owner's title");
    w.store
        .write(move |tx| dashboards::replace(tx, 31, &owner(), "shipped", &next))
        .await
        .unwrap();
    let names: Vec<_> = w
        .store
        .read(dashboards::list)
        .await
        .unwrap()
        .into_iter()
        .map(|d| (d.name, d.extension))
        .collect();
    // Listed by title.
    assert_eq!(
        names,
        [
            ("people-made".to_string(), None),
            ("shipped".to_string(), Some("reports".to_string())),
        ]
    );
    agree(&w.store).await;
}

#[tokio::test]
async fn deleting_an_extension_deletes_what_it_shipped_in_the_same_step() {
    let w = world().await;
    let ext = extension(&w, "reports").await;
    let id: i64 = w
        .store
        .read(|c| Ok(c.query_row("SELECT id FROM extension", [], |r| r.get(0))?))
        .await
        .unwrap();
    create(&w, ext, simple("one")).await.unwrap();
    create(&w, ext, simple("two")).await.unwrap();
    create(&w, owner(), simple("mine")).await.unwrap();
    w.store
        .write(move |tx| extensions::delete(tx, 50, &owner(), id))
        .await
        .unwrap();
    let left: Vec<_> = w
        .store
        .read(dashboards::list)
        .await
        .unwrap()
        .into_iter()
        .map(|d| d.name)
        .collect();
    assert_eq!(left, ["mine"]);
    let kinds = kinds(&w.store).await;
    assert_eq!(
        kinds.iter().filter(|k| *k == "dashboard.deleted").count(),
        2
    );
    agree(&w.store).await;
}

#[tokio::test]
async fn a_stored_definition_that_cannot_be_read_shows_an_error_not_a_blank_page() {
    let w = world().await;
    w.store
        .write(|tx| {
            tx.execute(
                "INSERT INTO dashboard (name, title, definition_json, created_by, created, updated)
                 VALUES ('broken', 'Broken', ?1, 1, 1, 1), ('list', 'A list', '[1, 2]', 1, 1, 1)",
                [
                    json!({ "name": "broken", "title": "Broken", "widgets": [{ "type": "pie" }] })
                        .to_string(),
                ],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    for name in ["broken", "list"] {
        let data = w
            .store
            .read(move |c| dashboards::data(c, name, NOW, None))
            .await
            .unwrap();
        assert!(data.widgets.is_empty());
        let error = data.error.unwrap();
        assert!(
            error.starts_with("this dashboard's definition is not valid:"),
            "{error}"
        );
        assert!(!data.title.is_empty());
    }
    let broken = w
        .store
        .read(|c| dashboards::data(c, "broken", NOW, None))
        .await
        .unwrap();
    assert!(broken.error.unwrap().contains("widgets[0]"));
    // A dashboard that does not exist is a plain not-found.
    assert!(matches!(
        rejection(
            w.store
                .read(|c| dashboards::data(c, "nope", NOW, None))
                .await
                .unwrap_err()
        ),
        Rejection::NotFound(_)
    ));
}

#[tokio::test]
async fn the_limit_on_how_many_dashboards_there_are_holds() {
    let w = world().await;
    w.store
        .write(|tx| {
            for n in 0..dashboards::MAX_DASHBOARDS {
                tx.execute(
                    "INSERT INTO dashboard (name, title, definition_json, created_by, created, updated)
                     VALUES (?1, 't', '{}', 1, 1, 1)",
                    [format!("d{n}")],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
    assert!(matches!(
        rejection(create(&w, owner(), simple("one-more")).await.unwrap_err()),
        Rejection::Conflict(_)
    ));
}

#[tokio::test]
async fn a_fresh_database_has_the_table_and_the_latest_schema() {
    let w = world().await;
    assert_eq!(w.store.schema_version(), crate::latest_version());
}
