//! Upgrading a database with validation rules: the workflows made of them queue
//! the same runs and take the same gate decisions, and the upgrade starts
//! nothing. The expected values were recorded from the rules themselves.

use std::path::Path;

use rusqlite::{Connection, Transaction, params};
use serde_json::{Value, json};

use crate::auth::{Principal, Role, Scope};
use crate::migrations::MIGRATIONS;
use crate::projects::emit_as;
use crate::test_definitions::{self, NewTestDefinition};
use crate::tests_support::projects::create_project;
use crate::validation_gate;
use crate::validation_policy::task_policy;
use crate::validation_runs;
use crate::validation_triggers::{register_consumer, run_manual, step};
use crate::workflows::{self, Draft};
use crate::{OpenOptions, Store, StoreError};

/// The last schema with validation rules.
const BEFORE: usize = 109;

fn owner() -> Principal {
    Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

/// Definitions 1 to 8, in this order.
const NAMES: [&str; 8] = ["compile", "a", "b", "slow", "all", "hand", "extra", "mine"];

fn write<T>(conn: &mut Connection, f: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>) -> T {
    let tx = conn.transaction().unwrap();
    let out = f(&tx).unwrap();
    tx.commit().unwrap();
    out
}

fn event(tx: &Transaction<'_>, kind: &str, entity: &str, id: i64, payload: Value) {
    emit_as(tx, 5, None, Some(1), entity, id, kind, &payload).unwrap();
}

fn revision_added(tx: &Transaction<'_>, id: i64) {
    let payload = json!({ "revision_id": id });
    event(tx, "change.revision_added", "change", id, payload);
}

fn rules(conn: &Connection, project: i64, issue: Option<i64>, area: &str, rules: Value) {
    conn.execute(
        "INSERT INTO validation_policy (project_id, issue_id, area, rules, updated)
         VALUES (?1, ?2, ?3, ?4, 1)",
        params![project, issue, area, rules.to_string()],
    )
    .unwrap();
}

/// A database at [`BEFORE`]: project TRK with a repository, three tasks with one
/// revision each, rules of every scope and a workflow of its own which requires
/// tests; project TWO without rules. One event was handled before the upgrade is
/// due and one still waits.
async fn old_database(path: &Path) {
    let store = Store::open_at_version(path, BEFORE).unwrap();
    store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role, disabled) VALUES
                    (1, 'Owner', 'human', 'owner', 0);",
            )?;
            create_project(tx, 1, "TRK", "TRK", None)?;
            for name in NAMES {
                let new = NewTestDefinition {
                    name: name.into(),
                    command: vec!["cargo".into()],
                    ..Default::default()
                };
                test_definitions::create(tx, 1, &owner(), "TRK", new)?;
            }
            create_project(tx, 1, "TWO", "TWO", None)?;
            Ok(())
        })
        .await
        .unwrap();
    store.close().await;

    let mut conn = Connection::open(path).unwrap();
    conn.execute_batch(
        r#"PRAGMA foreign_keys = OFF;
         UPDATE project SET repo_path = '/repo';
         INSERT INTO "column" (id, project_id, name, state_type, position)
             VALUES (90, 1, 'Doing', 'started', 90), (91, 1, 'Over', 'completed', 91);
         INSERT INTO issue (id, project_id, number, type_id, column_id, title, description,
             position, created, updated)
             VALUES (1, 1, 1, 0, 91, 'One', '', 0, 1, 1), (2, 1, 2, 0, 91, 'Two', '', 1, 1, 1),
                    (3, 1, 3, 0, 91, 'Three', '', 2, 1, 1);
         INSERT INTO change VALUES (1, 1, 1, 'git', 'a', 'open', 1, 1),
             (2, 2, 1, 'git', 'b', 'open', 1, 1), (3, 3, 1, 'git', 'c', 'open', 1, 1);
         INSERT INTO change_revision (id, change_id, run_id, revision, created, files_changed, files)
             VALUES (1, 1, 1, 'abc1', 1, 2, '["crates/a/x.rs","crates/b/y.rs"]'),
                    (2, 2, 2, 'abc2', 1, 1, '["docs/z.md"]'),
                    (3, 3, 3, 'abc3', 1, 1, NULL);
         INSERT INTO change_integration (change_id, request_id, requested_by, target,
             revision, state, result, created, updated)
             VALUES (1, 'abc1', 1, 'main', 'abc1', 'integrated', 'main1', 1, 1),
                    (2, 'abc2', 1, 'main', 'abc2', 'integrated', 'main2', 2, 2);"#,
    )
    .unwrap();
    rules(
        &conn,
        1,
        None,
        "",
        json!([
            { "trigger": "revision", "definitions": [1] },
            { "trigger": "task_completion", "definitions": [5] },
            { "trigger": "initiative_completion", "definitions": [5] },
            { "trigger": "manual", "definitions": [6] },
        ]),
    );
    rules(
        &conn,
        1,
        None,
        "crates/a",
        json!([
            { "trigger": "revision", "definitions": [2] },
            { "trigger": "revision", "definitions": [4], "postpone_to": "task_completion" },
            { "trigger": "task_completion", "mode": "replace", "definitions": [2] },
        ]),
    );
    rules(
        &conn,
        1,
        None,
        "docs",
        json!([{ "trigger": "revision", "mode": "replace", "definitions": [] }]),
    );
    rules(
        &conn,
        1,
        Some(3),
        "",
        json!([
            { "trigger": "revision", "definitions": [7] },
            { "trigger": "manual", "mode": "replace", "definitions": [3] },
        ]),
    );
    write(&mut conn, |tx| {
        crate::areas::set_areas(tx, 1, &owner(), "TRK", 3, &["crates/a".into()])?;
        // Its replacement must not reach what the rules ask for.
        let draft = Draft {
            definition: json!({ "name": "Tests for the project", "links": [
                { "key": "r", "on": "change.revision_added",
                  "action": { "kind": "require_tests", "definitions": ["mine"],
                              "replace": true } },
            ] }),
        };
        workflows::create_workflow(tx, 2, &owner(), "TRK", draft)?;
        workflows::set_enabled(tx, 3, &owner(), "TRK", "Tests for the project", true)?;
        // Behind the cursor, so handled already and not to be handled again.
        revision_added(tx, 2);
        register_consumer(tx, 4)?;
        tx.execute(
            "UPDATE consumer_cursor SET last_event_id = (SELECT MAX(id) FROM event)
             WHERE name = 'validation'",
            [],
        )?;
        revision_added(tx, 1);
        Ok(())
    });
}

