//! A crash while a completion check runs leaves nothing half applied: the card
//! stays in its column, no comment and no event were written, and the agent can
//! repeat the move on the restarted server. Real binary, real kill.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use crate::common;
use common::harness::{Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);

fn fake_agent() -> String {
    let name = format!("fake_agent{}", std::env::consts::EXE_SUFFIX);
    let path = PathBuf::from(common::harness::BIN)
        .parent()
        .expect("a folder")
        .join("examples")
        .join(name);
    assert!(
        path.exists(),
        "build the examples first: {}",
        path.display()
    );
    path.display().to_string()
}

fn call(addr: &str, key: &str, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let reply = request(addr, key, method, path, body.as_ref(), None).expect("answered");
    let json = serde_json::from_str(reply.body.trim()).unwrap_or(Value::Null);
    (reply.status, json)
}

fn ok(addr: &str, key: &str, method: &str, path: &str, body: Option<Value>) -> Value {
    let (status, json) = call(addr, key, method, path, body);
    assert!(
        (200..300).contains(&status),
        "{method} {path}: {status} {json}"
    );
    json
}

fn column(addr: &str, key: &str, state: &str) -> i64 {
    ok(addr, key, "GET", "/api/v1/projects/AA/columns", None)
        .as_array()
        .and_then(|list| list.iter().find(|c| c["state_type"] == state))
        .and_then(|c| c["id"].as_i64())
        .expect("a column of that kind")
}

fn start(db: &std::path::Path) -> Server {
    let mut server = Server::spawn(db, None);
    server.wait_ready(READY).expect("ready");
    server
}

#[test]
fn killing_the_server_during_a_check_writes_nothing_and_the_move_can_be_repeated() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = start(&db);
    let addr = server.addr.clone();

    ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "AA", "name": "A"})),
    );
    ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/AA/issue-types",
        Some(json!({"name": "Task"})),
    );
    let started = column(&addr, &owner, "started");
    let done = column(&addr, &owner, "completed");
    ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/AA/issues",
        Some(json!({"title": "one", "column_id": started})),
    );
    let user = ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/users",
        Some(json!({"name": "bot"})),
    );
    let key = ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/keys",
        Some(json!({"name": "bot", "scope": "write", "user_id": user["id"]})),
    );
    let agent = key["key"].as_str().expect("key").to_string();
    // Long enough to be killed mid-way, short enough to end by itself if a
    // platform leaves it behind.
    ok(
        &addr,
        &owner,
        "PATCH",
        "/api/v1/projects/AA/completion-policy",
        Some(json!({"require_check": true, "check_command": [fake_agent(), "--sleep", "8"]})),
    );

    let pending = {
        let (addr, agent) = (addr.clone(), agent.clone());
        std::thread::spawn(move || {
            request(
                &addr,
                &agent,
                "POST",
                "/api/v1/projects/AA/issues/1/move",
                Some(&json!({"column_id": done})),
                Some("crash-during-check-1"),
            )
        })
    };
    std::thread::sleep(Duration::from_secs(2));
    server.kill();
    assert!(
        pending.join().expect("the request thread").is_err(),
        "the request should have lost its connection"
    );

    assert_eq!(
        count(&db, "SELECT column_id FROM issue WHERE number = 1"),
        started
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM comment"), 0);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind IN ('issue.moved', 'issue.completion_refused')"
        ),
        0
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM request_log WHERE request_id = 'crash-during-check-1'"
        ),
        0
    );
    assert_checks_green(&db, "after the kill");

    // The restarted server takes the same request again and, the check now
    // passing, moves the card.
    let mut again = start(&db);
    let addr = again.addr.clone();
    ok(
        &addr,
        &owner,
        "PATCH",
        "/api/v1/projects/AA/completion-policy",
        Some(json!({"check_command": [fake_agent(), "--exit", "0"]})),
    );
    let reply = request(
        &addr,
        &agent,
        "POST",
        "/api/v1/projects/AA/issues/1/move",
        Some(&json!({"column_id": done})),
        Some("crash-during-check-1"),
    )
    .expect("answered");
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(
        count(&db, "SELECT column_id FROM issue WHERE number = 1"),
        done
    );
    again.kill();
    assert_checks_green(&db, "after the repeat");
}
