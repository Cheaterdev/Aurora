use rusqlite::{Connection, Transaction, params};

use crate::auth::{Principal, Role, Scope};
use crate::events::{self, Event, EventFilter};
use crate::inbox;
use crate::projects::emit_as;
use crate::test_definitions::{self, NewTestDefinition};
use crate::tests_rules::set_rules;
use crate::tests_support::projects::create_project;
use crate::validation_policy::{Mode, Rule, Trigger};
use crate::validation_runs::{self, Finish, MAX_QUEUED, State, ValidationRun};
use crate::validation_triggers::*;
use crate::{Store, StoreError};

fn owner() -> Principal {
    Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

fn rule(trigger: Trigger, definition: &str) -> Rule {
    Rule {
        trigger,
        mode: Mode::Add,
        definitions: vec![definition.into()],
        postpone_to: None,
    }
}

/// Project TRK with a repository, tasks 1 and 2, each with a change and one
/// revision (`abc1`, `abc2`), and one definition per trigger, named after it.
async fn world() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = Store::open(&path).unwrap();
    store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role, disabled) VALUES
                    (1, 'Owner', 'human', 'owner', 0);",
            )?;
            create_project(tx, 1, "TRK", "TRK", None)?;
            let mut rules = Vec::new();
            for trigger in crate::validation_policy::TRIGGERS {
                let new = NewTestDefinition {
                    name: trigger.as_str().into(),
                    command: vec!["cargo".into()],
                    ..Default::default()
                };
                test_definitions::create(tx, 1, &owner(), "TRK", new)?;
                rules.push(rule(trigger, trigger.as_str()));
            }
            set_rules(tx, 1, &owner(), "TRK", None, &rules)?;
            register_consumer(tx, 1)
        })
        .await
        .unwrap();
    store.close().await;
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF;
         UPDATE project SET repo_path = '/repo';
         INSERT INTO \"column\" (id, project_id, name, state_type, position)
             VALUES (90, 1, 'Doing', 'started', 90), (91, 1, 'Over', 'completed', 91);
         INSERT INTO issue (id, project_id, number, type_id, column_id, title, description,
             position, created, updated)
             VALUES (1, 1, 1, 0, 90, 'One', '', 0, 1, 1), (2, 1, 2, 0, 90, 'Two', '', 1, 1, 1);
         INSERT INTO change VALUES (1, 1, 1, 'git', 'a', 'open', 1, 1), (2, 2, 1, 'git', 'b', 'open', 1, 1);
         INSERT INTO change_revision (id, change_id, run_id, revision, created, files_changed)
             VALUES (1, 1, 1, 'abc1', 1, 1), (2, 2, 2, 'abc2', 1, 1);",
    )
    .unwrap();
    (dir, conn)
}

fn write<T>(conn: &mut Connection, f: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>) -> T {
    let tx = conn.transaction().unwrap();
    let out = f(&tx).unwrap();
    tx.commit().unwrap();
    out
}

/// Appends an event and handles it twice; answers the runs each pass queued.
fn deliver(
    conn: &mut Connection,
    kind: &str,
    entity: &str,
    entity_id: i64,
    payload: serde_json::Value,
) -> (usize, usize) {
    write(conn, |tx| {
        emit_as(tx, 5, None, Some(1), entity, entity_id, kind, &payload)?;
        let after = events::latest_event_id(tx)? - 1;
        let event: Event =
            events::read_events(tx, after, Some(1), &EventFilter::default())?.remove(0);
        Ok((handle(tx, 5, &event)?, handle(tx, 6, &event)?))
    })
}

fn revision_added(conn: &mut Connection, revision_id: i64) -> (usize, usize) {
    let payload = serde_json::json!({ "revision_id": revision_id });
    deliver(
        conn,
        "change.revision_added",
        "change",
        revision_id,
        payload,
    )
}

fn completed(conn: &mut Connection, issue: i64) -> (usize, usize) {
    conn.execute("UPDATE issue SET column_id = 91 WHERE id = ?1", [issue])
        .unwrap();
    let payload = serde_json::json!({ "from": { "column_id": 90 }, "to": { "column_id": 91 } });
    deliver(conn, "issue.moved", "issue", issue, payload)
}

fn initiative_completed(conn: &mut Connection) -> (usize, usize) {
    let payload = serde_json::json!({ "cards": [
        { "number": 1, "state_type": "completed" },
        { "number": 2, "state_type": "completed" },
    ] });
    deliver(conn, "initiative.completed", "initiative", 1, payload)
}

fn runs(conn: &Connection) -> Vec<ValidationRun> {
    let mut found = validation_runs::list(conn, "TRK", None).unwrap();
    found.reverse();
    found
}

/// What was queued: definition, tested revision, task, covered tasks.
fn queued(conn: &Connection) -> Vec<(String, String, i64, Vec<i64>)> {
    runs(conn)
        .into_iter()
        .map(|r| (r.definition.name, r.revision, r.number, r.covered))
        .collect()
}

fn entry(
    definition: &str,
    revision: &str,
    number: i64,
    covered: &[i64],
) -> (String, String, i64, Vec<i64>) {
    (definition.into(), revision.into(), number, covered.to_vec())
}