fn handle_all(conn: &mut Connection) {
    while write(conn, |tx| step(tx, 6)).more {}
}

/// Every run queued, one line each.
fn queued(conn: &Connection) -> Vec<String> {
    let mut lines: Vec<String> = validation_runs::list(conn, "TRK", None)
        .unwrap()
        .into_iter()
        .map(|r| {
            format!(
                "{} {} {} {:?}",
                r.trigger.map_or("", |t| t.as_str()),
                r.definition.name,
                r.revision,
                r.covered
            )
        })
        .collect();
    lines.sort();
    lines
}

/// For each task: its state, whether integration is blocked, and per trigger
/// what runs and, after `>`, what is postponed.
fn stands(conn: &mut Connection) -> Vec<String> {
    write(conn, |tx| {
        validation_gate::set_required(tx, 8, &owner(), "TRK", true).map(drop)
    });
    let sorted = |mut names: Vec<String>| {
        names.sort();
        names.join(",")
    };
    (1..=3)
        .map(|n| {
            let found = validation_gate::for_issue(conn, "TRK", n).unwrap();
            let blocked = validation_gate::blocks(conn, 1, n).unwrap();
            let checks = found.checks.into_iter().map(|c| c.definition).collect();
            let mut line = format!("{} {blocked} [{}]", found.state.as_str(), sorted(checks));
            for t in task_policy(conn, "TRK", n).unwrap().effective.triggers {
                let run = t.run.into_iter().map(|d| d.definition).collect();
                let later = t.postponed.into_iter().map(|p| p.definition).collect();
                line += &format!(" {}={}>{}", t.trigger.as_str(), sorted(run), sorted(later));
            }
            line
        })
        .collect()
}

/// Every trigger after the upgrade.
fn happen(conn: &mut Connection) {
    write(conn, |tx| {
        revision_added(tx, 3);
        for id in 1..=3 {
            let payload = json!({ "from": { "column_id": 90 }, "to": { "column_id": 91 } });
            event(tx, "issue.moved", "issue", id, payload);
        }
        let cards: Vec<Value> = (1..=3)
            .map(|n| json!({ "number": n, "state_type": "completed" }))
            .collect();
        let payload = json!({ "cards": cards });
        event(tx, "initiative.completed", "initiative", 1, payload);
        Ok(())
    });
    handle_all(conn);
    for number in 1..=3 {
        write(conn, |tx| run_manual(tx, 7, &owner(), "TRK", number));
    }
}

/// Stops before initiatives leave: that step switches off what waits for one.
async fn upgrade(path: &Path) {
    let before = MIGRATIONS.iter().position(|m| m.version == 139).unwrap();
    Store::open_with_migrations(path, &OpenOptions::default(), &MIGRATIONS[..before])
        .unwrap()
        .close()
        .await;
}

