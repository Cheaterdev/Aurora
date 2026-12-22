//! Agent contexts over HTTP and MCP against the real binary: who may read and
//! write, repeated requests, and a kill right after the commit.

use std::time::Duration;

use serde_json::{Value, json};

use crate::common;
use common::harness::{Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);

fn start(db: &std::path::Path, failpoint: Option<&str>) -> Server {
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

fn tool(addr: &str, key: &str, name: &str, arguments: Value) -> Value {
    let message = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                         "params": {"name": name, "arguments": arguments}});
    let reply = request(addr, key, "POST", "/mcp", Some(&message), None).expect("answered");
    reply.json()["result"].clone()
}

/// Registers an agent and returns (agent id, its write key).
fn agent(addr: &str, owner: &str, name: &str, manage: bool) -> (i64, String) {
    let made = ok(
        addr,
        owner,
        "POST",
        "/api/v1/agents",
        Some(json!({"name": name, "command": "x", "manage_contexts": manage, "create_key": true})),
    );
    (
        made["agent"]["id"].as_i64().expect("id"),
        made["key"].as_str().expect("key").to_string(),
    )
}

#[test]
fn people_and_permitted_agents_manage_contexts_and_others_are_refused() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = start(&db, None);
    let addr = server.addr.clone();
    let (builder, builder_key) = agent(&addr, &owner, "builder", true);
    let (coordinator, coordinator_key) = agent(&addr, &owner, "coordinator", false);

    // A person creates and edits.
    let made = ok(
        &addr,
        &owner,
        "POST",
        &format!("/api/v1/agents/{builder}/contexts"),
        Some(json!({"name": "UI", "instructions": "Mind the UI."})),
    );
    let id = made["id"].as_i64().expect("id");
    assert_eq!(made["instructions_version"], 1);
    assert_eq!(made["created_by"]["kind"], "human");
    let (status, _) = call(
        &addr,
        &owner,
        "POST",
        &format!("/api/v1/agents/{builder}/contexts"),
        Some(json!({"name": "UI"})),
    );
    assert_eq!(status, 409, "names are unique per agent");
    let edited = ok(
        &addr,
        &owner,
        "PATCH",
        &format!("/api/v1/contexts/{id}"),
        Some(json!({"instructions": "Mind the UI and the CSS."})),
    );
    assert_eq!(edited["instructions_version"], 2);

    // The agent with the permission writes its own, recorded as its author.
    let own = tool(
        &addr,
        &builder_key,
        "create_context",
        json!({"name": "Core", "instructions": "Core only."}),
    );
    assert_eq!(own["isError"], false, "{own}");
    assert_eq!(own["structuredContent"]["created_by"]["kind"], "agent");
    let core = own["structuredContent"]["id"].as_i64().expect("id");
    let changed = tool(
        &addr,
        &builder_key,
        "update_context",
        json!({"id": core, "instructions": "Core and store."}),
    );
    assert_eq!(changed["structuredContent"]["instructions_version"], 2);
    assert_eq!(
        changed["structuredContent"]["instructions_by"]["kind"],
        "agent"
    );
    let listed = tool(&addr, &builder_key, "list_contexts", json!({}));
    assert_eq!(
        listed["structuredContent"]["contexts"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );

    // An agent without the permission, and one reaching for another's.
    let denied = tool(
        &addr,
        &coordinator_key,
        "create_context",
        json!({"name": "x"}),
    );
    assert_eq!(denied["isError"], true);
    let (status, _) = call(
        &addr,
        &coordinator_key,
        "POST",
        &format!("/api/v1/agents/{coordinator}/contexts"),
        Some(json!({"name": "x"})),
    );
    assert_eq!(status, 403);
    let (status, _) = call(
        &addr,
        &coordinator_key,
        "GET",
        &format!("/api/v1/agents/{builder}/contexts"),
        None,
    );
    assert_eq!(status, 403, "another agent's contexts are not readable");
    let (status, _) = call(
        &addr,
        &coordinator_key,
        "POST",
        &format!("/api/v1/contexts/{id}/reset"),
        None,
    );
    assert_eq!(status, 403);

    // A saved session is shown to a person and hidden from agents.
    let secret = "SENTINEL-session";
    let raw = aurora_store::rusqlite::Connection::open(&db).expect("open");
    raw.busy_timeout(Duration::from_secs(5)).expect("timeout");
    raw.execute(
        "UPDATE agent_context SET session_ref = ?1 WHERE id = ?2",
        aurora_store::rusqlite::params![secret, core],
    )
    .expect("saved");
    drop(raw);
    let person = ok(
        &addr,
        &owner,
        "GET",
        &format!("/api/v1/contexts/{core}"),
        None,
    );
    assert_eq!(person["session_ref"], secret);
    let seen = ok(
        &addr,
        &builder_key,
        "GET",
        &format!("/api/v1/contexts/{core}"),
        None,
    );
    assert_eq!(seen["has_session"], true);
    assert!(seen.get("session_ref").is_none(), "{seen}");
    let reset = ok(
        &addr,
        &owner,
        "POST",
        &format!("/api/v1/contexts/{core}/reset"),
        None,
    );
    assert_eq!(reset["has_session"], false);
    let archived = ok(
        &addr,
        &builder_key,
        "POST",
        &format!("/api/v1/contexts/{core}/archive"),
        None,
    );
    assert_eq!(archived["status"], "archived");
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE payload_json LIKE '%SENTINEL%'"
        ),
        0
    );
    server.kill();
    assert_checks_green(&db, "after the contexts calls");
}

