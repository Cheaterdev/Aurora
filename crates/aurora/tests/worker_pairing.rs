//! Pairing a worker over HTTP against the real binary: wrong, expired and used
//! codes, a repeated request id, the key's reach, revoking and the limit on
//! wrong codes.

use std::time::Duration;

use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::workers;
use serde_json::{Value, json};

use crate::common;
use common::harness::{Server, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);
const PAIR: &str = "/api/v1/worker/pair";

/// A code made eleven minutes ago, straight through the store.
fn expired_code(db: &std::path::Path) -> String {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let store = aurora_store::Store::open(db).expect("open");
        let owner = Principal {
            user_id: 1,
            role: Role::Owner,
            scope: Scope::Write,
        };
        let made_at = aurora_store::now_millis() - workers::PAIRING_CODE_LIFETIME_MS - 60_000;
        let code = store
            .write(move |tx| Ok(workers::create_pairing_code(tx, made_at, &owner)?.code))
            .await
            .expect("a code");
        store.close().await;
        code
    })
}

fn new_code(addr: &str, owner: &str) -> String {
    let reply = request(
        addr,
        owner,
        "POST",
        "/api/v1/workers/pairing-codes",
        None,
        None,
    )
    .expect("answered");
    assert_eq!(reply.status, 201, "{}", reply.body);
    assert!(reply.headers.contains("cache-control: no-store"));
    reply.json()["code"].as_str().expect("a code").to_string()
}

fn pair(addr: &str, code: &str, name: &str, id: Option<&str>) -> common::harness::Resp {
    let body = json!({"code": code, "name": name, "version": "0.1.0"});
    request(addr, "", "POST", PAIR, Some(&body), id).expect("answered")
}

#[test]
fn pairing_over_http() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let expired = expired_code(&db);
    let mut server = Server::spawn(&db, None);
    server.wait_ready(READY).expect("ready");
    let addr = server.addr.clone();

    // Wrong and expired codes get the same answer.
    for code in ["ABCD-EFGH", "not a code", expired.as_str()] {
        let reply = pair(&addr, code, "OFFICE-PC", None);
        assert_eq!(reply.status, 401, "{code}: {}", reply.body);
        assert!(
            reply.body.contains("unknown, used or expired"),
            "{}",
            reply.body
        );
    }
    assert_eq!(count(&db, "SELECT COUNT(*) FROM workers"), 0);

    // A good code pairs once; the key is in the answer and not stored.
    let code = new_code(&addr, &owner);
    let first = pair(&addr, &code, "OFFICE-PC", Some("pair-request-0001"));
    assert_eq!(first.status, 201, "{}", first.body);
    assert!(first.headers.contains("cache-control: no-store"));
    let made = first.json();
    let key = made["key"].as_str().expect("a key").to_string();
    assert!(key.starts_with("aur_"), "{made}");
    assert_eq!(made["worker"]["name"], "OFFICE-PC");
    assert_eq!(made["worker"]["last_address"], "127.0.0.1");
    assert_eq!(made["settings"]["version"], 1);

    // The same request id again: the same answer without the key, nothing new.
    let again = pair(&addr, &code, "OFFICE-PC", Some("pair-request-0001"));
    assert_eq!(again.status, 201, "{}", again.body);
    assert!(again.replayed(), "{}", again.headers);
    let replay = again.json();
    assert_eq!(replay["key"], Value::Null);
    assert_eq!(replay["key_replayed"], true);
    assert_eq!(replay["worker"]["id"], made["worker"]["id"]);
    assert!(!again.body.contains(&key));
    assert_eq!(count(&db, "SELECT COUNT(*) FROM workers"), 1);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'worker.paired'"
        ),
        1
    );
    let leaked = count(
        &db,
        "SELECT COUNT(*) FROM request_log WHERE response_body LIKE '%aur\\_%' ESCAPE '\\'",
    );
    assert_eq!(leaked, 0, "the key is not kept for replays");

    // The same id with another body is another request, refused as such.
    let other = pair(&addr, &code, "OTHER-PC", Some("pair-request-0001"));
    assert_eq!(other.status, 422, "{}", other.body);

    // A used code, sent without an id or with a new one, is refused.
    let reused = pair(&addr, &code, "SECOND-PC", Some("pair-request-0002"));
    assert_eq!(reused.status, 401, "{}", reused.body);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM workers"), 1);

    // The worker key reaches nothing outside `/worker/...`, the owner's
    // worker routes included.
    for (method, path) in [
        ("GET", "/api/v1/projects"),
        ("GET", "/api/v1/workers"),
        ("POST", "/api/v1/workers/pairing-codes"),
        ("GET", "/api/v1/auth/me"),
    ] {
        let reply = request(&addr, &key, method, path, None, None).expect("answered");
        assert_eq!(reply.status, 403, "{method} {path}: {}", reply.body);
    }

    // The owner sees the worker and revokes it; the key stops working.
    let list = request(&addr, &owner, "GET", "/api/v1/workers", None, None).expect("answered");
    assert_eq!(list.status, 200, "{}", list.body);
    let id = list.json()[0]["id"].as_i64().expect("an id");
    let revoked = request(
        &addr,
        &owner,
        "POST",
        &format!("/api/v1/workers/{id}/revoke"),
        None,
        None,
    )
    .expect("answered");
    assert_eq!(revoked.status, 204, "{}", revoked.body);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM workers WHERE revoked IS NOT NULL"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'worker.revoked'"
        ),
        1
    );
    let after = request(&addr, &key, "GET", "/api/v1/projects", None, None).expect("answered");
    assert_eq!(after.status, 401, "{}", after.body);

    // Wrong codes are limited per address like failed sign-ins: the earlier
    // wrong tries count too, so the limit is reached within a few more.
    let mut last = 0;
    for _ in 0..6 {
        last = pair(&addr, "ZZZZ-ZZZZ", "GUESS-PC", None).status;
        if last == 429 {
            break;
        }
    }
    assert_eq!(last, 429, "wrong codes are throttled");
    // Even a good code waits until the limit has passed.
    let code = new_code(&addr, &owner);
    assert_eq!(pair(&addr, &code, "LATE-PC", None).status, 429);
    server.kill();
}