#[tokio::test]
async fn the_upgrade_starts_nothing_and_changes_no_decision() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    old_database(&path).await;
    let cursor = |conn: &Connection| -> i64 {
        conn.query_row(
            "SELECT last_event_id FROM consumer_cursor WHERE name = 'validation'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    let before = cursor(&Connection::open(&path).unwrap());

    upgrade(&path).await;
    let mut conn = Connection::open(&path).unwrap();
    assert_eq!(cursor(&conn), before);
    assert_eq!(queued(&conn), Vec::<String>::new());

    let workflows: Vec<(String, i64)> = conn
        .prepare("SELECT name, tests_apart FROM workflow WHERE enabled = 1 ORDER BY id")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let expected = [
        ("Tests for the project", 1),
        ("Tests for the project 2", 0),
        ("Tests for area crates-a", 0),
        ("Tests for area docs", 0),
        ("Tests for TRK-3", 0),
    ];
    assert_eq!(workflows, expected.map(|(n, apart)| (n.to_string(), apart)));
    for (name, _) in &workflows {
        let found = workflows::get_workflow(&conn, &owner(), "TRK", name).unwrap();
        assert_eq!(crate::workflows::problems_now(&conn, &found).unwrap(), []);
    }

    handle_all(&mut conn);
    happen(&mut conn);
    assert_eq!(
        queued(&conn),
        [
            "initiative_completion all abc3 [3]",
            "initiative_completion all main2 [1, 2]",
            "manual b abc3 []",
            "manual hand abc1 []",
            "manual hand abc2 []",
            "revision a abc1 []",
            "revision a abc3 []",
            "revision compile abc1 []",
            "revision compile abc3 []",
            "revision extra abc3 []",
            "revision mine abc1 []",
            "revision mine abc3 []",
            "task_completion a abc1 []",
            "task_completion a abc3 []",
            "task_completion all abc1 []",
            "task_completion all abc2 []",
            "task_completion all abc3 []",
            "task_completion slow abc1 []",
            "task_completion slow abc3 []",
        ]
    );
    assert_eq!(
        stands(&mut conn),
        [
            "pending true [a,all,compile,mine,slow] revision=compile,mine> task_completion=all> \
             initiative_completion=all> manual=hand>",
            "pending true [all,mine] revision=compile,mine> task_completion=all> \
             initiative_completion=all> manual=hand>",
            "pending true [a,all,compile,extra,mine,slow] revision=a,compile,extra,mine>slow \
             task_completion=a,slow> initiative_completion=all> manual=b>",
        ]
    );
}

#[tokio::test]
async fn a_long_rule_fits_and_a_failed_upgrade_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = Store::open_at_version(&path, BEFORE).unwrap();
    store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role, disabled) VALUES
                    (1, 'Owner', 'human', 'owner', 0);",
            )?;
            create_project(tx, 1, "TRK", "TRK", None)?;
            for n in 1..=130 {
                let new = NewTestDefinition {
                    name: format!("t{n}"),
                    command: vec!["cargo".into()],
                    ..Default::default()
                };
                test_definitions::create(tx, 1, &owner(), "TRK", new)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    store.close().await;
    let conn = Connection::open(&path).unwrap();
    let all: Vec<i64> = (1..=130).collect();
    rules(
        &conn,
        1,
        None,
        "",
        json!([{ "trigger": "revision", "definitions": all }]),
    );
    rules(&conn, 1, None, "docs", json!([{ "trigger": "never" }]));
    let count =
        |conn: &Connection, sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    const STATE: &str = "SELECT (SELECT COUNT(*) FROM workflow) + (SELECT COUNT(*) FROM event)
         + (SELECT COUNT(*) FROM consumer_cursor)
         + (SELECT COUNT(*) FROM pragma_table_info('workflow') WHERE name = 'tests_apart')";
    let before = count(&conn, STATE);

    assert!(Store::open(&path).is_err());
    assert_eq!(count(&conn, STATE), before);
    assert_eq!(
        count(&conn, "SELECT MAX(version) FROM schema_version"),
        BEFORE as i64
    );

    conn.execute("DELETE FROM validation_policy WHERE area = 'docs'", [])
        .unwrap();
    upgrade(&path).await;
    let project = crate::validation_policy::project_policy(&conn, "TRK").unwrap();
    assert_eq!(project.project[0].definitions.len(), 130);
    assert_eq!(count(&conn, "SELECT COUNT(*) FROM workflow_link"), 3);
}
