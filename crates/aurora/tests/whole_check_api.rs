//! A card with subtasks in the real server: it is completed by a check of the
//! whole that Aurora starts by itself, with the fake agent as the checker.

use crate::common;

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use common::harness::{Server, assert_checks_green, bootstrap, request};

const READY: Duration = Duration::from_secs(60);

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

fn ok(addr: &str, key: &str, method: &str, path: &str, body: Option<Value>) -> Value {
    let reply = request(addr, key, method, path, body.as_ref(), None).expect("answered");
    let json = serde_json::from_str(reply.body.trim()).unwrap_or(Value::Null);
    assert!(
        (200..300).contains(&reply.status),
        "{method} {path}: {} {json}",
        reply.status
    );
    json
}

fn wait<T>(what: &str, mut found: impl FnMut() -> Option<T>) -> T {
    let waiting = Instant::now();
    loop {
        if let Some(value) = found() {
            return value;
        }
        assert!(waiting.elapsed() < READY, "{what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn a_finished_tree_is_checked_as_a_whole_without_a_person_starting_it() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = Server::spawn(&db, None);
    server.wait_ready(READY).expect("ready");
    let addr = server.addr.clone();
    let get = |path: &str| ok(&addr, &owner, "GET", path, None);
    let post = |path: &str, body: Value| ok(&addr, &owner, "POST", path, Some(body));
    post("/api/v1/projects", json!({"key": "AA", "name": "A"}));
    let kind = post("/api/v1/projects/AA/issue-types", json!({"name": "Task"}));
    let made = post(
        "/api/v1/agents",
        json!({"name": "bot", "command": fake_agent().display().to_string(),
               "args": ["--say", "PLAN_OK"], "projects": ["AA"]}),
    );
    let user = made["user_id"]
        .as_i64()
        .or(made["agent"]["user_id"].as_i64())
        .expect("user id");
    let add = |title: &str, parent: Option<i64>| {
        post(
            "/api/v1/projects/AA/issues",
            json!({"title": title, "type_id": kind["id"], "parent": parent}),
        );
    };
    let finished = |count: usize| {
        let runs = get("/api/v1/runs");
        let runs = runs.as_array().expect("runs");
        let over = |run: &Value| run["status"] == "succeeded";
        (runs.len() == count && runs.iter().all(over)).then(|| runs.clone())
    };
    let build = |number: i64| {
        ok(
            &addr,
            &owner,
            "PATCH",
            &format!("/api/v1/projects/AA/issues/{number}"),
            Some(json!({"assignee_id": user})),
        );
    };
    let columns = get("/api/v1/projects/AA/columns");
    let done = columns
        .as_array()
        .expect("columns")
        .iter()
        .find(|c| c["state_type"] == "completed")
        .expect("a completed column")["id"]
        .clone();
    let complete = |number: i64| {
        post(
            &format!("/api/v1/projects/AA/issues/{number}/move"),
            json!({"column_id": done}),
        );
    };
    let is_done =
        |number: i64| get(&format!("/api/v1/projects/AA/issues/{number}"))["column_id"] == done;

    add("A small fix", None);
    add("Its one part", Some(1));
    build(2);
    wait("the part was not built", || finished(1));
    complete(2);
    assert!(is_done(1), "one task needs no check of the whole");

    add("The feature", None);
    add("Its first part", Some(3));
    add("Its second part", Some(3));
    build(4);
    build(5);
    wait("the parts were not built", || finished(3));
    complete(4);
    complete(5);

    let runs = wait("the whole was not checked", || finished(4));
    assert!(runs.iter().any(|run| run["issue_number"] == 3), "{runs:?}");
    assert!(!runs.iter().any(|run| run["issue_number"] == 1), "{runs:?}");
    wait("the passed check did not complete the card", || {
        is_done(3).then_some(())
    });
    server.kill();
    assert_checks_green(&db, "after the check of the whole");
}
