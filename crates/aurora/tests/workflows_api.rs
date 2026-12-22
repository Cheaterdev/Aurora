//! Agent workflows against the real binary: the routes, MCP and permissions
//! end to end, and definitions that survive a kill of the server.

use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};

use crate::common;
use common::harness::{Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);

fn start(db: &Path) -> Server {
    let mut server = Server::spawn(db, None);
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

const ALL: &str = "/api/v1/projects/TRK/workflows";
const ONE: &str = "/api/v1/projects/TRK/workflows/build";

fn definition(description: &str) -> Value {
    json!({
        "name": "build",
        "description": description,
        "budget": {"max_runs_per_day": 5},
        "nodes": [{"key": "build", "role": "Builder", "agent": "bot",
                   "rights": ["read", "comment"]}],
        "links": [{"key": "start", "on": "issue.created",
                   "action": {"kind": "start_node"}, "to": "build"}],
    })
}

#[test]
fn definitions_keep_their_permissions_and_survive_a_kill() {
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
        Some(json!({"key": "TRK", "name": "Tracker"})),
    );
    let made = ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/agents",
        Some(json!({"name": "bot", "command": "x", "projects": ["TRK"],
                    "on_assign": false, "on_mention": false, "create_key": true})),
    );
    let bot = made["key"].as_str().expect("a key").to_string();
    let bot_id = made["agent"]["id"].as_i64().expect("an id");

    // Checking saves nothing; a broken definition is refused with its paths.
    let mut broken = definition("");
    broken["budget"] = json!({});
    broken["nodes"][0]["agent"] = json!("nobody");
    let report = ok(
        &addr,
        &owner,
        "POST",
        &format!("{ALL}/validate"),
        Some(json!({"definition": broken})),
    );
    assert_eq!(report["valid"], false, "{report}");
    let (status, why) = call(
        &addr,
        &owner,
        "POST",
        ALL,
        Some(json!({"definition": broken})),
    );
    assert_eq!(status, 422, "{why}");
    assert!(why.to_string().contains("nodes[0].agent"), "{why}");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM workflow"), 0);

    // An agent without the flag may neither read nor write.
    assert_eq!(call(&addr, &bot, "GET", ALL, None).0, 403);
    let body = Some(json!({"definition": definition("first")}));
    assert_eq!(call(&addr, &bot, "POST", ALL, body.clone()).0, 403);
    ok(
        &addr,
        &owner,
        "PATCH",
        &format!("/api/v1/agents/{bot_id}"),
        Some(json!({"manage_workflows": true})),
    );
    let made = ok(&addr, &bot, "POST", ALL, body);
    assert_eq!(made["version"], 1, "{made}");
    assert_eq!(made["enabled"], false);
    assert_eq!(
        call(&addr, &bot, "POST", &format!("{ONE}/enable"), None).0,
        403
    );
    ok(&addr, &owner, "POST", &format!("{ONE}/enable"), None);

    let edit = json!({"version": 1, "definition": definition("second")});
    assert_eq!(
        ok(&addr, &owner, "PUT", ONE, Some(edit.clone()))["version"],
        2
    );
    let (status, why) = call(&addr, &owner, "PUT", ONE, Some(edit));
    assert_eq!(status, 409, "{why}");

    // MCP reads the same definition.
    let reply = ok(
        &addr,
        &owner,
        "POST",
        "/mcp",
        Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": "get_workflow",
                               "arguments": {"project": "TRK", "name": "build"}}})),
    );
    assert_eq!(
        reply["result"]["structuredContent"]["version"], 2,
        "{reply}"
    );

    let saved = ok(&addr, &owner, "GET", ONE, None);
    server.kill();
    assert_checks_green(&db, "after the kill");
    let server = start(&db);
    assert_eq!(ok(&server.addr, &owner, "GET", ONE, None), saved);
    drop(server);

    // Killed halfway through an edit: nothing of it is there, and the retry
    // applies it once.
    let mut server = start_armed(&db, "workflow_mid_write");
    let before = events(&db);
    let edit = json!({"version": 2, "definition": definition("third")});
    let lost = request(
        &server.addr,
        &owner,
        "PUT",
        ONE,
        Some(&edit),
        Some("workflow-edit-0001"),
    );
    assert!(
        !lost.is_ok_and(|reply| reply.status == 200),
        "the server should have died"
    );
    assert!(server.wait_exit(READY).is_some(), "the failpoint fired");
    assert_checks_green(&db, "after the kill mid-write");
    assert_eq!(events(&db), before);

    let server = start(&db);
    assert_eq!(ok(&server.addr, &owner, "GET", ONE, None), saved);
    for _ in 0..2 {
        let reply = request(
            &server.addr,
            &owner,
            "PUT",
            ONE,
            Some(&edit),
            Some("workflow-edit-0001"),
        )
        .expect("answered");
        assert_eq!(reply.status, 200, "{}", reply.body);
    }
    assert_eq!(ok(&server.addr, &owner, "GET", ONE, None)["version"], 3);
    assert_eq!(events(&db), before + 1);
}

