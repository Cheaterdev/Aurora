//! Coordinator notes: pinning, who may pin, one pin per project, archiving
//! the pinned document, the agent role, the replay and the migration.

use crate::agents::{self, AgentPatch, NewAgent};
use crate::auth::{Principal, Role, Scope};
use crate::documents::{self, NewDocument};
use crate::events::{self, EventFilter};
use crate::invariants;
use crate::notes;
use crate::projects::Rejection;
use crate::tests_support::projects;
use crate::tests_support::test_actor;
use crate::{Store, StoreError};

fn owner() -> Principal {
    Principal {
        user_id: crate::tests_support::TEST_USER_ID,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

fn member() -> Principal {
    Principal {
        role: Role::Member,
        ..owner()
    }
}

fn rejection(err: StoreError) -> Rejection {
    match err {
        StoreError::Rejected(r) => r,
        other => panic!("expected a rejection, got {other}"),
    }
}

struct World {
    _dir: tempfile::TempDir,
    store: Store,
    /// Documents: `a`, `b` in TRK, `other` in OTH.
    a: i64,
    b: i64,
    other: i64,
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (a, b, other) = store
        .write(|tx| {
            let actor = test_actor(tx);
            let mut ids = Vec::new();
            for key in ["TRK", "OTH"] {
                projects::create_project(tx, 1, key, key, None)?;
            }
            for (key, title, body) in [
                ("TRK", "Notes A", "first notes"),
                ("TRK", "Notes B", "second"),
                ("OTH", "Elsewhere", "x"),
            ] {
                ids.push(
                    documents::create_document(
                        tx,
                        2,
                        &actor,
                        key,
                        NewDocument {
                            title: title.into(),
                            body: Some(body.into()),
                            parent: None,
                        },
                    )?
                    .document
                    .id,
                );
            }
            Ok((ids[0], ids[1], ids[2]))
        })
        .await
        .unwrap();
    World {
        _dir: dir,
        store,
        a,
        b,
        other,
    }
}

async fn pin(
    w: &World,
    actor: Principal,
    key: &str,
    id: i64,
) -> Result<notes::NotesInfo, StoreError> {
    let key = key.to_string();
    w.store
        .write(move |tx| notes::pin(tx, 10, &actor, &key, id))
        .await
}

async fn info(w: &World, key: &str) -> notes::NotesInfo {
    let key = key.to_string();
    w.store.read(move |c| notes::info(c, &key)).await.unwrap()
}

async fn kinds(w: &World) -> Vec<String> {
    w.store
        .read(|c| {
            Ok(
                events::read_events(c, 0, Some(500), &EventFilter::default())?
                    .into_iter()
                    .filter(|e| e.kind.starts_with("project.notes_"))
                    .map(|e| e.kind)
                    .collect(),
            )
        })
        .await
        .unwrap()
}

async fn invariants_hold(w: &World) {
    let report = w.store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
}

#[tokio::test]
async fn a_project_starts_without_notes_and_a_pin_shows_title_and_size() {
    let w = world().await;
    assert_eq!(info(&w, "TRK").await.pinned, None);
    let pinned = pin(&w, owner(), "TRK", w.a).await.unwrap().pinned.unwrap();
    assert_eq!(pinned.document_id, w.a);
    assert_eq!(pinned.title, "Notes A");
    assert_eq!(pinned.chars, "first notes".len() as i64);
    assert_eq!(info(&w, "OTH").await.pinned, None);
    invariants_hold(&w).await;
}

#[tokio::test]
async fn only_an_owner_pins_and_unpins() {
    let w = world().await;
    let agent = w
        .store
        .write(|tx| {
            let actor = test_actor(tx);
            let made = agents::create_agent(
                tx,
                3,
                &actor,
                NewAgent {
                    name: Some("bot".into()),
                    command: "x".into(),
                    projects: vec!["TRK".into()],
                    ..NewAgent::default()
                },
            )?;
            Ok(Principal {
                user_id: made.user_id,
                role: Role::Agent,
                scope: Scope::Write,
            })
        })
        .await
        .unwrap();
    for who in [member(), agent] {
        let err = pin(&w, who, "TRK", w.a).await.unwrap_err();
        assert!(matches!(rejection(err), Rejection::Forbidden(_)));
    }
    pin(&w, owner(), "TRK", w.a).await.unwrap();
    for who in [member(), agent] {
        let err = w
            .store
            .write(move |tx| notes::unpin(tx, 11, &who, "TRK"))
            .await
            .unwrap_err();
        assert!(matches!(rejection(err), Rejection::Forbidden(_)));
    }
    assert!(info(&w, "TRK").await.pinned.is_some());
    assert_eq!(kinds(&w).await, ["project.notes_pinned"]);
}

#[tokio::test]
async fn one_notes_document_per_project_and_pinning_another_replaces_it() {
    let w = world().await;
    pin(&w, owner(), "TRK", w.a).await.unwrap();
    // The same document again writes nothing.
    pin(&w, owner(), "TRK", w.a).await.unwrap();
    assert_eq!(kinds(&w).await.len(), 1);
    let replaced = pin(&w, owner(), "TRK", w.b).await.unwrap().pinned.unwrap();
    assert_eq!(replaced.document_id, w.b);
    assert_eq!(kinds(&w).await.len(), 2);
    invariants_hold(&w).await;
}

#[tokio::test]
async fn a_document_of_another_project_or_an_archived_one_cannot_be_pinned() {
    let w = world().await;
    let err = pin(&w, owner(), "TRK", w.other).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::NotFound(_)));
    let err = pin(&w, owner(), "TRK", 9999).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::NotFound(_)));
    let id = w.b;
    w.store
        .write(move |tx| {
            let actor = test_actor(tx);
            documents::archive_document(tx, 5, &actor, "TRK", id)?;
            Ok(())
        })
        .await
        .unwrap();
    let err = pin(&w, owner(), "TRK", w.b).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));
    assert_eq!(info(&w, "TRK").await.pinned, None);
    assert!(kinds(&w).await.is_empty());
}

