//! Migration 0077 and `settings`: the public address stored, cleared, checked,
//! overridden by the start flag, repeat-safe, and whole or absent after a kill.

use crate::auth::{Principal, Role, Scope};
use crate::request_log::{RequestKey, Run};
use crate::settings::{self, AddressSource, PUBLIC_URL, PublicAddress};
use crate::{OpenOptions, Rejection, Store, StoreError};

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

async fn world() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    users(&store).await;
    (dir, store)
}

async fn users(store: &Store) {
    store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner');
                 INSERT INTO user (id, name, kind, role) VALUES (2, 'member', 'human', 'member');",
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn count(store: &Store, sql: &'static str) -> i64 {
    store
        .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
        .await
        .unwrap()
}

async fn events(store: &Store) -> i64 {
    count(
        store,
        "SELECT COUNT(*) FROM event WHERE kind = 'setting.changed'",
    )
    .await
}

fn invalid(err: StoreError) -> String {
    match err {
        StoreError::Rejected(Rejection::Invalid(text)) => text,
        other => panic!("expected an invalid-value refusal, got {other}"),
    }
}

#[tokio::test]
async fn setting_and_clearing_the_address_is_seen_at_once_and_after_a_restart() {
    let (dir, store) = world().await;
    assert_eq!(
        store.public_address(),
        PublicAddress {
            current: None,
            source: AddressSource::None,
            stored: None,
        }
    );

    store
        .set_public_url(owner(), Some(" http://tracker.example:8787/ ".into()), None)
        .await
        .unwrap();
    assert_eq!(
        store.public_url().as_deref(),
        Some("http://tracker.example:8787")
    );
    assert_eq!(store.public_address().source, AddressSource::Stored);
    let live = store.live_public_url();
    assert_eq!(live.current(), store.public_url());
    assert_eq!(events(&store).await, 1);

    // The value in effect again writes nothing.
    store
        .set_public_url(owner(), Some("http://tracker.example:8787".into()), None)
        .await
        .unwrap();
    assert_eq!(events(&store).await, 1);

    store.close().await;
    let store = Store::open(dir.path().join("test.db")).unwrap();
    assert_eq!(
        store.public_url().as_deref(),
        Some("http://tracker.example:8787")
    );

    store.set_public_url(owner(), None, None).await.unwrap();
    assert_eq!(store.public_url(), None);
    assert_eq!(store.public_address().source, AddressSource::None);
    assert_eq!(events(&store).await, 2);
    let (key, value): (String, Option<String>) = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT payload_json, (SELECT value FROM setting WHERE key = 'public_url')
                 FROM event WHERE kind = 'setting.changed' ORDER BY id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .await
        .unwrap();
    let payload: serde_json::Value = serde_json::from_str(&key).unwrap();
    assert_eq!(payload["key"], PUBLIC_URL);
    assert_eq!(payload["from"], "http://tracker.example:8787");
    assert_eq!(payload["to"], serde_json::Value::Null);
    assert_eq!(value, None, "a cleared setting keeps its row");

    // A blank value clears as well.
    store
        .set_public_url(owner(), Some("http://a.example".into()), None)
        .await
        .unwrap();
    store
        .set_public_url(owner(), Some("   ".into()), None)
        .await
        .unwrap();
    assert_eq!(store.public_url(), None);
    store.close().await;
}

#[tokio::test]
async fn the_start_flag_wins_over_the_stored_value() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let options = OpenOptions {
        public_url: Some("https://flag.example".into()),
        ..OpenOptions::default()
    };
    let store = Store::open_with(&path, &options).unwrap();
    users(&store).await;
    assert_eq!(store.public_address().source, AddressSource::Flag);

    store
        .set_public_url(owner(), Some("http://stored.example".into()), None)
        .await
        .unwrap();
    assert_eq!(
        store.public_address(),
        PublicAddress {
            current: Some("https://flag.example".into()),
            source: AddressSource::Flag,
            stored: Some("http://stored.example".into()),
        }
    );
    store.close().await;

    // Without the flag the stored value is the one in effect.
    let store = Store::open(&path).unwrap();
    assert_eq!(store.public_address().source, AddressSource::Stored);
    assert_eq!(store.public_url().as_deref(), Some("http://stored.example"));
    store.close().await;
}