fn tool(addr: &str, key: &str, name: &str, arguments: Value) -> Value {
    let reply = ok(
        addr,
        key,
        "POST",
        "/mcp",
        Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": name, "arguments": arguments}})),
    );
    reply["result"].clone()
}

#[test]
fn a_template_goes_to_another_project_over_the_api_and_mcp() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let server = start(&db);
    let addr = server.addr.clone();
    for (key, name) in [("TRK", "Tracker"), ("OTH", "Other")] {
        ok(
            &addr,
            &owner,
            "POST",
            "/api/v1/projects",
            Some(json!({"key": key, "name": name})),
        );
    }
    let made = ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/agents",
        Some(
            json!({"name": "bot", "command": "secret-command", "projects": ["TRK"],
                    "create_key": true}),
        ),
    );
    let bot = made["key"].as_str().expect("a key").to_string();
    ok(
        &addr,
        &owner,
        "POST",
        ALL,
        Some(json!({"definition": definition("first")})),
    );

    // An agent without the flag takes nothing out.
    let export = format!("{ONE}/template?version=4");
    assert_eq!(call(&addr, &bot, "GET", &export, None).0, 403);
    let template = ok(&addr, &owner, "GET", &export, None);
    assert_eq!(template["version"], 4, "{template}");
    assert_eq!(template["roles"], json!(["Builder"]));
    let text = template.to_string();
    assert!(
        !text.contains("secret-command") && !text.contains(&bot),
        "{text}"
    );
    let reply = tool(
        &addr,
        &owner,
        "export_workflow_template",
        json!({"project": "TRK", "name": "build", "version": 4}),
    );
    assert_eq!(reply["structuredContent"], template, "{reply}");

    let import = "/api/v1/projects/OTH/workflow-templates/import";
    let (status, why) = call(
        &addr,
        &owner,
        "POST",
        import,
        Some(json!({"template": template})),
    );
    assert_eq!(status, 422, "{why}");
    assert!(why.to_string().contains("not mapped: Builder"), "{why}");
    let refused = tool(
        &addr,
        &owner,
        "import_workflow_template",
        json!({"project": "OTH", "template": template}),
    );
    assert_eq!(refused["isError"], true, "{refused}");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM workflow"), 1);

    let made = ok(
        &addr,
        &owner,
        "POST",
        import,
        Some(json!({"template": template,
                    "roles": {"Builder": {"create": {"name": "other-bot", "command": "x"}}}})),
    );
    assert_eq!(made["created_agents"], json!(["other-bot"]), "{made}");
    assert_eq!(made["workflow"]["project"], "OTH");
    assert_eq!(made["workflow"]["enabled"], false);
    let reply = tool(
        &addr,
        &owner,
        "import_workflow_template",
        json!({"project": "OTH", "name": "second", "template": template,
               "roles": {"Builder": "other-bot"}}),
    );
    assert_eq!(reply["isError"], false, "{reply}");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM workflow"), 3);
    drop(server);
    assert_checks_green(&db, "after the imports");
}

fn start_armed(db: &Path, failpoint: &str) -> Server {
    let mut server = Server::spawn(db, Some(failpoint));
    server.wait_ready(READY).expect("ready");
    server
}

fn events(db: &Path) -> i64 {
    count(
        db,
        "SELECT COUNT(*) FROM event WHERE entity_kind = 'workflow'",
    )
}
