//! The removal gate through the real server: the held move, permissions,
//! repeated requests, and a kill in the middle of carrying out an option.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::common;
use common::harness::{Resp, Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);
const REMOVAL: &str = "/api/v1/projects/AA/issues/2/removal";

fn start(db: &Path, failpoint: Option<&str>) -> Server {
    let mut server = Server::spawn(db, failpoint);
    server.wait_ready(READY).expect("ready");
    server
}

fn send(addr: &str, key: &str, path: &str, body: &Value, id: &str) -> Resp {
    request(addr, key, "POST", path, Some(body), Some(id)).expect("answered")
}

fn ok(addr: &str, key: &str, method: &str, path: &str, body: Value) -> Value {
    let reply = request(addr, key, method, path, Some(&body), None).expect("answered");
    assert!(
        reply.is_success(),
        "{method} {path}: {} {}",
        reply.status,
        reply.body
    );
    reply.json()
}

fn events(db: &Path, kind: &str) -> i64 {
    count(
        db,
        &format!("SELECT COUNT(*) FROM event WHERE kind = '{kind}'"),
    )
}

#[test]
fn a_kill_in_the_middle_of_an_option_leaves_nothing_half_done() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = start(&db, None);
    let addr = server.addr.clone();
    let post = |path: &str, body: Value| ok(&addr, &owner, "POST", path, body);
    post("/api/v1/projects", json!({"key": "AA", "name": "A"}));
    post("/api/v1/projects/AA/issue-types", json!({"name": "Task"}));
    for title in ["first", "second", "third"] {
        post("/api/v1/projects/AA/issues", json!({"title": title}));
    }
    for (from, to) in [(1, 2), (2, 3)] {
        post(
            &format!("/api/v1/projects/AA/issues/{from}/links"),
            json!({"kind": "blocks", "to": to}),
        );
    }
    let user = post("/api/v1/users", json!({"name": "bot"}));
    let key = post(
        "/api/v1/keys",
        json!({"name": "bot", "scope": "write", "user_id": user["id"]}),
    );
    let agent = key["key"].as_str().expect("key").to_string();
    ok(
        &addr,
        &owner,
        "PATCH",
        "/api/v1/projects/AA/intake",
        json!({"review_removals": true}),
    );
    let canceled = count(
        &db,
        "SELECT id FROM \"column\" WHERE state_type = 'canceled'",
    );
    let column = count(&db, "SELECT column_id FROM issue WHERE number = 2");

    // The gate holds an agent's move, once however often it is repeated.
    let moving = json!({"column_id": canceled});
    for _ in 0..2 {
        let held = send(
            &addr,
            &agent,
            "/api/v1/projects/AA/issues/2/move",
            &moving,
            "held-move-1",
        );
        assert_eq!(held.status, 200, "{}", held.body);
    }
    assert_eq!(events(&db, "issue.removal_requested"), 1);
    assert_eq!(events(&db, "issue.moved"), 0);

    // Archiving is held too, over MCP and over the API.
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": "archive_issue", "arguments": {"issue": "AA-3"}}});
    let reply = ok(&addr, &agent, "POST", "/mcp", call);
    assert_ne!(reply["result"]["isError"], json!(true), "{reply}");
    post("/api/v1/projects/AA/issues/3/archive", json!({}));
    assert_eq!(events(&db, "issue.removal_requested"), 2);
    assert_eq!(events(&db, "issue.archived"), 0);

    let options = json!({"options": [{"kind": "cancel_reconnect"}]});
    assert_eq!(
        send(&addr, &agent, REMOVAL, &options, "agent-options").status,
        403
    );
    post(REMOVAL, options);
    let choose = json!({"choose": 1});
    assert_eq!(
        send(&addr, &agent, REMOVAL, &choose, "agent-choose").status,
        403
    );
    server.kill();
    let links = "SELECT COUNT(*) FROM issue_link";
    let before = count(&db, links);
    let removed = events(&db, "link.removed");

    // The choice is the first write this server is asked for.
    let mut dying = start(&db, Some("before_commit"));
    let lost = request(
        &dying.addr,
        &owner,
        "POST",
        REMOVAL,
        Some(&choose),
        Some("killed-choice-1"),
    );
    assert!(lost.is_err(), "the request should have lost its connection");
    assert!(
        dying.wait_exit(READY).is_some(),
        "the server should be gone"
    );
    assert_eq!(count(&db, links), before);
    assert_eq!(events(&db, "link.removed"), removed);
    assert_eq!(events(&db, "issue.removal_decided"), 0);
    assert_eq!(
        count(&db, "SELECT column_id FROM issue WHERE number = 2"),
        column
    );
    assert_checks_green(&db, "after the kill");

    let mut again = start(&db, None);
    for _ in 0..2 {
        let reply = send(&again.addr, &owner, REMOVAL, &choose, "killed-choice-1");
        assert_eq!(reply.status, 200, "{}", reply.body);
    }
    assert_eq!(
        count(&db, "SELECT column_id FROM issue WHERE number = 2"),
        canceled
    );
    assert_eq!(events(&db, "issue.removal_decided"), 1);
    assert_eq!(events(&db, "issue.moved"), 1);
    again.kill();
    assert_checks_green(&db, "after the repeat");
}
