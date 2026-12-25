//! The upgrade which makes rules workflows: what waited is handled exactly
//! once, as the rules would have handled it, and nothing else starts.

use serde_json::json;

use super::*;
use crate::automations::{self, Limits};
use crate::events::{self, Start};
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

fn rule_cursor(tx: &Transaction<'_>) -> Result<(), StoreError> {
    events::register_consumer(tx, 21, automations::CONSUMER, Start::Latest)?;
    Ok(())
}

/// Writes what the rules left once they had taken the event `taken`: what
/// rules 1 and 2 did for it, as the automation user, the loop records and the
/// log, and their cursor on it.
fn took(tx: &Transaction<'_>, taken: i64) -> Result<(), StoreError> {
    let actor = automations::actor_principal(tx, 100)?;
    let card: i64 = tx.query_row("SELECT id FROM issue WHERE number = 1", [], |r| r.get(0))?;
    let comment = json!({"kind": "comment", "text": "now {title}"});
    let label = json!({"kind": "add_label", "label_id": 1});
    for (rule_id, action) in [(1, comment), (2, label)] {
        let before = events::latest_event_id(tx)?;
        if rule_id == 1 {
            let new = crate::comments::NewComment {
                body: "now two".into(),
                parent: None,
            };
            crate::comments::add_comment(tx, 100, &actor, "TRK", 1, new)?;
        } else {
            automations::set_label(tx, 100, &actor, "TRK", (card, 1), 1, true)?;
        }
        tx.execute(
            "INSERT INTO automation_origin (event_id, source_event_id, depth, chain)
             SELECT id, ?1, 1, ?2 FROM event WHERE id > ?3",
            rusqlite::params![taken, format!("[{rule_id}]"), before],
        )?;
        let rule = automations::get_rule(tx, "TRK", rule_id)?;
        let project: i64 = tx.query_row("SELECT id FROM project", [], |r| r.get(0))?;
        let done = [serde_json::from_value(action)?];
        automations::write_firing(tx, 100, project, &rule, taken, 1, "fired", "", &done)?;
    }
    events::ack_background(tx, 100, automations::CONSUMER, taken)?;
    Ok(())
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
            rule_cursor(tx)?;
            let person = json!({"field": "actor_id", "op": "eq", "value": 1});
            old_rule(
                tx,
                json!({"name": "note", "trigger": "issue.updated", "condition": person,
                       "actions": [{"kind": "comment", "text": "now {title}"}]}),
            )?;
            old_rule(
                tx,
                json!({"name": "tag", "trigger": "issue.updated",
                       "condition": {"field": "title", "op": "contains", "value": "t"},
                       "actions": [{"kind": "add_label", "label_id": 1}]}),
            )?;
            old_rule(
                tx,
                json!({"name": "off", "trigger": "issue.updated", "condition": person,
                       "enabled": false,
                       "actions": [{"kind": "comment", "text": "never"}]}),
            )?;
            old_rule(
                tx,
                json!({"name": "gone", "trigger": "issue.moved",
                       "actions": [{"kind": "move", "column_id": 999}]}),
            )?;
            rename(tx, "two")?;
            let renamed = events::latest_event_id(tx)?;
            took(tx, renamed)
        })
        .await
        .unwrap();
    store.write(|tx| rename(tx, "three")).await.unwrap();
    run_engine(&store, 100).await;
    (dir, store)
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

/// The database of [`waiting`], switched over and finished by the engine.
/// The folder comes before the store: bound by name, the last is dropped
/// first, and the database must be closed before its folder can go.
async fn switched_over(limits: Limits) -> (Vec<Vec<String>>, tempfile::TempDir, Store) {
    let (dir, store) = waiting().await;
    store.write(crate::workflows::switch::run).await.unwrap();
    run_switched(&store, limits).await;
    (seen(&store).await, dir, store)
}

/// The firing log's rows of [`SEEN`].
const NOTED: &str = r#"1|issue.updated|1|fired||[{"kind":"comment","text":"now {title}"}]"#;
const TAGGED: &str = r#"2|issue.updated|1|fired||[{"kind":"add_label","label_id":1}]"#;
const LOOPED: &str = "2|issue.updated|2|refused|loop: this event was caused by this rule|[]";

#[tokio::test]
async fn what_waited_is_handled_once_as_the_rules_would_have() {
    let (switched, _dir, store) = switched_over(Limits::default()).await;
    let want: [&[&str]; 4] = [
        &["1|three|1"],
        &["label 1"],
        &["now two", "now three"],
        // The label rule wrote an event which waited: it does not answer itself.
        &[NOTED, TAGGED, LOOPED, NOTED, TAGGED],
    ];
    assert_eq!(switched, want);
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
        events::register_consumer(tx, 2, automations::CONSUMER, Start::Latest)?;
        old_rule(
            tx,
            json!({"name": "note", "trigger": "issue.created",
                   "actions": [{"kind": "comment", "text": "seen"}]}),
        )?;
        old_rule(
            tx,
            json!({"name": "gone", "trigger": "issue.created",
                   "actions": [{"kind": "move", "column_id": 999}]}),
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
    let (switched, _dir, _store) = switched_over(limits).await;
    let refused = |rule: i64| {
        format!("{rule}|issue.updated|1|refused|rate limit: 1 firings in the last minute|[]")
    };
    let (note, tag) = (refused(1), refused(2));
    let want: [&[&str]; 4] = [
        &["1|three|1"],
        &["label 1"],
        &["now two"],
        &[NOTED, TAGGED, LOOPED, &note, &tag],
    ];
    assert_eq!(switched, want);
}
