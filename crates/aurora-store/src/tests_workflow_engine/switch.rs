//! The upgrade which makes rules workflows: what waited is handled exactly
//! once, as the rules would have handled it, and nothing else starts.

use serde_json::{Value, json};

use super::*;
use crate::automations::{self, Limits, NewRule};
use crate::issues::IssuePatch;
use crate::workflows::rule_view;

/// The board and the rules' firing log.
const SEEN: &[&str] = &[
    "SELECT number || '|' || title || '|' || column_id FROM issue ORDER BY number",
    "SELECT 'label ' || label_id FROM issue_label ORDER BY 1",
    "SELECT body FROM comment ORDER BY id",
    "SELECT f.rule_id || '|' || e.kind || '|' || f.depth || '|' || f.outcome || '|' || f.reason
         || '|' || f.actions_json
     FROM automation_firing f JOIN event e ON e.id = f.event_id ORDER BY f.id",
];

async fn seen(store: &Store) -> Vec<Vec<String>> {
    store
        .read(|c| {
            SEEN.iter()
                .map(|sql| {
                    let mut stmt = c.prepare(sql)?;
                    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
                    Ok(rows.collect::<Result<Vec<_>, _>>()?)
                })
                .collect::<Result<Vec<_>, StoreError>>()
        })
        .await
        .unwrap()
}

fn rename(tx: &Transaction<'_>, title: &str) -> Result<(), StoreError> {
    let patch = IssuePatch {
        title: Some(title.into()),
        ..Default::default()
    };
    crate::issues::update_issue(tx, 50, &owner(), "TRK", 1, patch)?;
    Ok(())
}

fn rule(tx: &Transaction<'_>, value: Value) -> Result<i64, StoreError> {
    let new: NewRule = serde_json::from_value(value)?;
    Ok(automations::create_rule(tx, 22, &owner(), "TRK", new)?.id)
}

