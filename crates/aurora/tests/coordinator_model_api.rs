//! The coordinator's model calls in the real server, with the fake agent as the
//! model: a stuck card gets one decision, a proposed card waits for the owner,
//! a question is answered from stored data after a restart, and nothing outside
//! the coordinator's tools is done.

use crate::common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use common::harness::{Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);
const COORDINATOR: &str = "/api/v1/projects/AA/coordinator";
const CALLS: &str = "/api/v1/projects/AA/coordinator/calls";

const CARD: &str = "Build it.\n\
FAKE-SAY: TOOL {\"tool\":\"delete_card\",\"number\":1}\n\
FAKE-SAY: TOOL {\"tool\":\"ask_owner\",\"question\":\"Install the missing tool?\"}\n\
FAKE-SAY: TOOL {\"tool\":\"retry_card\"}\n\
FAKE-SAY: TOOL {\"tool\":\"propose_card\",\"title\":\"Install the tool\"}";

fn fake_agent() -> PathBuf {
    let name = format!("fake_agent{}", std::env::consts::EXE_SUFFIX);
    let path = Path::new(common::harness::BIN)
        .parent()
        .expect("a folder")
        .join("examples")
        .join(name);
    assert!(
        path.exists(),
        "build the examples first: {}",
        path.display()
    );
    path
}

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

