//! Migration 0073 and `workers`: pairing, worker keys, settings versions,
//! revocation, events in the same transaction, repeats and a kill mid-change.

use std::collections::BTreeMap;

use crate::agents::{self, NewAgent};
use crate::auth::{self, KeyKind, Principal, Role, Scope};
use crate::events::{self, Event, EventFilter};
use crate::migrations::MIGRATIONS;
use crate::projects::Rejection;
use crate::request_log::{self, DEFAULT_RETENTION, Reply, RequestKey, Run};
use crate::tests_support::projects;
use crate::workers::{
    self, CustomTool, DEFAULT_LEASE_SECS, PAIRING_CODE_LIFETIME_MS, PairRequest, Paired, Settings,
    SignedIn, Tool, ToolStatus,
};
use crate::{OpenOptions, Store, StoreError, invariants, replay};

const NOW: i64 = 1_000_000;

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

fn rejection(err: StoreError) -> Rejection {
    match err {
        StoreError::Rejected(rejection) => rejection,
        other => panic!("expected a rejection, got {other}"),
    }
}

async fn seed(store: &Store) {
    store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                     (1, 'owner', 'human', 'owner'),
                     (2, 'member', 'human', 'member');",
            )?;
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_project(tx, 1, "OPS", "Operations", None)?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn world() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    seed(&store).await;
    (dir, store)
}

async fn code(store: &Store, now: i64) -> String {
    store
        .write(move |tx| workers::create_pairing_code(tx, now, &owner()))
        .await
        .unwrap()
        .code
}

async fn pair_as(store: &Store, code: String, name: &'static str) -> Result<Paired, StoreError> {
    store
        .write(move |tx| {
            workers::pair(
                tx,
                NOW + 1,
                &PairRequest {
                    code: &code,
                    name,
                    version: "0.1.0",
                    address: Some("192.168.1.20"),
                },
            )
        })
        .await
}

async fn paired(store: &Store, name: &'static str) -> Paired {
    let code = code(store, NOW).await;
    pair_as(store, code, name).await.unwrap()
}

async fn worker_events(store: &Store) -> Vec<Event> {
    store
        .read(|c| {
            events::read_events(
                c,
                0,
                Some(500),
                &EventFilter {
                    kind_prefix: Some("worker.".into()),
                    ..EventFilter::default()
                },
            )
        })
        .await
        .unwrap()
}

async fn checks_green(store: &Store) {
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
    let log = store
        .read(|c| events::read_events(c, 0, None, &EventFilter::default()))
        .await
        .unwrap();
    let from_log = replay::replay(&log).unwrap();
    let from_tables = store.read(replay::table_snapshot).await.unwrap();
    assert!(replay::diff(&from_log, &from_tables).is_empty());
}

async fn save(
    store: &Store,
    worker: i64,
    expected: Option<i64>,
    settings: Settings,
) -> Result<workers::SettingsVersion, StoreError> {
    store
        .write(move |tx| {
            workers::update_settings(tx, NOW + 5, &owner(), worker, expected, &settings)
        })
        .await
}

fn count(store: &Store, sql: &'static str) -> impl Future<Output = i64> {
    let store = store.clone();
    async move {
        store
            .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }
}

// ---- the migration ----

