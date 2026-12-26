//! Cycles over HTTP and MCP: who may write, repeated request ids, and a kill
//! in the middle of a state change. Real binary.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::common;
use common::harness::{Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);
const STATE: &str = "/api/v1/projects/AA/cycles/1/state";

fn start(db: &Path, failpoint: Option<&str>) -> Server {
    let mut server = Server::spawn(db, failpoint);
    server.wait_ready(READY).expect("ready");
    server
}

fn call(
    addr: &str,
    key: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
    id: Option<&str>,
) -> (u16, Value) {
    let reply = request(addr, key, method, path, body.as_ref(), id).expect("answered");
    let json = serde_json::from_str(reply.body.trim()).unwrap_or(Value::Null);
    (reply.status, json)
}

fn ok(addr: &str, key: &str, method: &str, path: &str, body: Option<Value>) -> Value {
    let (status, json) = call(addr, key, method, path, body, None);
    assert!(
        (200..300).contains(&status),
        "{method} {path}: {status} {json}"
    );
    json
}

fn tool(addr: &str, key: &str, name: &str, arguments: Value) -> Value {
    let message = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                         "params": {"name": name, "arguments": arguments}});
    ok(addr, key, "POST", "/mcp", Some(message))
}

#[test]
fn only_the_owner_writes_and_a_repeated_request_id_applies_once() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let server = start(&db, None);
    let addr = server.addr.clone();
    let project = json!({"key": "AA", "name": "A"});
    ok(&addr, &owner, "POST", "/api/v1/projects", Some(project));

    let new = json!({"name": "First", "objective": "Ship", "criteria": "Tests pass"});
    let path = "/api/v1/projects/AA/cycles";
    for _ in 0..2 {
        let (status, made) = call(
            &addr,
            &owner,
            "POST",
            path,
            Some(new.clone()),
            Some("cycle-create-1"),
        );
        assert_eq!((status, &made["id"]), (201, &json!(1)), "{made}");
        assert_eq!(made["state"], "planned");
    }
    for _ in 0..2 {
        let (status, opened) = call(
            &addr,
            &owner,
            "POST",
            STATE,
            Some(json!({"state": "open"})),
            Some("cycle-open-0001"),
        );
        assert_eq!((status, &opened["state"]), (200, &json!("open")));
    }
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM event WHERE kind LIKE 'cycle.%'"),
        2
    );

    let user = ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/users",
        Some(json!({"name": "bot"})),
    );
    let key = |body: Value| {
        ok(&addr, &owner, "POST", "/api/v1/keys", Some(body))["key"]
            .as_str()
            .expect("key")
            .to_string()
    };
    let agent = key(json!({"name": "bot", "scope": "write", "user_id": user["id"]}));
    let reader = key(json!({"name": "reader", "scope": "read"}));

    for refused in [&agent, &reader] {
        for (method, path, body) in [
            ("POST", path, json!({"name": "Theirs"})),
            (
                "PATCH",
                "/api/v1/projects/AA/cycles/1",
                json!({"name": "Theirs"}),
            ),
            ("POST", STATE, json!({"state": "closed"})),
        ] {
            let (status, reply) = call(&addr, refused, method, path, Some(body), None);
            assert_eq!(status, 403, "{method} {path}: {reply}");
        }
        let list = ok(&addr, refused, "GET", path, None);
        assert_eq!(list.as_array().map(Vec::len), Some(1), "{list}");
    }

    let (status, _) = call(
        &addr,
        &owner,
        "GET",
        &format!("{path}?state=nope"),
        None,
        None,
    );
    assert_eq!(status, 422);
    let changed = ok(
        &addr,
        &owner,
        "PATCH",
        "/api/v1/projects/AA/cycles/1",
        Some(json!({"objective": null})),
    );
    assert_eq!(changed["objective"], "");

    let listed = tool(
        &addr,
        &agent,
        "list_cycles",
        json!({"project": "AA", "state": "open"}),
    );
    assert_eq!(
        listed["result"]["structuredContent"]["cycles"][0]["name"], "First",
        "{listed}"
    );
    let one = tool(
        &addr,
        &agent,
        "get_cycle",
        json!({"project": "AA", "id": 1}),
    );
    assert_eq!(
        one["result"]["structuredContent"]["criteria"], "Tests pass",
        "{one}"
    );
    let missing = tool(
        &addr,
        &agent,
        "get_cycle",
        json!({"project": "AA", "id": 9}),
    );
    assert_eq!(missing["result"]["isError"], true, "{missing}");
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM cycle WHERE state = 'open'"),
        1
    );
}