/// Waits until the call of that index is over and returns it.
fn finished(addr: &str, key: &str, index: usize) -> Value {
    let waiting = Instant::now();
    loop {
        let calls = ok(addr, key, "GET", CALLS, None);
        let call = &calls["calls"][index];
        if matches!(call["state"].as_str(), Some("done" | "failed")) {
            return call.clone();
        }
        assert!(waiting.elapsed() < READY, "no call was made: {calls}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_model_acts_only_through_the_coordinators_tools_and_keeps_its_conversation() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = start(&db);
    let addr = server.addr.clone();
    let post = |path: &str, body: Value| ok(&addr, &owner, "POST", path, Some(body));
    post("/api/v1/projects", json!({"key": "AA", "name": "A"}));
    let kind = post("/api/v1/projects/AA/issue-types", json!({"name": "Task"}));
    let agent = |body: Value| {
        let made = post("/api/v1/agents", body);
        let id = made["id"].as_i64().or(made["agent"]["id"].as_i64());
        let team = made["user_id"]
            .as_i64()
            .or(made["agent"]["user_id"].as_i64());
        (id.expect("agent id"), team.expect("user id"))
    };
    let fake = fake_agent().display().to_string();
    let (_, worker) = agent(
        json!({"name": "worker", "command": fake, "args": ["--exit", "1"],
                                   "projects": ["AA"], "on_assign": false}),
    );
    let (plain, _) = agent(
        json!({"name": "plain", "command": fake, "model": "small", "tool": "other",
                                  "projects": ["AA"], "on_assign": false}),
    );
    let (unnamed, _) = agent(json!({"name": "unnamed", "command": fake, "tool": "claude",
                                    "projects": ["AA"], "on_assign": false}));
    let (mind, _) = agent(json!({"name": "mind", "command": fake, "tool": "claude",
                                 "model": "small", "args": ["--dangerously-skip-permissions"],
                                 "projects": ["AA"], "on_assign": false}));

    // Nothing is called until a model is named, and not every agent can be one.
    let put = |body: Value| call(&addr, &owner, "PUT", COORDINATOR, Some(body));
    let (status, on) = put(json!({"state": "on"}));
    assert_eq!((status, &on["model_agent_id"]), (200, &Value::Null), "{on}");
    let ask = |question: &str| {
        call(
            &addr,
            &owner,
            "POST",
            CALLS,
            Some(json!({"question": question})),
        )
    };
    assert_eq!(ask("Why?").0, 409);
    for refused in [plain, unnamed] {
        let (status, reply) = put(json!({"model_agent_id": refused}));
        assert_eq!(status, 422, "{reply}");
    }
    let (status, set) = put(json!({"model_agent_id": mind, "daily_calls": 5}));
    assert_eq!(status, 200, "{set}");

    post("/api/v1/projects/AA/cycles", json!({"name": "First"}));
    post(
        "/api/v1/projects/AA/issues",
        json!({"title": "One", "description": CARD, "type_id": kind["id"],
               "assignee_id": worker}),
    );
    ok(
        &addr,
        &owner,
        "PUT",
        "/api/v1/projects/AA/issues/1/cycle",
        Some(json!({"cycle_id": 1})),
    );
    post(
        "/api/v1/projects/AA/cycles/1/state",
        json!({"state": "open"}),
    );

    // Started, failed, retried, failed: then one call decides.
    let stuck = finished(&addr, &owner, 0);
    assert_eq!(stuck["kind"], "stuck", "{stuck}");
    assert_eq!(stuck["decision"], "ask_owner", "{stuck}");
    assert_eq!(stuck["cost_micros"], 10_000);
    let done: Vec<(&str, bool)> = stuck["outcome"]
        .as_array()
        .expect("outcome")
        .iter()
        .map(|o| {
            (
                o["tool"].as_str().unwrap_or_default(),
                o["done"].as_bool().unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(
        done,
        [
            ("delete_card", false),
            ("ask_owner", true),
            ("retry_card", false),
            ("propose_card", true)
        ]
    );
    // The model had no key and none of the agent's own arguments.
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM coordinator_call WHERE said LIKE '%ENV: []%'
                 AND said LIKE '%--tools|%' AND said NOT LIKE '%skip-permissions%'"
        ),
        1
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 2);
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM issue WHERE archived = 0"),
        2
    );

    // The question and the proposed card both wait for the owner.
    let inbox = ok(&addr, &owner, "GET", "/api/v1/inbox", None).to_string();
    assert!(inbox.contains("Install the missing tool?"), "{inbox}");
    assert!(inbox.contains("coordinator_proposal"), "{inbox}");
    let proposed = ok(&addr, &owner, "GET", "/api/v1/projects/AA/issues/2", None);
    assert_eq!(proposed["assignee_id"], Value::Null, "{proposed}");
    let accept = "/api/v1/projects/AA/coordinator/proposals/2";
    for _ in 0..2 {
        ok(
            &addr,
            &owner,
            "PUT",
            accept,
            Some(json!({"accepted": true})),
        );
    }
    let (status, _) = call(
        &addr,
        &owner,
        "PUT",
        accept,
        Some(json!({"accepted": false})),
    );
    assert_eq!(status, 409);
    let inbox = ok(&addr, &owner, "GET", "/api/v1/inbox", None).to_string();
    assert!(!inbox.contains("coordinator_proposal"), "{inbox}");

    // After a restart a question is answered from what is stored.
    let notes = post(
        "/api/v1/projects/AA/documents",
        json!({"title": "Notes", "body": "NOTES-MARKER: importer first"}),
    )["id"]
        .clone();
    ok(
        &addr,
        &owner,
        "PUT",
        "/api/v1/projects/AA/notes",
        Some(json!({"document_id": notes})),
    );
    server.kill();
    drop(server);
    let mut server = start(&db);
    let addr = server.addr.clone();
    let question = "What is going on?\nFAKE-SAY: TOOL {\"tool\":\"retry_card\"}\n\
                    FAKE-SAY: TOOL {\"tool\":\"answer\",\"text\":\"The tool is missing.\"}";
    let asked = ok(
        &addr,
        &owner,
        "POST",
        CALLS,
        Some(json!({"question": question})),
    );
    assert_eq!(asked["state"], "queued", "{asked}");
    let answered = finished(&addr, &owner, 1);
    assert_eq!(answered["answer"], "The tool is missing.", "{answered}");
    assert_eq!(answered["outcome"][0]["done"], false, "{answered}");
    let message = answered["message"].as_str().expect("message");
    assert!(message.contains("NOTES-MARKER"), "{message}");
    assert!(message.contains("- AA-1: ask_owner"), "{message}");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 2);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM coordinator_call"), 2);
    server.kill();
    assert_checks_green(&db, "after the model calls");
}
