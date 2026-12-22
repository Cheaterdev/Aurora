//! Test definitions: what is stored and refused, who may write, and events.

use std::collections::BTreeMap;

use crate::auth::{Principal, Role, Scope};
use crate::test_definitions::{self, CostClass, NewTestDefinition, TestDefinitionPatch};
use crate::tests_support::projects::create_project;
use crate::{Rejection, Store, StoreError};

const OWNER: Principal = Principal {
    user_id: 1,
    role: Role::Owner,
    scope: Scope::Write,
};

async fn open() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role, disabled) VALUES
                    (1, 'Owner', 'human', 'owner', 0),
                    (2, 'ann', 'human', 'member', 0),
                    (3, 'bot', 'agent', 'agent', 0);",
            )?;
            create_project(tx, 1, "TRK", "TRK", None)?;
            create_project(tx, 1, "OTH", "Other", None)?;
            Ok(())
        })
        .await
        .unwrap();
    (dir, store)
}

fn new(name: &str) -> NewTestDefinition {
    NewTestDefinition {
        name: name.into(),
        command: vec!["cargo".into(), "test".into(), "a b; c".into()],
        ..NewTestDefinition::default()
    }
}

async fn create(
    store: &Store,
    new: NewTestDefinition,
) -> Result<test_definitions::TestDefinition, StoreError> {
    store
        .write(move |tx| test_definitions::create(tx, 10, &OWNER, "TRK", new))
        .await
}

async fn events(store: &Store) -> Vec<(String, String)> {
    store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT kind, payload_json FROM event
                 WHERE entity_kind = 'test_definition' ORDER BY id",
            )?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .unwrap()
}

fn is_invalid(result: Result<test_definitions::TestDefinition, StoreError>) -> bool {
    matches!(result, Err(StoreError::Rejected(Rejection::Invalid(_))))
}

