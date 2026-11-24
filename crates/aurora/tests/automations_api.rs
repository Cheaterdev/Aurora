//! Automations against the real binary: the routes and their permissions, a
//! rule firing end to end, and a kill in the middle of a firing.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod common;
use common::harness::{Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);

fn start(db: &Path, failpoint: Option<&str>) -> Server {
    let mut server = Server::spawn(db, failpoint);
    server.wait_ready(READY).expect("ready");
    server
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

/// A project TRK with one issue in a started column; returns (issue number's
/// started column, completed column).
fn board(addr: &str, owner: &str) -> (i64, i64) {
    ok(
        addr,
        owner,
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "TRK", "name": "Tracker"})),
    );
    ok(
        addr,
        owner,
        "POST",
        "/api/v1/projects/TRK/issue-types",
        Some(json!({"name": "Task"})),
    );
    let columns = ok(addr, owner, "GET", "/api/v1/projects/TRK/columns", None);
    let find = |state: &str| {
        columns
            .as_array()
            .and_then(|list| list.iter().find(|c| c["state_type"] == state))
            .and_then(|c| c["id"].as_i64())
            .expect("a column of that kind")
    };
    let (started, done) = (find("started"), find("completed"));
    ok(
        addr,
        owner,
        "POST",
        "/api/v1/projects/TRK/issues",
        Some(json!({"title": "one", "column_id": started})),
    );
    (started, done)
}

fn done_rule(done: i64) -> Value {
    json!({
        "name": "done-note",
        "trigger": {"event": "issue.moved"},
        "condition": {"field": "to_column_id", "op": "eq", "value": done},
        "actions": [{"kind": "comment", "text": "{issue} finished"}],
    })
}

fn wait_for(db: &Path, sql: &str, want: i64) {
    let until = Instant::now() + Duration::from_secs(30);
    while Instant::now() < until {
        if count(db, sql) == want {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("{sql} never reached {want}, it is {}", count(db, sql));
}

#[test]
fn a_rule_fires_end_to_end_and_the_routes_keep_their_permissions() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let server = start(&db, None);
    let addr = server.addr.clone();
    let (started, done) = board(&addr, &owner);

    // Registering, reading and the validation message.
    let (status, bad) = call(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/TRK/automations",
        Some(json!({"name": "x", "trigger": {"event": "nope"}, "actions": []})),
    );
    assert_eq!(status, 422, "{bad}");
    let rule = ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/TRK/automations",
        Some(done_rule(done)),
    );
    let id = rule["id"].as_i64().expect("id");
    assert_eq!(rule["enabled"], true);
    let listed = ok(
        &addr,
        &owner,
        "GET",
        "/api/v1/projects/TRK/automations",
        None,
    );
    assert_eq!(listed.as_array().map(Vec::len), Some(1));
    let (missing, _) = call(
        &addr,
        &owner,
        "GET",
        "/api/v1/projects/TRK/automations/999",
        None,
    );
    assert_eq!(missing, 404);

    // The rule fires on a move to the completed column.
    ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/TRK/issues/1/move",
        Some(json!({"column_id": done})),
    );
    wait_for(
        &db,
        "SELECT COUNT(*) FROM automation_firing WHERE outcome = 'fired'",
        1,
    );
    let comments = ok(
        &addr,
        &owner,
        "GET",
        "/api/v1/projects/TRK/issues/1/comments",
        None,
    );
    let bodies: Vec<&str> = comments
        .as_array()
        .expect("a list")
        .iter()
        .filter_map(|c| c["body"].as_str())
        .collect();
    assert_eq!(bodies, ["TRK-1 finished"]);
    let log = ok(
        &addr,
        &owner,
        "GET",
        &format!("/api/v1/projects/TRK/automation-firings?rule={id}"),
        None,
    );
    assert_eq!(log[0]["outcome"], "fired");
    assert_eq!(log[0]["rule_name"], "done-note");

    // Off: a later move does nothing.
    ok(
        &addr,
        &owner,
        "POST",
        &format!("/api/v1/projects/TRK/automations/{id}/disable"),
        None,
    );
    ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/TRK/issues/1/move",
        Some(json!({"column_id": started})),
    );
    ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/TRK/issues/1/move",
        Some(json!({"column_id": done})),
    );
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(count(&db, "SELECT COUNT(*) FROM automation_firing"), 1);

    // An agent may not manage rules, even in its own project.
    let made = ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/agents",
        Some(json!({"name": "bot", "command": "echo", "projects": ["TRK"], "create_key": true})),
    );
    let bot = made["key"].as_str().expect("key").to_string();
    let (status, body) = call(
        &addr,
        &bot,
        "POST",
        "/api/v1/projects/TRK/automations",
        Some(done_rule(done)),
    );
    assert_eq!(status, 403, "{body}");

    // An extension needs the permission, and the 403 names it.
    let ext = |name: &str, permissions: &[&str]| -> String {
        let made = ok(
            &addr,
            &owner,
            "POST",
            "/api/v1/extensions",
            Some(json!({"name": name, "version": "1.0.0", "api_version": 1,
                        "permissions": permissions})),
        );
        made["key"].as_str().expect("key").to_string()
    };
    let without = ext("no-rules", &["issues.read"]);
    let (status, body) = call(
        &addr,
        &without,
        "GET",
        "/api/v1/projects/TRK/automations",
        None,
    );
    assert_eq!(status, 403);
    assert!(body.to_string().contains("automations.manage"), "{body}");
    let with = ext("rules", &["automations.manage"]);
    let (status, _) = call(
        &addr,
        &with,
        "GET",
        "/api/v1/projects/TRK/automations",
        None,
    );
    assert_eq!(status, 200);
    let (status, body) = call(
        &addr,
        &with,
        "PATCH",
        &format!("/api/v1/projects/TRK/automations/{id}"),
        Some(json!({"name": "renamed by extension"})),
    );
    assert_eq!(status, 200, "{body}");

    // Delete: the log stays.
    let (status, _) = call(
        &addr,
        &owner,
        "DELETE",
        &format!("/api/v1/projects/TRK/automations/{id}"),
        None,
    );
    assert_eq!(status, 204);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM automation_firing"), 1);
    drop(server);
    assert_checks_green(&db, "after the run");
}

#[test]
fn killing_the_server_in_the_middle_of_a_firing_fires_the_rule_once_after_the_restart() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = start(&db, Some("automation_mid_fire"));
    let addr = server.addr.clone();
    let (_, done) = board(&addr, &owner);
    ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/TRK/automations",
        Some(done_rule(done)),
    );
    // The move commits; the consumer dies while it fires, before its commit.
    ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/TRK/issues/1/move",
        Some(json!({"column_id": done})),
    );
    assert!(
        server.wait_exit(Duration::from_secs(30)).is_some(),
        "the server is gone"
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM automation_firing"), 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM comment"), 0);
    assert_checks_green(&db, "after the kill");

    let again = start(&db, None);
    wait_for(&db, "SELECT COUNT(*) FROM automation_firing", 1);
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(count(&db, "SELECT COUNT(*) FROM automation_firing"), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM comment"), 1);
    drop(again);
    assert_checks_green(&db, "after the restart");
}
