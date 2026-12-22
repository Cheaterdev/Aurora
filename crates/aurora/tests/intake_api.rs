//! The intake gate through the real server: permissions, repeated requests,
//! the pages, and a kill in the middle of a move.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::common;
use common::harness::{Resp, Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);
const MOVE: &str = "/api/v1/projects/AA/issues/1/move";

fn start(db: &Path, failpoint: Option<&str>) -> Server {
    let mut server = Server::spawn(db, failpoint);
    server.wait_ready(READY).expect("ready");
    server
}

fn send(
    addr: &str,
    key: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
    id: Option<&str>,
) -> Resp {
    request(addr, key, method, path, body.as_ref(), id).expect("answered")
}

fn ok(addr: &str, key: &str, method: &str, path: &str, body: Option<Value>) -> Value {
    let reply = send(addr, key, method, path, body, None);
    assert!(
        reply.is_success(),
        "{method} {path}: {} {}",
        reply.status,
        reply.body
    );
    reply.json()
}

/// Project AA with the gate on and one card, which waits in the wanted column.
/// Returns the owner's key, an agent's key and the unstarted column.
fn gated(db: &Path) -> (Server, String, String, i64) {
    let owner = bootstrap(db);
    let server = start(db, None);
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
    ok(
        &addr,
        &owner,
        "PATCH",
        "/api/v1/projects/AA/intake",
        Some(json!({"enabled": true})),
    );
    ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/AA/issues",
        Some(json!({"title": "raw words", "description": "as typed"})),
    );
    let columns = ok(&addr, &owner, "GET", "/api/v1/projects/AA/columns", None);
    let todo = columns
        .as_array()
        .and_then(|list| list.iter().find(|c| c["state_type"] == "unstarted"))
        .and_then(|c| c["id"].as_i64())
        .expect("an unstarted column");
    (server, owner, agent, todo)
}

fn events(db: &Path, kind: &str) -> i64 {
    count(
        db,
        &format!("SELECT COUNT(*) FROM event WHERE kind = '{kind}'"),
    )
}

#[test]
fn permissions_refusals_and_repeats() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let (mut server, owner, agent, todo) = gated(&db);
    let addr = server.addr.clone();

    let reply = send(
        &addr,
        &agent,
        "PATCH",
        "/api/v1/projects/AA/intake",
        Some(json!({"enabled": false})),
        None,
    );
    assert_eq!(reply.status, 403, "{}", reply.body);

    let body = json!({"column_id": todo, "skip_reason": "let me"});
    for _ in 0..2 {
        let reply = send(
            &addr,
            &agent,
            "POST",
            MOVE,
            Some(body.clone()),
            Some("agent-move-1"),
        );
        assert_eq!(reply.status, 409, "{}", reply.body);
        assert!(
            reply.body.contains("failing checks: goal"),
            "{}",
            reply.body
        );
        assert!(
            reply.body.contains("Only a person may skip"),
            "{}",
            reply.body
        );
    }
    assert_eq!(events(&db, "issue.readiness_refused"), 1);

    let body = json!({"column_id": todo, "skip_reason": "urgent"});
    for _ in 0..2 {
        let reply = send(
            &addr,
            &owner,
            "POST",
            MOVE,
            Some(body.clone()),
            Some("owner-skip-1"),
        );
        assert_eq!(reply.status, 200, "{}", reply.body);
    }
    assert_eq!(events(&db, "issue.readiness_skipped"), 1);
    assert_eq!(events(&db, "issue.moved"), 1);

    ok(
        &addr,
        &owner,
        "PATCH",
        "/api/v1/projects/AA/issues/1",
        Some(json!({"description": "refined words"})),
    );
    let card = ok(&addr, &owner, "GET", "/api/v1/projects/AA/issues/1", None);
    assert_eq!(card["original"]["description"], "as typed");
    assert_eq!(card["description"], "refined words");

    let page = send(&addr, &owner, "GET", "/p/AA/1", None, None);
    assert_eq!(page.status, 200, "{}", page.body);
    for part in [
        "Original and refined text",
        "as typed",
        "<del>- as typed",
        "<ins>+ refined words",
    ] {
        assert!(page.body.contains(part), "{part:?} is not on the page");
    }

    ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/AA/issues",
        Some(json!({"title": "second"})),
    );
    let board = send(&addr, &owner, "GET", "/p/AA", None, None);
    assert!(board.body.contains("Waiting for triage"), "{}", board.body);
    server.kill();
    assert_checks_green(&db, "after the repeats");
}

#[test]
fn a_kill_in_the_middle_of_a_move_leaves_nothing_half_done() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let (mut server, owner, _agent, todo) = gated(&db);
    server.kill();
    let wanted = count(&db, "SELECT column_id FROM issue WHERE number = 1");
    let body = json!({"column_id": todo, "skip_reason": "urgent"});

    // The move is the first write this server is asked for.
    let mut dying = start(&db, Some("before_commit"));
    let lost = request(
        &dying.addr,
        &owner,
        "POST",
        MOVE,
        Some(&body),
        Some("killed-move-1"),
    );
    assert!(lost.is_err(), "the request should have lost its connection");
    assert!(
        dying.wait_exit(READY).is_some(),
        "the server should be gone"
    );

    assert_eq!(
        count(&db, "SELECT column_id FROM issue WHERE number = 1"),
        wanted
    );
    assert_eq!(events(&db, "issue.moved"), 0);
    assert_eq!(events(&db, "issue.readiness_skipped"), 0);
    assert_checks_green(&db, "after the kill");

    let mut again = start(&db, None);
    for _ in 0..2 {
        let reply = send(
            &again.addr,
            &owner,
            "POST",
            MOVE,
            Some(body.clone()),
            Some("killed-move-1"),
        );
        assert_eq!(reply.status, 200, "{}", reply.body);
    }
    assert_eq!(
        count(&db, "SELECT column_id FROM issue WHERE number = 1"),
        todo
    );
    assert_eq!(events(&db, "issue.moved"), 1);
    assert_eq!(events(&db, "issue.readiness_skipped"), 1);
    again.kill();
    assert_checks_green(&db, "after the repeat");
}