#[tokio::test]
async fn invalid_addresses_and_members_are_refused_and_change_nothing() {
    let (_dir, store) = world().await;
    store
        .set_public_url(owner(), Some("http://kept.example".into()), None)
        .await
        .unwrap();
    for (given, reason) in [
        ("tracker.example", "must start with http:// or https://"),
        (
            "ftp://tracker.example",
            "must start with http:// or https://",
        ),
        ("http://user@tracker.example", "must not contain user info"),
        ("http://tracker.example/?a=1", "must not contain a query"),
        ("http://tracker .example", "must not contain spaces"),
    ] {
        let err = store
            .set_public_url(owner(), Some(given.into()), None)
            .await
            .unwrap_err();
        let text = invalid(err);
        assert!(text.starts_with("the public address "), "{text}");
        assert!(text.contains(reason), "{given}: {text}");
    }
    let err = store
        .set_public_url(member(), Some("http://member.example".into()), None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, StoreError::Rejected(Rejection::Forbidden(_))),
        "{err}"
    );
    let err = store
        .write(|tx| settings::set(tx, 1, &owner(), "no_such_setting", Some("x")))
        .await
        .unwrap_err();
    assert!(invalid(err).contains("no setting named"));

    assert_eq!(store.public_url().as_deref(), Some("http://kept.example"));
    assert_eq!(events(&store).await, 1);
    store.close().await;
}

#[tokio::test]
async fn the_same_request_id_twice_changes_nothing_twice() {
    let (_dir, store) = world().await;
    let key = || RequestKey::new(1, "settings-public-0001", &[b"public_url"]).unwrap();
    let first = store
        .set_public_url(owner(), Some("http://a.example".into()), Some(key()))
        .await
        .unwrap();
    assert!(
        matches!(&first, Run::Fresh(reply) if reply.body == "\"http://a.example\""),
        "{first:?}"
    );
    // Someone else changes it in between; the repeat must not undo that.
    store
        .set_public_url(owner(), Some("http://b.example".into()), None)
        .await
        .unwrap();
    let again = store
        .set_public_url(owner(), Some("http://a.example".into()), Some(key()))
        .await
        .unwrap();
    assert!(matches!(again, Run::Replayed(_)), "{again:?}");
    assert_eq!(store.public_url().as_deref(), Some("http://b.example"));
    assert_eq!(events(&store).await, 2);
    store.close().await;
}

// ---- a kill between the change and the commit, and right after it ----

const KILL_DB: &str = "AURORA_SETTINGS_KILL_DB";
const KILL_HELPER: &str = "tests_settings::kill_helper_sets_the_public_address";

/// Runs only as the child of the crash test below.
#[tokio::test]
async fn kill_helper_sets_the_public_address() {
    let Ok(path) = std::env::var(KILL_DB) else {
        return;
    };
    let store = Store::open(path).unwrap();
    let _ = store
        .set_public_url(owner(), Some("http://new.example".into()), None)
        .await;
    // Reaching this line means the failpoint did not fire.
}

fn kill_child(path: &std::path::Path, point: &str) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([KILL_HELPER, "--exact", "--test-threads=1", "--nocapture"])
        .env(KILL_DB, path)
        .env("AURORA_TEST_FAILPOINT", point)
        .status()
        .unwrap();
    assert!(!status.success(), "child must die abnormally, got {status}");
}

#[tokio::test]
async fn a_kill_leaves_the_whole_change_or_none_of_it() {
    let (dir, store) = world().await;
    store
        .set_public_url(owner(), Some("http://old.example".into()), None)
        .await
        .unwrap();
    store.close().await;
    let path = dir.path().join("test.db");

    kill_child(&path, "before_commit");
    let store = Store::open(&path).unwrap();
    assert!(store.open_report().unclean_shutdown);
    assert_eq!(store.public_url().as_deref(), Some("http://old.example"));
    assert_eq!(events(&store).await, 1, "no event without the change");
    store.close().await;

    kill_child(&path, "after_commit");
    let store = Store::open(&path).unwrap();
    assert_eq!(store.public_url().as_deref(), Some("http://new.example"));
    assert_eq!(events(&store).await, 2, "the change and its event together");
    store.close().await;
}