/// Rules 1 (comments), 2 (labels, and so triggers itself), 3 (off) and 4
/// (whose column is gone). The rules took one event: what they wrote for it and
/// a second change still wait, and the engine has read past all of it.
async fn waiting() -> (tempfile::TempDir, Store) {
    let (dir, store) = world(0).await;
    run_engine(&store, 10).await;
    store
        .write(|tx| {
            workflows::set_enabled(tx, 20, &owner(), "TRK", "build", false)?;
            tx.execute(
                "INSERT INTO label (project_id, name, color)
                 SELECT id, 'seen', '#000000' FROM project",
                [],
            )?;
            automations::register_consumer(tx, 21)?;
            let person = json!({"field": "actor_id", "op": "eq", "value": 1});
            rule(
                tx,
                json!({"name": "note", "trigger": "issue.updated", "condition": person,
                       "actions": [{"kind": "comment", "text": "now {title}"}]}),
            )?;
            rule(
                tx,
                json!({"name": "tag", "trigger": "issue.updated",
                       "condition": {"field": "title", "op": "contains", "value": "t"},
                       "actions": [{"kind": "add_label", "label_id": 1}]}),
            )?;
            rule(
                tx,
                json!({"name": "off", "trigger": "issue.updated", "condition": person,
                       "enabled": false,
                       "actions": [{"kind": "comment", "text": "never"}]}),
            )?;
            let broken = rule(
                tx,
                json!({"name": "gone", "trigger": "issue.moved",
                       "actions": [{"kind": "add_label", "label_id": 1}]}),
            )?;
            tx.execute(
                "UPDATE automation SET actions_json = ?1 WHERE id = ?2",
                rusqlite::params![r#"[{"kind":"move","column_id":999}]"#, broken],
            )?;
            rename(tx, "two")
        })
        .await
        .unwrap();
    while number(&store, "SELECT COUNT(*) FROM comment").await == 0 {
        store
            .write(|tx| automations::step_with(tx, 100, Limits::default(), &NoRuns))
            .await
            .unwrap();
    }
    store.write(|tx| rename(tx, "three")).await.unwrap();
    run_engine(&store, 100).await;
    (dir, store)
}

struct NoRuns;

impl automations::RunStarter for NoRuns {
    fn start(
        &self,
        _tx: &Transaction<'_>,
        _now: i64,
        _request: &automations::StartAgent<'_>,
    ) -> Result<runs::Created, StoreError> {
        Err(crate::projects::conflict("no runs here"))
    }
}

async fn run_switched(store: &Store, limits: Limits) {
    let settings = engine::Settings {
        agent_steps: false,
        rule_limits: limits,
    };
    while store
        .write(move |tx| engine::step_with(tx, 100, settings, &Starter))
        .await
        .unwrap()
        .more
    {}
}

/// The same database finished by the rules, and switched over and finished by
/// the engine.
async fn both(limits: Limits) -> (Vec<Vec<String>>, Vec<Vec<String>>, Store, tempfile::TempDir) {
    let (_dir, rules) = waiting().await;
    while rules
        .write(move |tx| automations::step_with(tx, 100, limits, &NoRuns))
        .await
        .unwrap()
        .0
    {}
    let (dir, store) = waiting().await;
    store.write(crate::workflows::switch::run).await.unwrap();
    run_switched(&store, limits).await;
    (seen(&rules).await, seen(&store).await, store, dir)
}

#[tokio::test]
async fn what_waited_is_handled_once_as_the_rules_would_have() {
    let (as_rules, switched, store, _dir) = both(Limits::default()).await;
    assert_eq!(as_rules, switched);
    assert_eq!(switched[2], ["now two", "now three"]);
    // The label rule wrote an event which waited: it does not answer itself.
    assert!(
        switched[3].iter().any(|row| row.contains("loop:")),
        "{switched:?}"
    );
    assert_eq!(number(&store, RUNS).await, 0);
    assert_eq!(
        number(&store, "SELECT COUNT(*) FROM rule_handover").await,
        0
    );
    let left = "SELECT COUNT(*) FROM consumer_cursor WHERE name = 'automations'";
    assert_eq!(number(&store, left).await, 0);
    let on = "SELECT COUNT(*) FROM automation WHERE enabled = 1";
    assert_eq!(number(&store, on).await, 0);
    run_switched(&store, Limits::default()).await;
    assert_eq!(seen(&store).await, switched);

    let rules = store
        .read(|c| rule_view::list_rules(c, "TRK"))
        .await
        .unwrap();
    let states: Vec<(&str, bool)> = rules.iter().map(|r| (r.name.as_str(), r.enabled)).collect();
    assert_eq!(
        states,
        [
            ("note", true),
            ("tag", true),
            ("off", false),
            ("gone", false)
        ]
    );
    let workflow = store
        .read(|c| workflows::get_workflow(c, &owner(), "TRK", "gone"))
        .await
        .unwrap();
    assert!(
        workflow.off_reason.contains("could not act"),
        "{}",
        workflow.off_reason
    );
    // The log and the tables agree about every rule and workflow. (The setup
    // writes a label and a type without events.)
    let report = store
        .read(|c| Ok(crate::invariants::check(c)))
        .await
        .unwrap();
    let state = report.get("events.state_agreement").unwrap();
    assert!(
        !state.details.contains("automation") && !state.details.contains("workflow"),
        "{}",
        state.details
    );
}

/// The upgrade runs today's code on the schema of its own time, so it must
/// keep working however later migrations change the tables.
#[tokio::test]
async fn an_old_database_with_rules_upgrades_to_the_latest_schema() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old = Store::open_at_version(&path, 104).unwrap();
    old.write(|tx| {
        tx.execute_batch(
            "INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner')",
        )?;
        projects::create_project(tx, 1, "TRK", "Tracker", None)?;
        projects::create_issue_type(tx, 1, "TRK", "Task")?;
        automations::register_consumer(tx, 2)?;
        let say = json!([{"kind": "comment", "text": "seen"}]);
        rule(
            tx,
            json!({"name": "note", "trigger": "issue.created", "actions": say}),
        )?;
        let broken = rule(
            tx,
            json!({"name": "gone", "trigger": "issue.created", "actions": say}),
        )?;
        tx.execute(
            "UPDATE automation SET actions_json = ?1 WHERE id = ?2",
            rusqlite::params![r#"[{"kind":"move","column_id":999}]"#, broken],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    old.close().await;

    let store = Store::open(&path).unwrap();
    let rules = store
        .read(|c| rule_view::list_rules(c, "TRK"))
        .await
        .unwrap();
    let states: Vec<(&str, bool)> = rules.iter().map(|r| (r.name.as_str(), r.enabled)).collect();
    assert_eq!(states, [("note", true), ("gone", false)]);
    let workflow = store
        .read(|c| workflows::get_workflow(c, &owner(), "TRK", "gone"))
        .await
        .unwrap();
    assert!(
        workflow.off_reason.contains("could not act"),
        "{}",
        workflow.off_reason
    );
}

#[tokio::test]
async fn the_rate_count_carries_over() {
    let limits = Limits {
        per_minute: 1,
        ..Limits::default()
    };
    let (as_rules, switched, ..) = both(limits).await;
    assert_eq!(as_rules, switched);
    assert!(
        switched[3].iter().any(|row| row.contains("rate limit")),
        "{switched:?}"
    );
}
