//! Test definitions over REST and MCP: the owner writes, an agent only reads.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::common::harness::{Resp, Server, bootstrap, count, request};

const LIST: &str = "/api/v1/projects/TRK/test-definitions";

fn call(server: &Server, key: &str, method: &str, path: &str, body: Option<&Value>) -> Resp {
    request(&server.addr, key, method, path, body, None).unwrap()
}

fn mcp(server: &Server, key: &str, tool: &str, arguments: Value) -> Value {
    let message = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                         "params": {"name": tool, "arguments": arguments}});
    call(server, key, "POST", "/mcp", Some(&message)).json()["result"].clone()
}

fn start(db: &Path) -> Server {
    let mut server = Server::spawn(db, None);
    server.wait_ready(Duration::from_secs(30)).unwrap();
    server
}

#[test]
fn an_agent_reads_definitions_and_cannot_write_them() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let server = start(&db);

    let made = call(
        &server,
        &owner,
        "POST",
        "/api/v1/projects",
        Some(&json!({"key": "TRK", "name": "Tracker"})),
    );
    assert_eq!(made.status, 201, "{}", made.body);
    let agent = call(
        &server,
        &owner,
        "POST",
        "/api/v1/users",
        Some(&json!({"name": "bot"})),
    );
    assert_eq!(agent.status, 201, "{}", agent.body);
    let key = call(
        &server,
        &owner,
        "POST",
        "/api/v1/keys",
        Some(&json!({"name": "bot", "scope": "write", "user_id": agent.json()["id"]})),
    );
    assert_eq!(key.status, 201, "{}", key.body);
    let agent = key.json()["key"].as_str().unwrap().to_string();

    let body = json!({"name": "unit", "command": ["cargo", "test"], "dir": "crates",
                      "env": {"RUST_LOG": "warn"}, "areas": ["crates"]});
    let made = call(&server, &owner, "POST", LIST, Some(&body));
    assert_eq!(made.status, 201, "{}", made.body);
    let one = format!("{LIST}/{}", made.json()["id"]);
    let escaping = json!({"name": "out", "command": ["x"], "dir": "../other"});
    assert_eq!(
        call(&server, &owner, "POST", LIST, Some(&escaping)).status,
        422
    );

    for (method, path, body) in [
        (
            "POST",
            LIST,
            Some(json!({"name": "mine", "command": ["x"]})),
        ),
        ("PATCH", one.as_str(), Some(json!({"command": ["x"]}))),
        ("DELETE", one.as_str(), None),
    ] {
        let refused = call(&server, &agent, method, path, body.as_ref());
        assert_eq!(refused.status, 403, "{method}: {}", refused.body);
    }

    let read = call(&server, &agent, "GET", &one, None);
    assert_eq!(read.status, 200, "{}", read.body);
    assert_eq!(read.json()["command"], json!(["cargo", "test"]));
    assert_eq!(read.json()["evidence"], "exit_code");
    let listed = mcp(
        &server,
        &agent,
        "list_test_definitions",
        json!({"project": "TRK"}),
    );
    assert_eq!(listed["isError"], false, "{listed}");
    assert_eq!(
        listed["structuredContent"]["test_definitions"],
        json!([read.json()])
    );
    let got = mcp(
        &server,
        &agent,
        "get_test_definition",
        json!({"project": "TRK", "name": "unit"}),
    );
    assert_eq!(got["structuredContent"]["test_definition"], read.json());

    let kind = call(
        &server,
        &owner,
        "POST",
        "/api/v1/projects/TRK/issue-types",
        Some(&json!({"name": "Task"})),
    );
    assert_eq!(kind.status, 201, "{}", kind.body);
    let issue = mcp(
        &server,
        &owner,
        "create_issue",
        json!({"project": "TRK", "title": "One", "type": "Task"}),
    );
    assert_eq!(issue["isError"], false, "{issue}");
    let workflow = json!({"definition": {"name": "tests", "links": [
        {"key": "r", "on": "issue.completed",
         "action": {"kind": "require_tests", "definitions": ["unit"]}},
    ]}});
    let workflows = "/api/v1/projects/TRK/workflows";
    let refused = call(&server, &agent, "POST", workflows, Some(&workflow));
    assert_eq!(refused.status, 403, "{}", refused.body);
    let made = call(&server, &owner, "POST", workflows, Some(&workflow));
    assert_eq!(made.status, 201, "{}", made.body);
    let enable = format!("{workflows}/tests/enable");
    let on = call(&server, &owner, "POST", &enable, None);
    assert_eq!(on.status, 200, "{}", on.body);
    let own = "/api/v1/projects/TRK/issues/1/validation-policy";
    let effective = call(&server, &agent, "GET", own, None).json();
    assert_eq!(
        effective["effective"]["triggers"][1]["run"],
        json!([{"definition": "unit", "from": {"level": "project", "workflow": "tests"}}])
    );
    let got = mcp(
        &server,
        &agent,
        "get_validation_policy",
        json!({"issue": "TRK-1"}),
    );
    assert_eq!(got["structuredContent"]["validation_policy"], effective);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE entity_kind = 'test_definition'"
        ),
        1
    );
}