#[tokio::test]
async fn the_previous_schema_migrates_and_old_keys_stay_ordinary() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let before = MIGRATIONS.iter().position(|m| m.version == 73).unwrap();
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..before]).unwrap();
    assert_eq!(old.schema_version(), 72);
    // Today's `create_key` (and `create_project`) need newer columns, so the
    // users and the old key are written as the old code did.
    let key = format!("{}{}", auth::KEY_PREFIX, "ab".repeat(32));
    let hash = crate::auth::sha256_hex(&key);
    old.write(move |tx| {
        tx.execute_batch(
            "INSERT INTO user (id, name, kind, role) VALUES
                 (1, 'owner', 'human', 'owner'),
                 (2, 'member', 'human', 'member');",
        )?;
        tx.execute(
            "INSERT INTO api_key (user_id, name, prefix, key_hash, scope, created)
             VALUES (2, 'ci', 'aur_abab', ?1, 'write', 1)",
            [hash],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    old.close().await;

    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::migrations::latest_version());
    assert!(
        store.open_report().backup.is_some(),
        "a backup before migrating"
    );
    let kind: KeyKind = store
        .read(|c| Ok(c.query_row("SELECT kind FROM api_key", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert_eq!(kind, KeyKind::User);
    let found = store
        .read(move |c| auth::authenticate_key(c, NOW, &key))
        .await
        .unwrap()
        .expect("the old key still works");
    assert_eq!(found.principal.user_id, 2);
    assert_eq!(found.worker, None);
    for table in [
        "workers",
        "worker_settings",
        "worker_tools",
        "pairing_codes",
    ] {
        let exists: bool = store
            .read(move |c| {
                Ok(c.query_row(
                    "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                    [table],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        assert!(exists, "{table}");
    }
    let (integrity, foreign): (String, i64) = store
        .read(|c| {
            let integrity = c.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
            let foreign = c
                .prepare("PRAGMA foreign_key_check")?
                .query_map([], |_| Ok(()))?
                .count();
            Ok((integrity, i64::try_from(foreign).unwrap()))
        })
        .await
        .unwrap();
    assert_eq!(integrity, "ok");
    assert_eq!(foreign, 0);
    checks_green(&store).await;
}

// ---- pairing and the key ----

#[tokio::test]
async fn pairing_makes_a_worker_its_user_a_worker_key_and_first_settings() {
    let (_dir, store) = world().await;
    let made = paired(&store, "OFFICE-PC").await;
    assert_eq!(made.worker.name, "OFFICE-PC");
    assert_eq!(made.worker.version, "0.1.0");
    assert_eq!(made.worker.paired_by, Some(1));
    assert_eq!(made.worker.last_address.as_deref(), Some("192.168.1.20"));
    assert!(made.key.starts_with(auth::KEY_PREFIX));
    assert!(made.key.starts_with(&made.worker.key_prefix));
    assert!(
        !format!("{made:?}").contains(&made.key),
        "Debug hides the key"
    );
    assert_eq!(made.settings.version, 1);
    assert_eq!(made.settings.settings, Settings::default());
    assert_eq!(made.settings.settings.lease_secs, DEFAULT_LEASE_SECS);
    assert_eq!(DEFAULT_LEASE_SECS, 300);

    let user = store
        .read(move |c| auth::get_user(c, made.worker.user_id))
        .await
        .unwrap();
    assert_eq!(user.role, Role::Agent);
    let key = made.key.clone();
    let found = store
        .read(move |c| auth::authenticate_key(c, NOW, &key))
        .await
        .unwrap()
        .expect("the worker key works");
    assert_eq!(found.worker, Some(made.worker.id));
    assert_eq!(found.principal.user_id, made.worker.user_id);
    let kind: KeyKind = store
        .read(|c| Ok(c.query_row("SELECT kind FROM api_key", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert_eq!(kind, KeyKind::Worker);

    // The worker's user is nobody a person hands keys to.
    let holders = store.read(auth::list_key_holders).await.unwrap();
    assert!(holders.iter().all(|u| u.id != made.worker.user_id));
    let user_id = made.worker.user_id;
    let err = store
        .write(move |tx| auth::create_key(tx, NOW, &owner(), user_id, "extra", Scope::Write))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Forbidden(_)));

    let events = worker_events(&store).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "worker.paired");
    assert_eq!(events[0].entity_id, made.worker.id);
    assert_eq!(events[0].payload["name"], "OFFICE-PC");
    assert!(!events[0].payload.to_string().contains(&made.key));
    checks_green(&store).await;
}

#[tokio::test]
async fn an_ordinary_key_never_speaks_for_a_worker() {
    let (_dir, store) = world().await;
    let key = store
        .write(|tx| auth::create_key(tx, NOW, &owner(), 2, "ci", Scope::Write))
        .await
        .unwrap();
    let found = store
        .read(move |c| auth::authenticate_key(c, NOW, &key.key))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(found.worker, None);
}

#[tokio::test]
async fn a_code_is_used_once_expires_and_is_owner_only() {
    let (_dir, store) = world().await;
    let err = store
        .write(|tx| workers::create_pairing_code(tx, NOW, &member()))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Forbidden(_)));

    let first = code(&store, NOW).await;
    assert_eq!(first.len(), 9);
    assert_eq!(&first[4..5], "-");
    // Typed in lower case and without the dash, it is the same code.
    let typed = first.replace('-', "").to_lowercase();
    pair_as(&store, typed, "A").await.unwrap();
    let again = pair_as(&store, first, "B").await.unwrap_err();
    assert!(matches!(rejection(again), Rejection::Unauthorized(_)));

    let late = code(&store, NOW - PAIRING_CODE_LIFETIME_MS).await;
    let err = pair_as(&store, late, "C").await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Unauthorized(_)));
    let err = pair_as(&store, "ABCD-EFGH".into(), "D").await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Unauthorized(_)));
    let err = pair_as(&store, "nonsense".into(), "E").await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Unauthorized(_)));

    let stored: String = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT code_hash FROM pairing_codes ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(stored.len(), 64, "only the hash is stored");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM workers").await, 1);
}