#[test]
fn a_kill_during_a_state_change_leaves_the_cycle_as_it_was() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = start(&db, Some("cycle_mid_state"));
    let addr = server.addr.clone();
    let project = json!({"key": "AA", "name": "A"});
    ok(&addr, &owner, "POST", "/api/v1/projects", Some(project));
    ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/AA/cycles",
        Some(json!({"name": "First"})),
    );

    let body = json!({"state": "open"});
    let lost = request(
        &addr,
        &owner,
        "POST",
        STATE,
        Some(&body),
        Some("cycle-crash-0001"),
    );
    assert!(lost.is_err(), "the server should have died");
    assert!(
        server.wait_exit(READY).is_some(),
        "the failpoint did not fire"
    );

    let planned = "SELECT COUNT(*) FROM cycle WHERE state = 'planned'";
    let changes = "SELECT COUNT(*) FROM event WHERE kind = 'cycle.state_changed'";
    assert_eq!(count(&db, planned), 1);
    assert_eq!(count(&db, changes), 0);
    assert_checks_green(&db, "after the kill");

    let again = start(&db, None);
    for _ in 0..2 {
        let (status, opened) = call(
            &again.addr,
            &owner,
            "POST",
            STATE,
            Some(body.clone()),
            Some("cycle-crash-0001"),
        );
        assert_eq!((status, &opened["state"]), (200, &json!("open")));
    }
    assert_eq!(count(&db, changes), 1);
    drop(again);
    assert_checks_green(&db, "after the repeat");
}

#[test]
fn a_cycle_with_problems_is_refused_with_the_same_findings_over_http_and_mcp() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let server = start(&db, None);
    let addr = server.addr.clone();
    let project = json!({"key": "AA", "name": "A"});
    ok(&addr, &owner, "POST", "/api/v1/projects", Some(project));
    let types = "/api/v1/projects/AA/issue-types";
    ok(&addr, &owner, "POST", types, Some(json!({"name": "Task"})));
    let issues = "/api/v1/projects/AA/issues";
    for title in ["Vague", "Needed"] {
        ok(&addr, &owner, "POST", issues, Some(json!({"title": title})));
    }
    let cycles = "/api/v1/projects/AA/cycles";
    ok(
        &addr,
        &owner,
        "POST",
        cycles,
        Some(json!({"name": "First"})),
    );
    let join = "/api/v1/projects/AA/issues/1/cycle";
    ok(&addr, &owner, "PUT", join, Some(json!({"cycle_id": 1})));
    let link = "/api/v1/projects/AA/issues/2/links";
    ok(
        &addr,
        &owner,
        "POST",
        link,
        Some(json!({"to": 1, "kind": "blocks"})),
    );

    let checked = ok(
        &addr,
        &owner,
        "GET",
        "/api/v1/projects/AA/cycles/1/check",
        None,
    );
    assert_eq!(checked["ready"], false, "{checked}");
    assert_eq!(checked["proposals"][0]["identifier"], "AA-2", "{checked}");

    let open = json!({"state": "open"});
    let (status, refused) = call(&addr, &owner, "POST", STATE, Some(open), None);
    assert_eq!(status, 409, "{refused}");
    assert_eq!(refused["problems"], checked["problems"]);
    assert_eq!(refused["proposals"], checked["proposals"]);
    let words = refused["error"].as_str().expect("a message");
    assert!(words.contains("AA-1 has no description"), "{words}");

    let asked = tool(
        &addr,
        &owner,
        "check_cycle",
        json!({"project": "AA", "id": 1}),
    );
    assert_eq!(asked["result"]["structuredContent"], checked, "{asked}");
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM cycle WHERE state = 'planned'"),
        1
    );
    drop(server);
    assert_checks_green(&db, "after the refusal");
}

