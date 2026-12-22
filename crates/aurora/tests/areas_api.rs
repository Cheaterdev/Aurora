//! Areas over HTTP against the real binary: declaring them, the plan of tasks
//! that can run together, and who may release a held run.

use std::time::Duration;

use serde_json::{Value, json};

use crate::common;
use common::harness::{Server, bootstrap, request};

const READY: Duration = Duration::from_secs(60);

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

#[test]
fn areas_are_declared_normalised_and_listed_in_the_plan_and_an_agent_cannot_release_a_hold() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = Server::spawn(&db, None);
    server.wait_ready(READY).expect("ready");
    let addr = server.addr.clone();

    ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "TRK", "name": "Tracker"})),
    );
    let task = ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/TRK/issue-types",
        Some(json!({"name": "Task"})),
    )["id"]
        .as_i64()
        .expect("id");
    let columns = ok(&addr, &owner, "GET", "/api/v1/projects/TRK/columns", None);
    let todo = columns
        .as_array()
        .expect("columns")
        .iter()
        .find(|c| c["state_type"] == "unstarted")
        .map(|c| c["id"].as_i64().expect("id"))
        .expect("an unstarted column");
    for n in 1..=3 {
        ok(
            &addr,
            &owner,
            "POST",
            "/api/v1/projects/TRK/issues",
            Some(json!({"title": format!("Task {n}"), "type_id": task, "column_id": todo})),
        );
    }

    let put = ok(
        &addr,
        &owner,
        "PUT",
        "/api/v1/projects/TRK/issues/1/areas",
        Some(json!({"areas": ["./crates\\store/", "@Docs"]})),
    );
    assert_eq!(put["areas"], json!(["crates/store", "@docs"]));
    assert_eq!(put["state"], "unchecked");
    ok(
        &addr,
        &owner,
        "PUT",
        "/api/v1/projects/TRK/issues/2/areas",
        Some(json!({"areas": ["crates/store/src/runs.rs"]})),
    );
    let (status, bad) = call(
        &addr,
        &owner,
        "PUT",
        "/api/v1/projects/TRK/issues/3/areas",
        Some(json!({"areas": ["../outside"]})),
    );
    assert_eq!(status, 422, "{bad}");
    let got = ok(
        &addr,
        &owner,
        "GET",
        "/api/v1/projects/TRK/issues/1/areas",
        None,
    );
    assert_eq!(got["areas"], json!(["crates/store", "@docs"]));

    let plan = ok(&addr, &owner, "GET", "/api/v1/projects/TRK/parallel", None);
    let keys = |list: &Value| -> Vec<String> {
        list.as_array()
            .expect("a list")
            .iter()
            .map(|t| t["key"].as_str().expect("key").to_string())
            .collect()
    };
    assert_eq!(keys(&plan["can_run"]), ["TRK-1"]);
    assert_eq!(keys(&plan["must_wait"]), ["TRK-2"]);
    assert_eq!(
        plan["must_wait"][0]["reason"],
        "touches the same code as TRK-1"
    );
    assert_eq!(keys(&plan["undeclared"]), ["TRK-3"]);

    // An agent's key may not release a hold; a run that is not there is 404 for a person.
    let made = ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/agents",
        Some(json!({"name": "bot", "command": "x", "create_key": true})),
    );
    let agent_key = made["key"].as_str().expect("key").to_string();
    let (status, _) = call(
        &addr,
        &agent_key,
        "POST",
        "/api/v1/runs/1/override-hold",
        None,
    );
    assert_eq!(status, 403);
    let (status, _) = call(
        &addr,
        &owner,
        "POST",
        "/api/v1/runs/999/override-hold",
        None,
    );
    assert_eq!(status, 404);
}