#[tokio::test]
async fn a_live_name_cannot_be_paired_twice_and_a_refused_pairing_keeps_the_code() {
    let (_dir, store) = world().await;
    paired(&store, "PC").await;
    let second = code(&store, NOW).await;
    let err = pair_as(&store, second.clone(), "pc").await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));
    // The refusal rolled back: the code can still be used.
    pair_as(&store, second, "LAPTOP").await.unwrap();
}

// ---- revoking ----

#[tokio::test]
async fn revoking_stops_the_key_frees_the_name_and_repeats_harmlessly() {
    let (_dir, store) = world().await;
    let made = paired(&store, "PC").await;
    let id = made.worker.id;
    let err = store
        .write(move |tx| workers::revoke(tx, NOW + 2, &member(), id))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Forbidden(_)));

    let revoked = store
        .write(move |tx| workers::revoke(tx, NOW + 2, &owner(), id))
        .await
        .unwrap();
    assert_eq!(revoked.revoked, Some(NOW + 2));
    let key = made.key.clone();
    let found = store
        .read(move |c| auth::authenticate_key(c, NOW + 3, &key))
        .await
        .unwrap();
    assert_eq!(found, None);
    let user = store
        .read(move |c| auth::get_user(c, made.worker.user_id))
        .await
        .unwrap();
    assert!(user.disabled);

    let again = store
        .write(move |tx| workers::revoke(tx, NOW + 4, &owner(), id))
        .await
        .unwrap();
    assert_eq!(again.revoked, Some(NOW + 2));
    let kinds: Vec<String> = worker_events(&store)
        .await
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(kinds, ["worker.paired", "worker.revoked"]);

    let err = save(&store, id, None, Settings::default())
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));
    // The name is free again.
    let next = paired(&store, "PC").await;
    assert_ne!(next.worker.id, id);
    checks_green(&store).await;
}

#[tokio::test]
async fn a_worker_key_whose_worker_row_is_revoked_finds_nothing_even_if_the_key_is_live() {
    let (_dir, store) = world().await;
    let made = paired(&store, "PC").await;
    let id = made.worker.id;
    store
        .write(move |tx| {
            tx.execute("UPDATE workers SET revoked = 1 WHERE id = ?1", [id])?;
            Ok(())
        })
        .await
        .unwrap();
    let key = made.key.clone();
    let found = store
        .read(move |c| auth::authenticate_key(c, NOW, &key))
        .await
        .unwrap();
    assert_eq!(found, None);
}

// ---- settings ----

fn edited() -> Settings {
    Settings {
        enabled: false,
        max_runs: 3,
        tool_runs: BTreeMap::from([("claude".into(), 2), ("codex".into(), 1)]),
        agents: Some(vec![]),
        projects: Some(vec!["OPS".into(), " TRK ".into(), "OPS".into()]),
        work_dir: Some("  D:\\aurora-work ".into()),
        tool_paths: BTreeMap::from([("claude".into(), "C:\\tools\\claude.cmd".into())]),
        custom_tools: vec![CustomTool {
            name: "cargo".into(),
            test_command: "cargo --version".into(),
        }],
        lease_secs: 600,
        clone_urls: BTreeMap::from([("TRK".into(), "git@github.com:me/aurora.git".into())]),
    }
}