#[test]
fn the_owner_puts_cards_in_cycles_over_http_and_mcp() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let server = start(&db, None);
    let addr = server.addr.clone();
    let project = json!({"key": "AA", "name": "A"});
    ok(&addr, &owner, "POST", "/api/v1/projects", Some(project));
    let types = "/api/v1/projects/AA/issue-types";
    ok(&addr, &owner, "POST", types, Some(json!({"name": "Task"})));
    let issues = "/api/v1/projects/AA/issues";
    ok(
        &addr,
        &owner,
        "POST",
        issues,
        Some(json!({"title": "Card"})),
    );
    let cycles = "/api/v1/projects/AA/cycles";
    ok(
        &addr,
        &owner,
        "POST",
        cycles,
        Some(json!({"name": "First"})),
    );

    let path = "/api/v1/projects/AA/issues/1/cycle";
    for _ in 0..2 {
        let (status, card) = call(
            &addr,
            &owner,
            "PUT",
            path,
            Some(json!({"cycle_id": 1})),
            Some("card-cycle-0001"),
        );
        assert_eq!((status, &card["cycle_id"]), (200, &json!(1)), "{card}");
    }
    let changes = "SELECT COUNT(*) FROM event WHERE kind = 'issue.updated'";
    assert_eq!(count(&db, changes), 1);
    let (status, _) = call(&addr, &owner, "PUT", path, Some(json!({})), None);
    assert_eq!(status, 422, "an empty body must not take the card out");

    let user = ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/users",
        Some(json!({"name": "bot"})),
    );
    let body = json!({"name": "bot", "scope": "write", "user_id": user["id"]});
    let agent = ok(&addr, &owner, "POST", "/api/v1/keys", Some(body))["key"]
        .as_str()
        .expect("key")
        .to_string();
    let (status, reply) = call(
        &addr,
        &agent,
        "PUT",
        path,
        Some(json!({"cycle_id": null})),
        None,
    );
    assert_eq!(status, 403, "{reply}");
    let out = json!({"issue": "AA-1", "cycle": null});
    let refused = tool(&addr, &agent, "set_card_cycle", out.clone());
    assert_eq!(refused["result"]["isError"], true, "{refused}");
    let read = tool(&addr, &agent, "get_issue", json!({"issue": "AA-1"}));
    assert_eq!(read["result"]["structuredContent"]["cycle_id"], 1, "{read}");

    let taken = tool(&addr, &owner, "set_card_cycle", out);
    assert_eq!(
        taken["result"]["structuredContent"]["cycle_id"],
        Value::Null,
        "{taken}"
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM cycle_card"), 0);
    drop(server);
    assert_checks_green(&db, "after the assignments");
}

/// The running server itself takes the cards: nothing outside it is asked.
#[test]
fn the_server_starts_the_open_cycle_once_the_coordinator_is_on() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let server = start(&db, None);
    let addr = server.addr.clone();
    let post = |path: &str, body: Value| ok(&addr, &owner, "POST", path, Some(body));
    post("/api/v1/projects", json!({"key": "AA", "name": "A"}));
    let kind = post("/api/v1/projects/AA/issue-types", json!({"name": "Task"}));
    let bot = post(
        "/api/v1/agents",
        json!({"name": "bot", "command": "no-such-program", "projects": ["AA"],
               "on_assign": false}),
    );
    let team = bot["agent"]["user_id"]
        .as_i64()
        .or_else(|| bot["user_id"].as_i64())
        .unwrap_or_else(|| panic!("{bot}"));
    post("/api/v1/projects/AA/cycles", json!({"name": "First"}));
    post(
        "/api/v1/projects/AA/issues",
        json!({"title": "One", "description": "Do it", "type_id": kind["id"],
               "assignee_id": team}),
    );
    ok(
        &addr,
        &owner,
        "PUT",
        "/api/v1/projects/AA/issues/1/cycle",
        Some(json!({"cycle_id": 1})),
    );
    post(STATE, json!({"state": "open"}));
    assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 0);
    let path = "/api/v1/projects/AA/coordinator";
    ok(&addr, &owner, "PUT", path, Some(json!({"on": true})));
    let waiting = std::time::Instant::now();
    while ok(&addr, &owner, "GET", path, None)["started_today"] != 1 {
        assert!(waiting.elapsed() < READY, "nothing was started");
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 1);
}
