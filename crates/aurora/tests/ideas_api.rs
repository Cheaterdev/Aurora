//! Ideas through the real server: who may do what over the API and MCP, the
//! cycle refusal, search, repeated requests, and a kill.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

mod common;
use common::harness::{Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);
const IDEAS: &str = "/api/v1/projects/AA/ideas";

fn start(db: &Path) -> Server {
    let mut server = Server::spawn(db, None);
    server.wait_ready(READY).expect("ready");
    server
}

/// The status and the body of one call.
fn call(addr: &str, key: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
    let body = (method != "GET").then_some(&body);
    let reply = request(addr, key, method, path, body, None).expect("answered");
    let value = serde_json::from_str(&reply.body).unwrap_or(Value::Null);
    (reply.status, value)
}

/// The result of one MCP tool call.
fn tool(addr: &str, key: &str, name: &str, arguments: Value) -> Value {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": name, "arguments": arguments}});
    call(addr, key, "POST", "/mcp", body).1["result"].clone()
}

#[test]
fn ideas_keep_their_rules_over_api_and_mcp_and_survive_a_kill() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = start(&db);
    let addr = server.addr.clone();
    let post = |key: &str, path: &str, body: Value| call(&addr, key, "POST", path, body);

    let made = post(
        &owner,
        "/api/v1/projects",
        json!({"key": "AA", "name": "A"}),
    );
    assert_eq!(made.0, 201, "{}", made.1);
    let user = post(&owner, "/api/v1/users", json!({"name": "bot"})).1;
    let key = post(
        &owner,
        "/api/v1/keys",
        json!({"name": "bot", "scope": "write", "user_id": user["id"]}),
    )
    .1;
    let agent = key["key"].as_str().expect("key").to_string();

    // A repeated request id creates one idea.
    let new = json!({"title": "Offline mode", "body": "Work on a train"});
    for _ in 0..2 {
        let reply = request(
            &addr,
            &agent,
            "POST",
            IDEAS,
            Some(&new),
            Some("idea-once-1"),
        )
        .expect("answered");
        assert_eq!(reply.status, 201, "{}", reply.body);
    }
    assert_eq!(count(&db, "SELECT COUNT(*) FROM idea"), 1);
    let second = tool(
        &addr,
        &agent,
        "create_idea",
        json!({"project": "AA", "title": "Sync"}),
    );
    assert_eq!(second["isError"], false, "{second}");
    let requirement = post(
        &agent,
        &format!("{IDEAS}/1/requirements"),
        json!({"text": "Keeps a zeppelin cache", "kind": "must"}),
    );
    assert_eq!(requirement.0, 201, "{}", requirement.1);

    let linked = post(
        &agent,
        &format!("{IDEAS}/1/links"),
        json!({"kind": "depends_on", "to": 2}),
    );
    assert_eq!(linked.0, 201, "{}", linked.1);
    let cycle = post(
        &agent,
        &format!("{IDEAS}/2/links"),
        json!({"kind": "depends_on", "to": 1}),
    );
    assert_eq!(cycle.0, 409, "{}", cycle.1);

    // Search reads the text of requirements, over the API and over MCP.
    let found = call(
        &addr,
        &agent,
        "GET",
        "/api/v1/search?q=zeppelin",
        Value::Null,
    )
    .1;
    assert_eq!(found["total"], 1, "{found}");
    assert_eq!(found["hits"][0]["kind"], "idea", "{found}");
    assert_eq!(found["hits"][0]["idea"]["number"], 1, "{found}");
    let found = tool(
        &addr,
        &agent,
        "search",
        json!({"q": "zeppelin", "kinds": ["idea"]}),
    );
    assert_eq!(found["structuredContent"]["total"], 1, "{found}");

    // An agent is refused approval and dropping on both surfaces.
    for stage in ["approved", "dropped", "done"] {
        let refused = post(&agent, &format!("{IDEAS}/1/stage"), json!({"stage": stage}));
        assert_eq!(refused.0, 403, "{stage}: {}", refused.1);
        let refused = tool(
            &addr,
            &agent,
            "move_idea",
            json!({"project": "AA", "number": 1, "stage": stage}),
        );
        assert_eq!(refused["isError"], true, "{stage}: {refused}");
    }
    let path = format!("/api/v1/projects/AA/idea-approvers/{}", user["id"]);
    assert_eq!(call(&addr, &agent, "PUT", &path, json!({})).0, 403);
    assert_eq!(call(&addr, &owner, "PUT", &path, json!({})).0, 422);

    let approved = post(
        &owner,
        &format!("{IDEAS}/1/stage"),
        json!({"stage": "approved", "version": 2}),
    );
    assert_eq!(approved.0, 200, "{}", approved.1);
    assert_eq!(approved.1["approved_version"], 2);
    let late = call(
        &addr,
        &agent,
        "PATCH",
        &format!("{IDEAS}/1"),
        json!({"title": "Changed"}),
    );
    assert_eq!(late.0, 403, "{}", late.1);

    let before = call(&addr, &owner, "GET", &format!("{IDEAS}/1"), Value::Null).1;
    server.kill();
    let mut server = start(&db);
    let after = call(
        &server.addr,
        &owner,
        "GET",
        &format!("{IDEAS}/1"),
        Value::Null,
    );
    assert_eq!(after, (200, before));
    // The request id still answers after the restart.
    let reply = request(
        &server.addr,
        &agent,
        "POST",
        IDEAS,
        Some(&new),
        Some("idea-once-1"),
    )
    .expect("answered");
    assert_eq!(reply.status, 201, "{}", reply.body);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM idea"), 2);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'idea.approved'"
        ),
        1
    );
    server.kill();
    assert_checks_green(&db, "after the second kill");
}