#[tokio::test]
async fn each_change_is_a_new_version_with_its_event_and_a_repeat_changes_nothing() {
    let (_dir, store) = world().await;
    let made = paired(&store, "PC").await;
    let id = made.worker.id;

    let second = save(&store, id, Some(1), edited()).await.unwrap();
    assert_eq!(second.version, 2);
    assert_eq!(second.changed_by, Some(1));
    let s = &second.settings;
    assert_eq!(s.projects, Some(vec!["OPS".into(), "TRK".into()]));
    assert_eq!(s.work_dir.as_deref(), Some("D:\\aurora-work"));
    assert_eq!(s.agents, Some(vec![]));

    // The same settings again: no version, no event.
    let same = save(&store, id, Some(2), edited()).await.unwrap();
    assert_eq!(same.version, 2);
    let same = save(&store, id, Some(1), edited()).await.unwrap();
    assert_eq!(
        same.version, 2,
        "a stale repeat of a saved change is harmless"
    );

    // A different change from an editor that started at version 1 is refused.
    let mut other = edited();
    other.max_runs = 5;
    let err = save(&store, id, Some(1), other.clone()).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));
    let third = save(&store, id, None, other).await.unwrap();
    assert_eq!(third.version, 3);

    let history = store
        .read(move |c| workers::settings_history(c, id))
        .await
        .unwrap();
    let versions: Vec<i64> = history.iter().map(|v| v.version).collect();
    assert_eq!(versions, [3, 2, 1]);
    assert_eq!(history[2].settings, Settings::default());
    let current = store.read(move |c| workers::settings(c, id)).await.unwrap();
    assert_eq!(current, history[0]);

    let events = worker_events(&store).await;
    let changes: Vec<&Event> = events
        .iter()
        .filter(|e| e.kind == "worker.settings_changed")
        .collect();
    assert_eq!(changes.len(), 2);
    let first = &changes[0].payload;
    assert_eq!(first["version"], 2);
    assert_eq!(first["old"]["enabled"], true);
    assert_eq!(first["new"]["enabled"], false);
    assert_eq!(first["old"]["lease_secs"], 300);
    assert_eq!(first["new"]["lease_secs"], 600);
    let last = &changes[1].payload;
    assert_eq!(last["version"], 3);
    assert_eq!(last["old"], serde_json::json!({ "max_runs": 3 }));
    assert_eq!(last["new"], serde_json::json!({ "max_runs": 5 }));
    checks_green(&store).await;
}

#[tokio::test]
async fn bad_settings_are_refused_and_change_nothing() {
    let (_dir, store) = world().await;
    let id = paired(&store, "PC").await.worker.id;
    let agent = store
        .write(|tx| {
            agents::create_agent(
                tx,
                NOW,
                &owner(),
                NewAgent {
                    name: Some("builder".into()),
                    command: "claude".into(),
                    ..NewAgent::default()
                },
            )
        })
        .await
        .unwrap();
    let ok = Settings {
        agents: Some(vec![agent.id]),
        ..Settings::default()
    };
    assert_eq!(save(&store, id, None, ok).await.unwrap().version, 2);

    let cases: Vec<Settings> = vec![
        Settings {
            max_runs: 0,
            ..Settings::default()
        },
        Settings {
            max_runs: 99,
            ..Settings::default()
        },
        Settings {
            lease_secs: 5,
            ..Settings::default()
        },
        Settings {
            agents: Some(vec![9999]),
            ..Settings::default()
        },
        Settings {
            projects: Some(vec!["NOPE".into()]),
            ..Settings::default()
        },
        Settings {
            tool_runs: BTreeMap::from([("bad name".into(), 1)]),
            ..Settings::default()
        },
        Settings {
            tool_paths: BTreeMap::from([("claude".into(), "  ".into())]),
            ..Settings::default()
        },
        Settings {
            clone_urls: BTreeMap::from([(
                "TRK".into(),
                "https://me:token@github.com/me/aurora.git".into(),
            )]),
            ..Settings::default()
        },
        Settings {
            custom_tools: vec![
                CustomTool {
                    name: "x".into(),
                    test_command: "x --version".into(),
                },
                CustomTool {
                    name: "x".into(),
                    test_command: "x -V".into(),
                },
            ],
            ..Settings::default()
        },
    ];
    for case in cases {
        let err = save(&store, id, None, case.clone()).await.unwrap_err();
        assert!(
            matches!(rejection(err), Rejection::Invalid(_)),
            "{case:?} must be invalid"
        );
    }
    let err = store
        .write(move |tx| {
            workers::update_settings(tx, NOW, &member(), id, None, &Settings::default())
        })
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Forbidden(_)));
    assert_eq!(
        store
            .read(move |c| workers::settings(c, id))
            .await
            .unwrap()
            .version,
        2
    );
    assert_eq!(
        worker_events(&store)
            .await
            .iter()
            .filter(|e| e.kind == "worker.settings_changed")
            .count(),
        1
    );
}