#[tokio::test]
async fn a_definition_is_stored_changed_and_removed_with_events() {
    let (_dir, store) = open().await;
    let made = create(
        &store,
        NewTestDefinition {
            dir: ".\\crates//aurora-store/".into(),
            env: BTreeMap::from([("RUST_LOG".into(), "warn".into())]),
            areas: vec!["crates\\aurora-store".into(), "@Store".into()],
            ..new(" unit ")
        },
    )
    .await
    .unwrap();
    assert_eq!(made.name, "unit");
    assert_eq!(made.command[2], "a b; c");
    assert_eq!(made.dir, "crates/aurora-store");
    assert_eq!(made.areas, ["crates/aurora-store", "@store"]);
    assert_eq!(made.timeout_seconds, 600);
    assert_eq!(made.cost_class, CostClass::Normal);

    let id = made.id;
    let patch = TestDefinitionPatch {
        cost_class: Some(CostClass::Expensive),
        dir: Some(".".into()),
        ..TestDefinitionPatch::default()
    };
    for _ in 0..2 {
        let patch = patch.clone();
        let changed = store
            .write(move |tx| test_definitions::update(tx, 20, &OWNER, "TRK", id, patch))
            .await
            .unwrap();
        assert_eq!(changed.dir, "");
        assert_eq!(changed.updated, 20);
    }
    let listed = store
        .read(|c| test_definitions::list(c, "TRK"))
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    let found = store
        .read(|c| test_definitions::get_by_name(c, "TRK", "UNIT"))
        .await
        .unwrap();
    assert_eq!(found, listed[0]);
    // Another project does not reach it by id.
    assert!(
        store
            .read(move |c| test_definitions::get(c, "OTH", id))
            .await
            .is_err()
    );

    store
        .write(move |tx| test_definitions::delete(tx, 30, &OWNER, "TRK", id))
        .await
        .unwrap();
    assert!(
        store
            .read(|c| test_definitions::list(c, "TRK"))
            .await
            .unwrap()
            .is_empty()
    );
    // The second, identical patch wrote nothing, and no event carries values.
    assert_eq!(
        events(&store).await,
        [
            ("test_definition.created", r#"{"name":"unit"}"#),
            (
                "test_definition.updated",
                r#"{"changed":["dir","cost_class"],"name":"unit"}"#
            ),
            ("test_definition.deleted", r#"{"name":"unit"}"#),
        ]
        .map(|(kind, payload)| (kind.to_string(), payload.to_string()))
    );
}

#[tokio::test]
async fn names_are_unique_within_a_project() {
    let (_dir, store) = open().await;
    create(&store, new("unit")).await.unwrap();
    let other = create(&store, new("lint")).await.unwrap().id;
    let again = create(&store, new("Unit")).await;
    assert!(matches!(
        again,
        Err(StoreError::Rejected(Rejection::Conflict(_)))
    ));
    let rename = TestDefinitionPatch {
        name: Some("unit".into()),
        ..TestDefinitionPatch::default()
    };
    let renamed = store
        .write(move |tx| test_definitions::update(tx, 20, &OWNER, "TRK", other, rename))
        .await;
    assert!(matches!(
        renamed,
        Err(StoreError::Rejected(Rejection::Conflict(_)))
    ));
    store
        .write(|tx| test_definitions::create(tx, 10, &OWNER, "OTH", new("unit")))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_folder_outside_the_repository_is_refused() {
    let (_dir, store) = open().await;
    for dir in [
        "..",
        "a/../..",
        "a\\..\\..\\b",
        "/etc",
        "\\\\server\\share",
        "C:\\temp",
        "c:temp",
        ".. ",
        "a/.. /b",
        "a/...",
        "a\nb",
    ] {
        let bad = NewTestDefinition {
            dir: dir.into(),
            ..new("unit")
        };
        assert!(is_invalid(create(&store, bad).await), "{dir:?}");
    }
    assert!(events(&store).await.is_empty());
}

#[tokio::test]
async fn unusable_values_are_refused() {
    let (_dir, store) = open().await;
    let env = |pairs: &[(&str, &str)]| NewTestDefinition {
        env: pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        ..new("unit")
    };
    let cases = [
        new("  "),
        NewTestDefinition {
            command: Vec::new(),
            ..new("unit")
        },
        NewTestDefinition {
            command: vec![" ".into()],
            ..new("unit")
        },
        NewTestDefinition {
            command: vec!["a\0".into()],
            ..new("unit")
        },
        env(&[("1A", "x")]),
        env(&[("A=B", "x")]),
        env(&[("A", "x\0")]),
        env(&[("Path", "x"), ("PATH", "y")]),
        NewTestDefinition {
            timeout_seconds: Some(0),
            ..new("unit")
        },
        NewTestDefinition {
            areas: vec!["../x".into()],
            ..new("unit")
        },
    ];
    for bad in cases {
        let what = format!("{bad:?}");
        assert!(is_invalid(create(&store, bad).await), "{what}");
    }
}

#[tokio::test]
async fn only_the_owner_writes() {
    let (_dir, store) = open().await;
    let id = create(&store, new("unit")).await.unwrap().id;
    for (user_id, role) in [(2, Role::Member), (3, Role::Agent)] {
        let actor = Principal {
            user_id,
            role,
            scope: Scope::Write,
        };
        let results = [
            store
                .write(move |tx| test_definitions::create(tx, 20, &actor, "TRK", new("more")))
                .await,
            store
                .write(move |tx| {
                    let patch = TestDefinitionPatch {
                        command: Some(vec!["other".into()]),
                        ..TestDefinitionPatch::default()
                    };
                    test_definitions::update(tx, 20, &actor, "TRK", id, patch)
                })
                .await,
            store
                .write(move |tx| test_definitions::delete(tx, 20, &actor, "TRK", id))
                .await,
        ];
        for result in results {
            assert!(matches!(
                result,
                Err(StoreError::Rejected(Rejection::Forbidden(_)))
            ));
        }
    }
    assert_eq!(events(&store).await.len(), 1);
}
