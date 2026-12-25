//! A task's validation state for its newest revision, and the gate on
//! integration that asks for it.

use rusqlite::{Connection, Transaction};

use crate::auth::{Principal, Role, Scope};
use crate::gates::{self, Operation, Subject};
use crate::projects::Rejection;
use crate::test_definitions::{self, NewTestDefinition};
use crate::tests_rules::set_rules;
use crate::tests_support::projects::create_project;
use crate::validation_gate::*;
use crate::validation_policy::{Mode, Rule, Trigger};
use crate::validation_runs::{self, Finish, NewValidationRun, State};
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

/// Project TRK with a repository and task 1, whose change has one revision.
/// Definition 1 `unit` is due per revision, 2 `full` at task completion and 3
/// `soak` only at an initiative's completion.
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
            for name in ["unit", "full", "soak"] {
                let new = NewTestDefinition {
                    name: name.into(),
                    command: vec!["cargo".into()],
                    ..Default::default()
                };
                test_definitions::create(tx, 1, &owner(), "TRK", new)?;
            }
            let rules = [
                rule(Trigger::Revision, "unit"),
                rule(Trigger::TaskCompletion, "full"),
                rule(Trigger::InitiativeCompletion, "soak"),
            ];
            set_rules(tx, 1, &owner(), "TRK", None, &rules)?;
            Ok(())
        })
        .await
        .unwrap();
    store.close().await;
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF;
         UPDATE project SET repo_path = '/repo';
         INSERT INTO \"column\" (id, project_id, name, state_type, position)
             VALUES (90, 1, 'Doing', 'started', 90);
         INSERT INTO issue (id, project_id, number, type_id, column_id, title, description,
             position, created, updated)
             VALUES (1, 1, 1, 0, 90, 'One', '', 0, 1, 1);
         INSERT INTO change VALUES (1, 1, 1, 'git', 'a', 'open', 1, 1);",
    )
    .unwrap();
    (dir, conn)
}

fn revision(conn: &Connection, id: i64) {
    conn.execute(
        "INSERT INTO change_revision (id, change_id, run_id, revision, created, files_changed)
         VALUES (?1, 1, ?1, 'abc' || ?1, 1, 1)",
        [id],
    )
    .unwrap();
}

fn write<T>(
    conn: &mut Connection,
    f: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let tx = conn.transaction()?;
    let out = f(&tx)?;
    tx.commit()?;
    Ok(out)
}

/// Queues and finishes a run of `definition` on `revision_id`.
fn ran(conn: &mut Connection, definition: i64, revision_id: i64, state: State) {
    write(conn, |tx| {
        let new = NewValidationRun {
            definition_id: definition,
            revision_id,
        };
        validation_runs::create(tx, 2, &owner(), "TRK", new)?;
        let job = validation_runs::claim_next(tx, 2)?.expect("queued");
        let mut end = Finish::inconclusive("test");
        end.state = state;
        validation_runs::finish(tx, 3, job.id, &end)
    })
    .unwrap();
}

fn state(conn: &Connection) -> Validation {
    for_issue(conn, "TRK", 1).unwrap()
}

fn reasons(conn: &Connection) -> Vec<String> {
    gates::evaluate_with(
        &[&ValidationRequired],
        conn,
        Operation::Integrate,
        Subject::Change {
            project_id: 1,
            change_id: 1,
        },
    )
    .unwrap()
    .blocks
    .into_iter()
    .map(|b| b.block.reason)
    .collect()
}

#[tokio::test]
async fn the_state_follows_the_newest_revision_and_an_older_pass_goes_stale() {
    let (_dir, mut conn) = world().await;
    assert_eq!(state(&conn).state, Status::NotRequired, "no revision");

    revision(&conn, 1);
    let found = state(&conn);
    assert_eq!(found.state, Status::Pending);
    assert_eq!(found.revision.as_deref(), Some("abc1"));
    let names: Vec<&str> = found.checks.iter().map(|c| c.definition.as_str()).collect();
    assert_eq!(names, ["unit", "full"], "not the initiative's check");

    ran(&mut conn, 1, 1, State::Passed);
    assert_eq!(state(&conn).state, Status::Pending, "one of two");
    ran(&mut conn, 2, 1, State::Inconclusive);
    assert_eq!(state(&conn).state, Status::Inconclusive);
    ran(&mut conn, 2, 1, State::Failed);
    let found = state(&conn);
    assert_eq!(found.state, Status::Failed);
    assert_eq!(found.failed, ["full"]);
    ran(&mut conn, 2, 1, State::Passed);
    let found = state(&conn);
    assert_eq!(found.state, Status::Passed, "the newest run counts");
    assert_eq!(found.stale_pass, None);

    revision(&conn, 2);
    let found = state(&conn);
    assert_eq!(found.state, Status::Pending);
    assert_eq!(found.revision.as_deref(), Some("abc2"));
    assert_eq!(found.stale_pass.as_deref(), Some("abc1"));

    conn.execute("DELETE FROM workflow", []).unwrap();
    assert_eq!(state(&conn).state, Status::NotRequired, "no policy");
}

#[tokio::test]
async fn the_gate_blocks_only_while_on_and_the_owner_can_override_one_revision() {
    let (_dir, mut conn) = world().await;
    revision(&conn, 1);
    assert!(reasons(&conn).is_empty(), "off by default");
    let refused = write(&mut conn, |tx| {
        let member = Principal {
            role: Role::Member,
            ..owner()
        };
        set_required(tx, 4, &member, "TRK", true)
    });
    assert!(matches!(
        refused.unwrap_err(),
        StoreError::Rejected(Rejection::Forbidden(_))
    ));
    assert!(write(&mut conn, |tx| set_required(tx, 4, &owner(), "TRK", true)).unwrap());

    ran(&mut conn, 1, 1, State::Failed);
    let why = reasons(&conn);
    assert!(
        why[0].contains("failed: unit; not run yet: full"),
        "{why:?}"
    );
    assert!(why[0].contains("only the owner can override"), "{why:?}");

    let blank = write(&mut conn, |tx| {
        override_validation(tx, 5, &owner(), "TRK", 1, " ")
    });
    assert!(blank.is_err());
    let over = |conn: &mut Connection| {
        write(conn, |tx| {
            override_validation(tx, 5, &owner(), "TRK", 1, "urgent")
        })
    };
    assert!(over(&mut conn).unwrap());
    assert!(!over(&mut conn).unwrap(), "safe to repeat");
    assert!(reasons(&conn).is_empty());
    assert!(state(&conn).overridden);
    assert_eq!(state(&conn).state, Status::Failed, "the state stays true");
    let recorded: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM event WHERE kind = 'gate.overridden'
             AND json_extract(payload_json, '$.gate') = 'validation_required'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(recorded, 1);

    revision(&conn, 2);
    assert_eq!(reasons(&conn).len(), 1, "a newer revision needs its own");
    ran(&mut conn, 1, 2, State::Passed);
    ran(&mut conn, 2, 2, State::Passed);
    assert!(reasons(&conn).is_empty(), "passed");
    let needless = over(&mut conn);
    assert!(matches!(
        needless.unwrap_err(),
        StoreError::Rejected(Rejection::Conflict(_))
    ));
}