#[tokio::test]
async fn stored_settings_with_missing_fields_read_as_defaults() {
    let parsed: Settings = serde_json::from_str(r#"{"max_runs": 2}"#).unwrap();
    assert_eq!(parsed.max_runs, 2);
    assert_eq!(parsed.lease_secs, DEFAULT_LEASE_SECS);
    assert!(parsed.enabled);
}

// ---- tools ----

#[tokio::test]
async fn reported_tools_replace_the_last_report() {
    let (_dir, store) = world().await;
    let id = paired(&store, "PC").await.worker.id;
    let tool = |name: &str, status| Tool {
        name: name.into(),
        version: "1.0".into(),
        path: format!("C:\\bin\\{name}.exe"),
        status,
        signed_in: SignedIn::Unknown,
    };
    let first = vec![
        tool("claude", ToolStatus::Ok),
        tool("codex", ToolStatus::Missing),
    ];
    store
        .write(move |tx| workers::record_tools(tx, NOW, id, &first))
        .await
        .unwrap();
    let second = vec![tool("git", ToolStatus::Broken)];
    store
        .write(move |tx| workers::record_tools(tx, NOW + 1, id, &second))
        .await
        .unwrap();
    let listed = store
        .read(move |c| workers::list_tools(c, id))
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].0.name, "git");
    assert_eq!(listed[0].0.status, ToolStatus::Broken);
    assert_eq!(listed[0].1, NOW + 1);
    let twice = vec![tool("git", ToolStatus::Ok), tool("git", ToolStatus::Ok)];
    let err = store
        .write(move |tx| workers::record_tools(tx, NOW + 2, id, &twice))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Invalid(_)));
}

// ---- request ids ----

#[tokio::test]
async fn a_repeated_request_id_applies_a_pairing_and_a_settings_change_once() {
    let (_dir, store) = world().await;
    let pairing = code(&store, NOW).await;
    let pair_once = |store: Store, code: String| async move {
        store
            .write(move |tx| {
                let key = RequestKey::new(0, "pair-request-1", &[code.as_bytes()])?;
                request_log::run(tx, Some(&key), NOW + 1, DEFAULT_RETENTION, || {
                    let made = workers::pair(
                        tx,
                        NOW + 1,
                        &PairRequest {
                            code: &code,
                            name: "PC",
                            version: "1",
                            address: None,
                        },
                    )?;
                    Ok(Reply::new(201, made.worker.id.to_string()))
                })
            })
            .await
            .unwrap()
    };
    let first = pair_once(store.clone(), pairing.clone()).await;
    let Run::Fresh(reply) = first else {
        panic!("the first request runs");
    };
    let second = pair_once(store.clone(), pairing).await;
    let Run::Replayed(replayed) = second else {
        panic!("the repeat is replayed");
    };
    assert_eq!(replayed.body.as_deref(), Some(reply.body.as_str()));
    assert_eq!(count(&store, "SELECT COUNT(*) FROM workers").await, 1);

    let id: i64 = reply.body.parse().unwrap();
    let save_once = |store: Store| async move {
        store
            .write(move |tx| {
                let key = RequestKey::new(1, "settings-request-1", &[b"edited"])?;
                request_log::run(tx, Some(&key), NOW + 2, DEFAULT_RETENTION, || {
                    let saved =
                        workers::update_settings(tx, NOW + 2, &owner(), id, Some(1), &edited())?;
                    Ok(Reply::new(200, saved.version.to_string()))
                })
            })
            .await
            .unwrap()
    };
    assert!(matches!(save_once(store.clone()).await, Run::Fresh(_)));
    assert!(matches!(save_once(store.clone()).await, Run::Replayed(_)));
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM worker_settings").await,
        2
    );
    let kinds: Vec<String> = worker_events(&store)
        .await
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(kinds, ["worker.paired", "worker.settings_changed"]);
}

