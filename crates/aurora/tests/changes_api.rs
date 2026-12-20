//! A task's change through the real binary: runs of the `fake_agent` example
//! that commit in a real temporary repository add revisions to the task's
//! change, REST and MCP read it under the task's access, and a kill between
//! the change and its events leaves nothing half written.
//! Needs `git` on PATH.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod common;
use common::harness::{Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);
const DIES: Duration = Duration::from_secs(30);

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

/// A repository with one commit on `main`, in a temporary folder of its own.
fn make_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("temp dir");
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir.path())
            .args(args)
            .output()
            .unwrap_or_else(|e| panic!("git must be installed and on PATH for this test: {e}"));
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.email", "tests@example.invalid"]);
    git(&["config", "user.name", "Tests"]);
    git(&["config", "commit.gpgsign", "false"]);
    std::fs::write(dir.path().join("README.md"), "hello\n").expect("write");
    git(&["add", "-A"]);
    git(&["commit", "-q", "-m", "first"]);
    dir
}

fn call(addr: &str, key: &str, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
    let reply = request(addr, key, method, path, body.as_ref(), None).expect("answered");
    let value = serde_json::from_str(reply.body.trim()).unwrap_or(Value::Null);
    (reply.status, value)
}

fn ok(addr: &str, key: &str, method: &str, path: &str, body: Option<Value>) -> Value {
    let (status, value) = call(addr, key, method, path, body);
    assert!(
        (200..300).contains(&status),
        "{method} {path}: {status} {value}"
    );
    value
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
    assert!(reply.get("error").is_none(), "{name}: {reply}");
    reply["result"].clone()
}