#[tokio::test]
async fn unpin_removes_the_pin_keeps_the_document_and_repeats_quietly() {
    let w = world().await;
    pin(&w, owner(), "TRK", w.a).await.unwrap();
    for _ in 0..2 {
        let after = w
            .store
            .write(|tx| notes::unpin(tx, 12, &owner(), "TRK"))
            .await
            .unwrap();
        assert_eq!(after.pinned, None);
    }
    assert_eq!(
        kinds(&w).await,
        ["project.notes_pinned", "project.notes_unpinned"]
    );
    let id = w.a;
    let still = w
        .store
        .read(move |c| documents::get_document(c, "TRK", id))
        .await
        .unwrap();
    assert!(!still.document.archived);
    invariants_hold(&w).await;
}

#[tokio::test]
async fn archiving_the_pinned_document_unpins_it_with_an_event() {
    let w = world().await;
    pin(&w, owner(), "TRK", w.a).await.unwrap();
    let id = w.a;
    w.store
        .write(move |tx| {
            let actor = test_actor(tx);
            documents::archive_document(tx, 6, &actor, "TRK", id)?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(info(&w, "TRK").await.pinned, None);
    let reasons: Vec<String> = w
        .store
        .read(|c| {
            Ok(
                events::read_events(c, 0, Some(500), &EventFilter::default())?
                    .into_iter()
                    .filter(|e| e.kind == "project.notes_unpinned")
                    .map(|e| e.payload["reason"].as_str().unwrap_or("").to_string())
                    .collect(),
            )
        })
        .await
        .unwrap();
    assert_eq!(reasons, ["archived"]);
    // Archiving a document that is not pinned leaves the pin alone.
    pin(&w, owner(), "TRK", w.b).await.unwrap();
    let other = w.a;
    w.store
        .write(move |tx| {
            let actor = test_actor(tx);
            documents::unarchive_document(tx, 7, &actor, "TRK", other)?;
            documents::archive_document(tx, 8, &actor, "TRK", other)?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(info(&w, "TRK").await.pinned.unwrap().document_id, w.b);
    invariants_hold(&w).await;
}

#[tokio::test]
async fn the_agent_role_defaults_to_worker_changes_with_an_event_and_refuses_unknown_roles() {
    let w = world().await;
    let (id, role) = w
        .store
        .write(|tx| {
            let actor = test_actor(tx);
            let made = agents::create_agent(
                tx,
                3,
                &actor,
                NewAgent {
                    name: Some("lead".into()),
                    command: "x".into(),
                    ..NewAgent::default()
                },
            )?;
            Ok((made.id, made.role))
        })
        .await
        .unwrap();
    assert_eq!(role, "worker");
    let bad = w
        .store
        .write(move |tx| {
            let actor = test_actor(tx);
            agents::update_agent(
                tx,
                4,
                &actor,
                id,
                AgentPatch {
                    role: Some("boss".into()),
                    ..AgentPatch::default()
                },
            )
        })
        .await
        .unwrap_err();
    assert!(matches!(rejection(bad), Rejection::Invalid(_)));
    let changed = w
        .store
        .write(move |tx| {
            let actor = test_actor(tx);
            agents::update_agent(
                tx,
                5,
                &actor,
                id,
                AgentPatch {
                    role: Some("coordinator".into()),
                    ..AgentPatch::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(changed.role, "coordinator");
    invariants_hold(&w).await;
}

#[tokio::test]
async fn migration_on_a_populated_database_adds_notes_and_roles() {
    use crate::migrations::MIGRATIONS;
    use crate::{OpenOptions, snapshot};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..34]).unwrap();
    assert_eq!(old.schema_version(), 34);
    old.close().await;
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO user (id, name, kind, role) VALUES (4242, 'Owner', 'human', 'owner');
         INSERT INTO user (id, name, kind, role) VALUES (4243, 'bot', 'agent', 'agent');
         INSERT INTO project (id, key, name, created, next_issue_number) VALUES (1, 'AA', 'First', 10, 1);
         INSERT INTO document (id, project_id, title, body, position, created, updated)
             VALUES (1, 1, 'Plan', 'text', 1.0, 1, 1);
         INSERT INTO agent (id, user_id, command, created, updated) VALUES (1, 4243, 'x', 1, 1);",
    )
    .unwrap();
    drop(raw);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    assert_eq!(info_of(&store, "AA").await.pinned, None);
    let role: String = store
        .read(|c| Ok(c.query_row("SELECT role FROM agent WHERE id = 1", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert_eq!(role, "worker");
    store
        .write(|tx| {
            notes::pin(tx, 20, &owner(), "AA", 1)?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(info_of(&store, "AA").await.pinned.unwrap().document_id, 1);
    store.close().await;
    let (folder, manifest) = snapshot::take(&path, &dir.path().join("backups")).unwrap();
    assert_eq!(manifest.tables["project"], 1);
    assert!(snapshot::verify(&folder).is_ok());
}

async fn info_of(store: &Store, key: &str) -> notes::NotesInfo {
    let key = key.to_string();
    store.read(move |c| notes::info(c, &key)).await.unwrap()
}