// ---- a kill between the change and the commit ----

const KILL_DB: &str = "AURORA_WORKER_KILL_DB";
const KILL_CODE: &str = "AURORA_WORKER_KILL_CODE";
const KILL_STEP: &str = "AURORA_WORKER_KILL_STEP";
const KILL_HELPER: &str = "tests_workers::kill_helper_aborts_mid_worker_change";

/// Runs only as the child of the crash tests below.
#[tokio::test]
async fn kill_helper_aborts_mid_worker_change() {
    let Ok(path) = std::env::var(KILL_DB) else {
        return;
    };
    let step = std::env::var(KILL_STEP).unwrap_or_default();
    let store = Store::open(path).unwrap();
    let _ = match step.as_str() {
        "pair" => {
            let code = std::env::var(KILL_CODE).unwrap();
            pair_as(&store, code, "PC").await.map(|_| ())
        }
        "settings" => save(&store, 1, Some(1), edited()).await.map(|_| ()),
        "revoke" => store
            .write(|tx| workers::revoke(tx, NOW + 9, &owner(), 1))
            .await
            .map(|_| ()),
        _ => return,
    };
    // Reaching this line means the failpoint did not fire.
}

fn kill_child(path: &std::path::Path, step: &str, code: &str) {
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([KILL_HELPER, "--exact", "--test-threads=1", "--nocapture"])
        .env(KILL_DB, path)
        .env(KILL_STEP, step)
        .env(KILL_CODE, code)
        .env("AURORA_TEST_FAILPOINT", "worker_mid_change")
        .status()
        .unwrap();
    assert!(!status.success(), "child must die abnormally, got {status}");
}

#[tokio::test]
async fn a_kill_mid_pairing_leaves_nothing_and_the_code_still_works_once() {
    let (dir, store) = world().await;
    let pairing = code(&store, NOW).await;
    let users_before = count(&store, "SELECT COUNT(*) FROM user").await;
    let keys_before = count(&store, "SELECT COUNT(*) FROM api_key").await;
    store.close().await;
    let path = dir.path().join("test.db");

    kill_child(&path, "pair", &pairing);

    let store = Store::open(&path).unwrap();
    assert_eq!(count(&store, "SELECT COUNT(*) FROM workers").await, 0);
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM worker_settings").await,
        0
    );
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM user").await,
        users_before
    );
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM api_key").await,
        keys_before
    );
    assert!(worker_events(&store).await.is_empty());
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM pairing_codes WHERE used IS NULL"
        )
        .await,
        1
    );
    pair_as(&store, pairing.clone(), "PC").await.unwrap();
    assert!(pair_as(&store, pairing, "PC").await.is_err());
    assert_eq!(worker_events(&store).await.len(), 1);
    checks_green(&store).await;
}

#[tokio::test]
async fn a_kill_mid_settings_change_or_revocation_keeps_the_worker_as_it_was() {
    let (dir, store) = world().await;
    let made = paired(&store, "PC").await;
    assert_eq!(made.worker.id, 1);
    store.close().await;
    let path = dir.path().join("test.db");

    kill_child(&path, "settings", "");
    let store = Store::open(&path).unwrap();
    let current = store.read(|c| workers::settings(c, 1)).await.unwrap();
    assert_eq!(current.version, 1);
    assert_eq!(current.settings, Settings::default());
    assert_eq!(worker_events(&store).await.len(), 1);
    assert_eq!(save(&store, 1, Some(1), edited()).await.unwrap().version, 2);
    store.close().await;

    kill_child(&path, "revoke", "");
    let store = Store::open(&path).unwrap();
    let worker = store.read(|c| workers::get_worker(c, 1)).await.unwrap();
    assert_eq!(worker.revoked, None);
    let key = made.key.clone();
    assert!(
        store
            .read(move |c| auth::authenticate_key(c, NOW, &key))
            .await
            .unwrap()
            .is_some(),
        "the key still works"
    );
    let kinds: Vec<String> = worker_events(&store)
        .await
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(kinds, ["worker.paired", "worker.settings_changed"]);
    checks_green(&store).await;
}