fn wait_for(what: &str, db: &Path, sql: &str, want: i64) {
    let started = Instant::now();
    loop {
        if count(db, sql) == want {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(40),
            "{what}: `{sql}` never became {want} (is {})",
            count(db, sql)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Project `key` with a type, one issue and the repository.
fn project(addr: &str, owner: &str, key: &str, repo: &Path) {
    ok(
        addr,
        owner,
        "POST",
        "/api/v1/projects",
        Some(json!({"key": key, "name": key})),
    );
    ok(
        addr,
        owner,
        "POST",
        &format!("/api/v1/projects/{key}/issue-types"),
        Some(json!({"name": "Task"})),
    );
    ok(
        addr,
        owner,
        "POST",
        &format!("/api/v1/projects/{key}/issues"),
        Some(json!({"title": "Change me"})),
    );
    ok(
        addr,
        owner,
        "PATCH",
        &format!("/api/v1/projects/{key}"),
        Some(json!({"repo_path": repo.display().to_string(), "base_branch": "main"})),
    );
}

/// An agent of `project` that writes `file` and commits; (agent id, its key).
fn agent(addr: &str, owner: &str, name: &str, project: &str, file: &str) -> (i64, String) {
    let made = ok(
        addr,
        owner,
        "POST",
        "/api/v1/agents",
        Some(
            json!({"name": name, "command": fake_agent().display().to_string(),
                    "args": ["--touch", file, "--commit"], "projects": [project],
                    "create_key": true}),
        ),
    );
    (
        made["agent"]["id"].as_i64().expect("agent id"),
        made["key"].as_str().expect("a key").to_string(),
    )
}

fn start(addr: &str, owner: &str, agent: i64, issue: &str) {
    ok(
        addr,
        owner,
        "POST",
        &format!("/api/v1/agents/{agent}/runs"),
        Some(json!({"issue": issue})),
    );
}

#[test]
fn runs_add_revisions_to_the_tasks_change_and_rest_and_mcp_read_it() {
    let repo = make_repo();
    let dir = tempfile::tempdir().expect("temp dir");
    let db = dir.path().join("aurora.db");
    let owner = bootstrap(&db);
    let mut server = Server::spawn(&db, None);
    server
        .wait_ready(READY)
        .unwrap_or_else(|why| panic!("the server did not start: {why}"));
    let a = server.addr.clone();
    project(&a, &owner, "AA", repo.path());
    project(&a, &owner, "BB", repo.path());

    let path = "/api/v1/projects/AA/issues/1/change";
    assert_eq!(ok(&a, &owner, "GET", path, None), json!({"change": null}));
    let none = tool(&a, &owner, "get_change", json!({"issue": "AA-1"}));
    assert_eq!(none["isError"], false, "{none}");
    assert_eq!(none["structuredContent"]["change"], Value::Null);

    // Two agents, so the two commits differ.
    let (first_agent, _) = agent(&a, &owner, "first", "AA", "one.txt");
    let (second_agent, _) = agent(&a, &owner, "second", "AA", "two.txt");
    let (_, other_key) = agent(&a, &owner, "other", "BB", "x.txt");

    start(&a, &owner, first_agent, "AA-1");
    wait_for(
        "first run",
        &db,
        "SELECT COUNT(*) FROM run WHERE status = 'succeeded'",
        1,
    );
    let one = ok(&a, &owner, "GET", path, None)["change"].clone();
    assert_eq!(one["provider"], "git", "{one}");
    assert_eq!(one["state"], "open");
    assert_eq!(one["number"], 1);
    let revisions = one["revisions"].as_array().expect("revisions");
    assert_eq!(revisions.len(), 1, "{one}");
    let first_run = count(&db, "SELECT MIN(id) FROM run");
    assert_eq!(revisions[0]["run_id"], first_run);
    assert_eq!(
        one["identifier"],
        format!("aurora/AA-1-run{first_run}"),
        "{one}"
    );
    let head = revisions[0]["revision"].as_str().expect("a revision");
    let kept = ok(
        &a,
        &owner,
        "GET",
        &format!("/api/v1/runs/{first_run}"),
        None,
    );
    assert_eq!(kept["outcome_detail"]["repo"]["after"]["head"], head);
    assert_eq!(revisions[0]["files"], json!(["one.txt"]));

    start(&a, &owner, second_agent, "AA-1");
    wait_for(
        "second run",
        &db,
        "SELECT COUNT(*) FROM run WHERE status = 'succeeded'",
        2,
    );
    let two = ok(&a, &owner, "GET", path, None)["change"].clone();
    assert_eq!(two["id"], one["id"], "the same change");
    let revisions = two["revisions"].as_array().expect("revisions");
    assert_eq!(revisions.len(), 2, "{two}");
    assert_eq!(revisions[0], one["revisions"][0], "the first never changes");
    assert_ne!(revisions[1]["revision"], revisions[0]["revision"]);
    assert_eq!(revisions[1]["files"], json!(["two.txt"]));

    let read = tool(&a, &owner, "get_change", json!({"issue": "AA-1"}));
    assert_eq!(read["isError"], false, "{read}");
    assert_eq!(read["structuredContent"]["change"], two);
    let text = read["content"][0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("2 revision"), "{text}");

    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'change.created'"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'change.revision_added'"
        ),
        2
    );

    // A key of project BB may not read project AA's task, by either door.
    let (status, _) = call(&a, &other_key, "GET", path, None);
    assert!(matches!(status, 403 | 404), "{status}");
    let refused = tool(&a, &other_key, "get_change", json!({"issue": "AA-1"}));
    assert_eq!(refused["isError"], true, "{refused}");
    let (status, _) = call(
        &a,
        &owner,
        "GET",
        "/api/v1/projects/AA/issues/9/change",
        None,
    );
    assert_eq!(status, 404);

    assert_checks_green(&db, "after two runs");
    server.kill();
}

/// Killed after the change and its revision are written and before their
/// events: the whole end of the run is rolled back, so after the restart
/// there is no change, no revision and no change event, the run is
/// interrupted once, and `aurora check` passes.
#[test]
fn a_crash_between_the_change_and_its_events_leaves_no_half_state() {
    let point = "change_mid_write";
    let repo = make_repo();
    let dir = tempfile::tempdir().expect("temp dir");
    let db = dir.path().join("aurora.db");
    let owner = bootstrap(&db);

    let mut armed = Server::spawn(&db, Some(&format!("{point}:1")));
    armed
        .wait_ready(READY)
        .unwrap_or_else(|why| panic!("the armed server did not start: {why}"));
    let a = armed.addr.clone();
    project(&a, &owner, "AA", repo.path());
    let (id, _) = agent(&a, &owner, "bot", "AA", "one.txt");
    start(&a, &owner, id, "AA-1");
    let status = armed
        .wait_exit(DIES)
        .unwrap_or_else(|| panic!("the server did not die:\n{}", armed.log_text()));
    assert!(!status.success(), "exited cleanly");
    drop(armed);

    let nothing = |when: &str| {
        for sql in [
            "SELECT COUNT(*) FROM change",
            "SELECT COUNT(*) FROM change_revision",
            "SELECT COUNT(*) FROM event WHERE kind LIKE 'change.%'",
        ] {
            assert_eq!(count(&db, sql), 0, "{when}: {sql}");
        }
    };
    nothing("after the crash");
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'run.finished'"
        ),
        0,
        "the end of the run went with it"
    );
    assert_checks_green(&db, "after the crash, before the restart");

    let mut server = Server::spawn(&db, None);
    server
        .wait_ready(READY)
        .unwrap_or_else(|why| panic!("the restart failed: {why}"));
    wait_for(
        point,
        &db,
        "SELECT COUNT(*) FROM run WHERE status = 'interrupted' AND error = 'server restarted'",
        1,
    );
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 1, "no second run");
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'run.finished'"
        ),
        1,
        "one finish event"
    );
    nothing("after the restart");
    assert_eq!(
        ok(
            &server.addr,
            &owner,
            "GET",
            "/api/v1/projects/AA/issues/1/change",
            None
        ),
        json!({"change": null})
    );
    assert_checks_green(&db, "after the restart");
    server.kill();
}
