use rusqlite::{Connection, Transaction};

use crate::auth::{Principal, Role, Scope};
use crate::test_definitions::{self, NewTestDefinition};
use crate::tests_support::projects::create_project;
use crate::validation_runs::*;
use crate::{Rejection, Store, StoreError};

fn person(user_id: i64, role: Role) -> Principal {
    Principal {
        user_id,
        role,
        scope: Scope::Write,
    }
}

/// A project TRK with a repository, definition 1 and change revision 1.
async fn world() -> (tempfile::TempDir, Connection, Principal) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = Store::open(&path).unwrap();
    let owner = person(1, Role::Owner);
    store
        .write(move |tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role, disabled) VALUES
                    (1, 'Owner', 'human', 'owner', 0);",
            )?;
            create_project(tx, 1, "TRK", "TRK", None)?;
            let new = NewTestDefinition {
                name: "unit".into(),
                command: vec!["cargo".into()],
                ..Default::default()
            };
            test_definitions::create(tx, 1, &owner, "TRK", new)?;
            Ok(())
        })
        .await
        .unwrap();
    store.close().await;
    let conn = Connection::open(&path).unwrap();
    // The rows a finished run would have left; only their ids matter here.
    conn.execute_batch(
        "PRAGMA foreign_keys = OFF;
         UPDATE project SET repo_path = '/repo';
         INSERT INTO issue (id, project_id, number, type_id, column_id, title, description,
             position, created, updated)
             VALUES (1, 1, 1, 0, 0, 'One', '', 0, 1, 1);
         INSERT INTO change VALUES (1, 1, 1, 'git', 'b', 'open', 1, 1);
         INSERT INTO change_revision (id, change_id, run_id, revision, created, files_changed)
             VALUES (1, 1, 1, 'abc123', 1, 1);",
    )
    .unwrap();
    (dir, conn, owner)
}

fn write<T>(
    conn: &mut Connection,
    f: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let tx = conn.transaction().unwrap();
    let out = f(&tx)?;
    tx.commit().unwrap();
    Ok(out)
}

fn new_run(definition_id: i64, revision_id: i64) -> NewValidationRun {
    NewValidationRun {
        definition_id,
        revision_id,
    }
}

fn rejection<T: std::fmt::Debug>(result: Result<T, StoreError>) -> Rejection {
    match result {
        Err(StoreError::Rejected(why)) => why,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn a_restart_makes_a_running_run_inconclusive_and_keeps_queued_ones() {
    let (_dir, mut conn, owner) = world().await;
    for _ in 0..2 {
        write(&mut conn, |tx| create(tx, 2, &owner, "TRK", new_run(1, 1))).unwrap();
    }
    let job = write(&mut conn, |tx| claim_next(tx, 3)).unwrap().unwrap();
    assert_eq!((job.id, job.revision.as_str()), (1, "abc123"));
    let process = Stray {
        pid: 7,
        started_at: 9,
    };
    write(&mut conn, |tx| set_process(tx, 1, process)).unwrap();

    let strays = write(&mut conn, |tx| reconcile(tx, 4)).unwrap();
    assert_eq!(strays, [process]);
    let left = get(&conn, "TRK", 1).unwrap();
    assert_eq!(left.state, State::Inconclusive);
    assert_eq!(left.finished, Some(4));
    assert_eq!(get(&conn, "TRK", 2).unwrap().state, State::Queued);

    // A late end of the old run changes nothing.
    let passed = Finish {
        state: State::Passed,
        ..Finish::inconclusive("")
    };
    assert!(!write(&mut conn, |tx| finish(tx, 5, 1, &passed)).unwrap());
    assert_eq!(get(&conn, "TRK", 1).unwrap().state, State::Inconclusive);
}

#[tokio::test]
async fn only_the_owner_starts_runs_of_known_definitions_and_revisions() {
    let (_dir, mut conn, owner) = world().await;
    let member = person(1, Role::Member);
    let refused = write(&mut conn, |tx| create(tx, 2, &member, "TRK", new_run(1, 1)));
    assert!(matches!(rejection(refused), Rejection::Forbidden(_)));
    for new in [new_run(2, 1), new_run(1, 2)] {
        let refused = write(&mut conn, |tx| create(tx, 2, &owner, "TRK", new));
        assert!(matches!(rejection(refused), Rejection::NotFound(_)));
    }

    // The run keeps the definition it was queued with.
    write(&mut conn, |tx| create(tx, 2, &owner, "TRK", new_run(1, 1))).unwrap();
    write(&mut conn, |tx| {
        test_definitions::delete(tx, 3, &owner, "TRK", 1)
    })
    .unwrap();
    let kept = list(&conn, "TRK", Some(1)).unwrap();
    assert_eq!(kept[0].definition.name, "unit");
    assert!(list(&conn, "TRK", Some(2)).unwrap().is_empty());
}

#[tokio::test]
async fn the_overview_counts_results_and_keeps_the_newest_of_each_definition() {
    let (_dir, conn, _owner) = world().await;
    assert_eq!(overview(&conn, "TRK", 0).unwrap(), Overview::default());
    // Twelve results of one definition and one still waiting; the first is
    // older than the time asked for.
    for n in 1..=12 {
        let state = if n % 4 == 0 { "failed" } else { "passed" };
        conn.execute(
            "INSERT INTO validation_run (project_id, definition_id, definition, revision_id, state,
                 requested_by, created, started, finished, duration_ms)
             VALUES (1, 1, '{\"name\":\"unit\"}', 1, ?1, 1, ?2, ?2, ?2, ?3)",
            rusqlite::params![state, n * 10, n * 1000],
        )
        .unwrap();
    }
    conn.execute(
        "INSERT INTO validation_run (project_id, definition_id, definition, revision_id, state,
             requested_by, created)
         VALUES (1, 2, '{\"name\":\"slow\"}', 1, 'queued', 1, 200)",
        [],
    )
    .unwrap();
    let found = overview(&conn, "TRK", 20).unwrap();
    assert_eq!((found.passed, found.failed), (8, 3));
    assert_eq!((found.inconclusive, found.unfinished), (0, 1));
    assert_eq!(found.typical_ms, Some(7000));
    assert_eq!(found.longest, Some(("unit".into(), 12000)));
    let unit = &found.recent[&1];
    assert_eq!(unit.len(), 10);
    assert_eq!((unit[0].state, unit[0].created), (State::Failed, 120));
    assert_eq!(found.recent[&2][0].state, State::Queued);
}
