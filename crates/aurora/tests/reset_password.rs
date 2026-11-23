//! `aurora reset-password` (TRK-52): the operation behind the command.

use std::path::Path;

use aurora::passwd::reset;
use aurora_store::auth::{self, Principal, Role, Scope};
use aurora_store::{Store, marker_path, now_millis};

const OLD: &str = "the old password";
const NEW: &str = "a brand new password";

struct Fixture {
    _dir: tempfile::TempDir,
    db: std::path::PathBuf,
    session: String,
}

/// An owner "Ada" with a live session, and an agent user "builder", then closed.
async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("test.db");
    let store = Store::open(&db).unwrap();
    let hash = auth::hash_password(OLD).unwrap();
    let session = store
        .write(move |tx| {
            let now = now_millis();
            let owner = auth::create_owner(tx, now, "Ada", &hash)?;
            let actor = Principal {
                user_id: owner.id,
                role: Role::Owner,
                scope: Scope::Write,
            };
            auth::create_agent_user(tx, now, &actor, "builder")?;
            Ok(auth::open_session(tx, now, owner.id)?.token)
        })
        .await
        .unwrap();
    store.close().await;
    Fixture {
        _dir: dir,
        db,
        session,
    }
}

async fn sign_in(db: &Path, name: &str, password: &str) -> bool {
    let store = Store::open(db).unwrap();
    let (name, password) = (name.to_owned(), password.to_owned());
    let result = store
        .write(move |tx| auth::sign_in(tx, now_millis(), &name, &password).map(|_| ()))
        .await;
    store.close().await;
    result.is_ok()
}

async fn session_is_live(db: &Path, token: &str) -> bool {
    let store = Store::open(db).unwrap();
    let token = token.to_owned();
    let found = store
        .read(move |c| auth::authenticate_session(c, now_millis(), &token))
        .await
        .unwrap();
    store.close().await;
    found.is_some()
}

async fn events(db: &Path, kind: &str) -> Vec<String> {
    let store = Store::open(db).unwrap();
    let kind = kind.to_owned();
    let rows = store
        .read(move |c| {
            let mut stmt = c.prepare("SELECT payload_json FROM event WHERE kind = ?1")?;
            let rows = stmt.query_map([kind], |row| row.get::<_, String>(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .unwrap();
    store.close().await;
    rows
}

#[tokio::test]
async fn the_new_password_works_the_old_one_and_the_sessions_do_not() {
    let f = fixture().await;
    assert!(session_is_live(&f.db, &f.session).await);

    let done = reset(&f.db, "ada", NEW, false).await.unwrap();
    assert_eq!(done.user.name, "Ada", "the name is matched without case");
    assert_eq!(done.sessions_ended, 1);

    assert!(
        !sign_in(&f.db, "Ada", OLD).await,
        "old password still works"
    );
    assert!(
        sign_in(&f.db, "Ada", NEW).await,
        "new password does not work"
    );
    assert!(
        !session_is_live(&f.db, &f.session).await,
        "the old session survived"
    );
    assert!(!marker_path(&f.db).exists(), "the marker was left behind");
}

#[tokio::test]
async fn the_event_is_recorded_without_the_password() {
    let f = fixture().await;
    reset(&f.db, "Ada", NEW, false).await.unwrap();
    let recorded = events(&f.db, "user.password_reset").await;
    assert_eq!(recorded.len(), 1);
    let payload: serde_json::Value = serde_json::from_str(&recorded[0]).unwrap();
    assert_eq!(payload["name"], "Ada");
    assert_eq!(payload["sessions_ended"], 1);
    assert!(!recorded[0].contains(NEW));
    assert!(!recorded[0].contains("argon2"));
}

#[tokio::test]
async fn a_wrong_user_name_changes_nothing() {
    let f = fixture().await;
    let err = reset(&f.db, "nobody", NEW, false).await.unwrap_err();
    assert!(format!("{err:#}").contains("user not found"), "{err:#}");
    assert!(sign_in(&f.db, "Ada", OLD).await);
    assert!(session_is_live(&f.db, &f.session).await);
    assert!(events(&f.db, "user.password_reset").await.is_empty());
    assert!(!marker_path(&f.db).exists());
}

#[tokio::test]
async fn an_agent_has_no_password_to_reset() {
    let f = fixture().await;
    let err = reset(&f.db, "builder", NEW, false).await.unwrap_err();
    assert!(format!("{err:#}").contains("has no password"), "{err:#}");
    assert!(
        !sign_in(&f.db, "builder", NEW).await,
        "an agent must not become able to sign in"
    );
    assert!(events(&f.db, "user.password_reset").await.is_empty());
}

#[tokio::test]
async fn a_short_password_is_refused_before_the_file_is_touched() {
    let f = fixture().await;
    let err = reset(&f.db, "Ada", "short", false).await.unwrap_err();
    assert!(format!("{err:#}").contains("at least"), "{err:#}");
    assert!(sign_in(&f.db, "Ada", OLD).await);
}

#[tokio::test]
async fn it_refuses_while_the_server_holds_the_file() {
    let f = fixture().await;
    let server = Store::open(&f.db).unwrap();
    let err = reset(&f.db, "Ada", NEW, false).await.unwrap_err();
    assert!(format!("{err:#}").contains("server"), "{err:#}");
    assert!(
        marker_path(&f.db).exists(),
        "the running server's marker must stay"
    );
    server.close().await;
    assert!(sign_in(&f.db, "Ada", OLD).await, "nothing was changed");
}

#[tokio::test]
async fn it_refuses_a_missing_file_without_creating_one() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("typo.db");
    let err = reset(&db, "Ada", NEW, false).await.unwrap_err();
    assert!(format!("{err:#}").contains("no such database"), "{err:#}");
    assert!(!db.exists());
    assert!(!marker_path(&db).exists());
}

#[tokio::test]
async fn it_refuses_a_database_that_fails_its_integrity_check() {
    let f = fixture().await;
    // Damage a page in the middle of the file; the header stays readable.
    let mut bytes = std::fs::read(&f.db).unwrap();
    assert!(bytes.len() > 8192, "the fixture is too small to damage");
    for byte in &mut bytes[4096..8192] {
        *byte = 0xA5;
    }
    std::fs::write(&f.db, &bytes).unwrap();
    for sidecar in ["-wal", "-shm"] {
        let mut name = f.db.file_name().unwrap().to_os_string();
        name.push(sidecar);
        let _ = std::fs::remove_file(f.db.with_file_name(name));
    }

    let err = reset(&f.db, "Ada", NEW, false).await.unwrap_err();
    let text = format!("{err:#}");
    assert!(
        text.contains("integrity") || text.contains("database"),
        "{text}"
    );
    assert!(!marker_path(&f.db).exists(), "the marker was left behind");
    assert_eq!(std::fs::read(&f.db).unwrap(), bytes, "the file was changed");
}