#[test]
fn repeating_a_request_id_applies_once_also_over_mcp() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = start(&db, None);
    let addr = server.addr.clone();
    let (builder, builder_key) = agent(&addr, &owner, "builder", true);
    let path = format!("/api/v1/agents/{builder}/contexts");
    let body = json!({"name": "UI"});
    let first = request(
        &addr,
        &owner,
        "POST",
        &path,
        Some(&body),
        Some("context-req-1"),
    )
    .expect("answered");
    let again = request(
        &addr,
        &owner,
        "POST",
        &path,
        Some(&body),
        Some("context-req-1"),
    )
    .expect("answered");
    assert_eq!(first.status, 201);
    assert_eq!(again.status, 201);
    assert!(again.replayed());
    assert_eq!(first.json()["id"], again.json()["id"]);
    let args = json!({"name": "Core", "request_id": "context-req-2"});
    let one = tool(&addr, &builder_key, "create_context", args.clone());
    let two = tool(&addr, &builder_key, "create_context", args);
    assert_eq!(one["isError"], false, "{one}");
    assert_eq!(two["_meta"]["idempotent_replay"], true);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM agent_context"), 2);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'agent_context.created'"
        ),
        2
    );
    server.kill();
}

#[test]
fn a_context_survives_a_kill_right_after_its_commit_and_the_repeat_is_replayed() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = start(&db, None);
    let (builder, _) = agent(&server.addr, &owner, "builder", true);
    server.kill();

    let mut doomed = start(&db, Some("after_commit_before_response"));
    let path = format!("/api/v1/agents/{builder}/contexts");
    let body = json!({"name": "UI", "instructions": "keep me"});
    let lost = request(
        &doomed.addr,
        &owner,
        "POST",
        &path,
        Some(&body),
        Some("context-crash-1"),
    );
    assert!(lost.is_err(), "the server died before it answered");
    doomed.kill();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM agent_context"), 1);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'agent_context.created'"
        ),
        1,
        "the change and its event committed together"
    );
    assert_checks_green(&db, "after the kill");

    let mut again = start(&db, None);
    let reply = request(
        &again.addr,
        &owner,
        "POST",
        &path,
        Some(&body),
        Some("context-crash-1"),
    )
    .expect("answered");
    assert_eq!(reply.status, 201, "{}", reply.body);
    assert!(reply.replayed());
    assert_eq!(reply.json()["instructions"], "keep me");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM agent_context"), 1);
    again.kill();
    assert_checks_green(&db, "after the repeat");
}

#[test]
fn resetting_or_deleting_a_context_removes_its_build_folder() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = start(&db, None);
    let addr = server.addr.clone();
    let (builder, _) = agent(&addr, &owner, "builder", true);
    let mut ids = Vec::new();
    for name in ["One", "Two"] {
        let made = ok(
            &addr,
            &owner,
            "POST",
            &format!("/api/v1/agents/{builder}/contexts"),
            Some(json!({"name": name})),
        );
        ids.push(made["id"].as_i64().expect("id"));
    }
    let folders: Vec<_> = ids
        .iter()
        .map(|id| dir.path().join("builds").join(id.to_string()).join("AA"))
        .collect();
    for folder in &folders {
        std::fs::create_dir_all(folder.join("debug")).expect("build folder");
        std::fs::write(folder.join("debug").join("out.bin"), b"x").expect("file");
    }
    ok(
        &addr,
        &owner,
        "POST",
        &format!("/api/v1/contexts/{}/reset", ids[0]),
        None,
    );
    assert!(!folders[0].exists(), "reset removes the build folder");
    assert!(folders[1].is_dir(), "another context's folder stays");
    let (status, _) = call(
        &addr,
        &owner,
        "DELETE",
        &format!("/api/v1/contexts/{}", ids[1]),
        None,
    );
    assert!((200..300).contains(&status), "{status}");
    assert!(!folders[1].exists(), "delete removes the build folder");
    server.kill();
}