#[tokio::test]
async fn each_trigger_queues_its_definitions_once() {
    let (_dir, mut conn) = world().await;
    assert_eq!(revision_added(&mut conn, 1), (1, 0));
    assert_eq!(completed(&mut conn, 1), (1, 0));
    let manual = write(&mut conn, |tx| run_manual(tx, 7, &owner(), "TRK", 1));
    let again = write(&mut conn, |tx| run_manual(tx, 8, &owner(), "TRK", 1));
    assert_eq!(manual, again);
    assert_eq!(
        queued(&conn),
        [
            entry("revision", "abc1", 1, &[]),
            entry("task_completion", "abc1", 1, &[]),
            entry("manual", "abc1", 1, &[]),
        ]
    );
}

#[tokio::test]
async fn an_initiative_batch_covers_only_what_the_tested_commit_holds() {
    let (_dir, mut conn) = world().await;
    conn.execute("UPDATE issue SET column_id = 91", []).unwrap();
    // Neither task was integrated: each is tested on its own revision.
    assert_eq!(initiative_completed(&mut conn), (2, 0));
    for (change, revision, result, at) in [(1, "abc1", "main1", 2), (2, "abc2", "main2", 3)] {
        conn.execute(
            "INSERT INTO change_integration (change_id, request_id, requested_by, target,
                 revision, state, result, created, updated)
             VALUES (?1, ?2, 1, 'main', ?2, 'integrated', ?3, ?4, ?4)",
            params![change, revision, result, at],
        )
        .unwrap();
    }
    assert_eq!(initiative_completed(&mut conn), (1, 0));
    let found = queued(&conn);
    let name = "initiative_completion";
    assert_eq!(
        found,
        [
            entry(name, "abc1", 1, &[1]),
            entry(name, "abc2", 2, &[2]),
            entry(name, "main2", 2, &[1, 2]),
        ]
    );
    // The batch is listed for a task it only covers.
    assert_eq!(
        validation_runs::list(&conn, "TRK", Some(1)).unwrap().len(),
        2
    );
}

#[tokio::test]
async fn the_cursor_passes_events_once() {
    let (_dir, mut conn) = world().await;
    write(&mut conn, |tx| {
        let payload = serde_json::json!({ "revision_id": 1 });
        emit_as(
            tx,
            5,
            None,
            Some(1),
            "change",
            1,
            "change.revision_added",
            &payload,
        )
    });
    assert!(pending(&conn).unwrap());
    assert_eq!(write(&mut conn, |tx| step(tx, 6)).queued, 1);
    while write(&mut conn, |tx| step(tx, 7)).more {}
    assert!(!pending(&conn).unwrap());
    assert_eq!(runs(&conn).len(), 1);
}

#[tokio::test]
async fn a_full_queue_skips_the_run_and_a_project_runs_one_at_a_time() {
    let (_dir, mut conn) = world().await;
    write(&mut conn, |tx| {
        for _ in 0..MAX_QUEUED {
            let new = validation_runs::NewValidationRun {
                definition_id: 1,
                revision_id: 1,
            };
            validation_runs::create(tx, 2, &owner(), "TRK", new)?;
        }
        Ok(())
    });
    assert_eq!(revision_added(&mut conn, 2), (0, 0));
    let skipped: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM event WHERE kind = 'validation_run.skipped' AND entity_id = 2",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(skipped, 2, "once per delivery");

    assert!(write(&mut conn, |tx| validation_runs::claim_next(tx, 3)).is_some());
    assert!(write(&mut conn, |tx| validation_runs::claim_next(tx, 3)).is_none());
}

#[tokio::test]
async fn a_failed_run_is_one_inbox_item_until_the_definition_passes() {
    let (_dir, mut conn) = world().await;
    completed(&mut conn, 1);
    let end = |state| Finish {
        state,
        ..Finish::inconclusive("")
    };
    let id = write(&mut conn, |tx| validation_runs::claim_next(tx, 3))
        .unwrap()
        .id;
    write(&mut conn, |tx| {
        validation_runs::finish(tx, 4, id, &end(State::Failed))
    });
    // The card is completed, and the item shows all the same.
    let items = inbox::items(&conn, 10, None, None).unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].kind, inbox::Kind::ValidationFailed);
    assert_eq!(
        items[0].reason,
        "validation \"task_completion\" failed on revision abc1"
    );

    // Assigned to a person, it is theirs.
    conn.execute("UPDATE issue SET assignee_id = 1 WHERE id = 1", [])
        .unwrap();
    assert_eq!(inbox::count(&conn, 10, None).unwrap(), 0);
    assert_eq!(inbox::count(&conn, 10, Some(1)).unwrap(), 1);

    let again = write(&mut conn, |tx| {
        let new = validation_runs::NewValidationRun {
            definition_id: 2,
            revision_id: 1,
        };
        validation_runs::create(tx, 5, &owner(), "TRK", new)
    });
    write(&mut conn, |tx| validation_runs::claim_next(tx, 6));
    write(&mut conn, |tx| {
        validation_runs::finish(tx, 7, again.id, &end(State::Passed))
    });
    assert!(inbox::items(&conn, 10, None, Some(1)).unwrap().is_empty());
}
