//! A task's change through the real binary: runs of the `fake_agent` example
//! that commit in a real temporary repository add revisions to the task's
//! change, REST and MCP read it under the task's access, and a kill between
//! the change and its events leaves nothing half written.
//! Needs `git` on PATH.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::common;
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
    agent_with(addr, owner, name, project, &["--touch", file, "--commit"])
}

/// An agent of `project` run with `args`; (agent id, its key).
fn agent_with(addr: &str, owner: &str, name: &str, project: &str, args: &[&str]) -> (i64, String) {
    let made = ok(
        addr,
        owner,
        "POST",
        "/api/v1/agents",
        Some(
            json!({"name": name, "command": fake_agent().display().to_string(),
                    "args": args, "projects": [project],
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
    assert_eq!(
        ok(&a, &owner, "GET", path, None),
        json!({"change": null, "integration": null, "integration_allowed": false})
    );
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
    // The second run went on from the first, measured from the same base.
    assert_eq!(revisions[1]["files"], json!(["one.txt", "two.txt"]));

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

/// The page at `path` read with `key`, as a browser would get it.
fn page(addr: &str, key: &str, path: &str) -> String {
    let reply = request(addr, key, "GET", path, None, None).expect("answered");
    assert_eq!(reply.status, 200, "{path}: {}", reply.body);
    reply.body
}

fn file<'a>(list: &'a Value, path: &str) -> &'a Value {
    list.as_array()
        .and_then(|files| files.iter().find(|f| f["path"] == path))
        .unwrap_or_else(|| panic!("{path} is not in {list}"))
}

/// Two runs give two revisions; the files of each, the diff between them,
/// a binary and an oversized file, and a file with hostile content, through
/// REST, MCP and the task's Changes tab.
#[test]
fn the_diff_between_two_revisions_through_rest_mcp_and_the_changes_tab() {
    let repo = make_repo();
    let fixtures = tempfile::tempdir().expect("temp dir");
    let hostile = fixtures.path().join("hostile.html");
    std::fs::write(
        &hostile,
        "<script>alert(\"x\")</script>\n<img src=x onerror=alert(1)>\n",
    )
    .expect("write");
    let blob = fixtures.path().join("blob.bin");
    std::fs::write(&blob, [0u8, 159, 146, 150, 0, 1, 2, 255]).expect("write");
    let big = fixtures.path().join("big.txt");
    let text: String = (0..50_000).map(|n| format!("line {n}\n")).collect();
    std::fs::write(&big, text).expect("write");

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
    let (_, other_key) = agent(&a, &owner, "other", "BB", "x.txt");

    let empty = page(&a, &owner, "/p/AA/1/changes");
    assert!(empty.contains("No change yet"), "{empty}");
    let (status, _) = call(
        &a,
        &owner,
        "GET",
        "/api/v1/projects/AA/issues/1/change/diff",
        None,
    );
    assert_eq!(status, 404, "no change yet");

    let hostile_arg = hostile.display().to_string();
    let (first, _) = agent_with(
        &a,
        &owner,
        "first",
        "AA",
        &["--copy", &hostile_arg, "--touch", "one.txt", "--commit"],
    );
    let (blob_arg, big_arg) = (blob.display().to_string(), big.display().to_string());
    let (second, _) = agent_with(
        &a,
        &owner,
        "second",
        "AA",
        &[
            "--copy", &blob_arg, "--copy", &big_arg, "--touch", "two.txt", "--commit",
        ],
    );
    start(&a, &owner, first, "AA-1");
    wait_for(
        "first run",
        &db,
        "SELECT COUNT(*) FROM run WHERE status = 'succeeded'",
        1,
    );
    // Started fresh, so that the two revisions diverge.
    ok(
        &a,
        &owner,
        "POST",
        &format!("/api/v1/agents/{second}/runs"),
        Some(json!({"issue": "AA-1", "fresh": true})),
    );
    wait_for(
        "second run",
        &db,
        "SELECT COUNT(*) FROM run WHERE status = 'succeeded'",
        2,
    );

    let change = ok(
        &a,
        &owner,
        "GET",
        "/api/v1/projects/AA/issues/1/change",
        None,
    )["change"]
        .clone();
    let revisions = change["revisions"].as_array().expect("revisions");
    assert_eq!(revisions.len(), 2, "{change}");
    let (r1, r2) = (
        revisions[0]["revision"].as_str().expect("id").to_string(),
        revisions[1]["revision"].as_str().expect("id").to_string(),
    );
    assert!(revisions[0]["base"].is_string(), "{change}");
    assert_eq!(revisions[0]["remote"], false);

    // The files of each revision against its run's base.
    let base = "/api/v1/projects/AA/issues/1/change";
    let newest = ok(&a, &owner, "GET", &format!("{base}/files"), None)["files"].clone();
    assert_eq!(newest["to"], r2.as_str());
    assert_eq!(newest["from_label"], "base");
    let two = file(&newest["files"], "two.txt");
    assert_eq!(
        (
            two["status"].clone(),
            two["added"].clone(),
            two["removed"].clone()
        ),
        (json!("added"), json!(1), json!(0))
    );
    assert!(two.get("patch").is_none(), "a summary has no patch: {two}");
    let bin = file(&newest["files"], "blob.bin");
    assert_eq!(
        (bin["binary"].clone(), bin["added"].clone()),
        (json!(true), Value::Null)
    );
    assert_eq!(file(&newest["files"], "big.txt")["added"], 50_000);
    let older = ok(
        &a,
        &owner,
        "GET",
        &format!("{base}/files?revision={r1}"),
        None,
    )["files"]
        .clone();
    let names: Vec<&str> = older["files"]
        .as_array()
        .expect("files")
        .iter()
        .filter_map(|f| f["path"].as_str())
        .collect();
    assert_eq!(names, ["hostile.html", "one.txt"]);

    // The diff between the two revisions.
    let diff = ok(
        &a,
        &owner,
        "GET",
        &format!("{base}/diff?from={r1}&to={r2}"),
        None,
    )["diff"]
        .clone();
    assert_eq!(
        (diff["from"].clone(), diff["to"].clone()),
        (json!(r1), json!(r2))
    );
    // Both runs wrote the same text, so the provider sees a move.
    let moved = file(&diff["files"], "two.txt");
    assert_eq!(
        (moved["status"].clone(), moved["from"].clone()),
        (json!("renamed"), json!("one.txt"))
    );
    let gone = file(&diff["files"], "hostile.html");
    assert_eq!(gone["status"], "deleted");
    assert!(
        gone["patch"]
            .as_str()
            .is_some_and(|p| p.contains("-<script>")),
        "{gone}"
    );
    let bin = file(&diff["files"], "blob.bin");
    assert_eq!(
        (bin["note"].clone(), bin.get("patch")),
        (json!("binary"), None)
    );
    let large = file(&diff["files"], "big.txt");
    assert_eq!(
        (large["note"].clone(), large.get("patch")),
        (json!("too_large"), None)
    );
    assert_eq!(large["added"], 50_000, "the counts stay whole");
    assert_eq!(diff["truncated"], true);
    let again = ok(
        &a,
        &owner,
        "GET",
        &format!("{base}/diff?from={r1}&to={r2}"),
        None,
    )["diff"]
        .clone();
    assert_eq!(again, diff, "a repeat gives the same");

    let (status, _) = call(
        &a,
        &owner,
        "GET",
        &format!("{base}/diff?from=nope&to={r2}"),
        None,
    );
    assert_eq!(status, 422);

    let read = tool(
        &a,
        &owner,
        "get_change_diff",
        json!({"issue": "AA-1", "from": r1, "to": r2}),
    );
    assert_eq!(read["isError"], false, "{read}");
    assert_eq!(read["structuredContent"]["diff"], diff);
    let read = tool(
        &a,
        &owner,
        "get_change_files",
        json!({"issue": "AA-1", "revision": r1}),
    );
    assert_eq!(read["structuredContent"]["files"], older);

    // Another project's key reads neither.
    let (status, _) = call(&a, &other_key, "GET", &format!("{base}/diff"), None);
    assert!(matches!(status, 403 | 404), "{status}");
    let refused = tool(&a, &other_key, "get_change_diff", json!({"issue": "AA-1"}));
    assert_eq!(refused["isError"], true, "{refused}");

    // The task page links its Changes tab; the tab shows both revisions,
    // the summary and the diff, with the file text escaped.
    let task = page(&a, &owner, "/p/AA/1");
    assert!(task.contains("href=\"/p/AA/1/changes\""), "the tab link");
    let tab = page(&a, &owner, &format!("/p/AA/1/changes?from={r1}&to={r2}"));
    for want in [
        "Revision 1",
        "Revision 2",
        "hostile.html",
        "two.txt",
        "&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;",
        "Binary file, not shown.",
        "Too large to show here.",
        "class=\"diff-scroll\"",
        "<details class=\"diff-file\"",
        "method=\"get\"",
    ] {
        assert!(tab.contains(want), "{want} missing");
    }
    for unwanted in ["<script>alert", "<img src=x", " style=\""] {
        assert!(!tab.contains(unwanted), "{unwanted} present");
    }
    let default = page(&a, &owner, "/p/AA/1/changes");
    assert!(
        default.contains("From the base of the run to revision 2"),
        "{default}"
    );

    assert_checks_green(&db, "after the diffs");
    server.kill();
}

/// The diff's box scrolls sideways and the page does not widen, at 390px
/// as at full width: nothing in the rules for it depends on the width.
#[test]
fn the_diff_scrolls_inside_its_box_at_any_width() {
    let css = include_str!("../assets/app.css").replace('\r', "");
    let rule = |marker: &str| {
        let at = css.find(marker).unwrap_or_else(|| panic!("{marker}"));
        css[at..at + css[at..].find('}').expect("closes")].to_string()
    };
    let scroll = rule("\n.diff-scroll {");
    assert!(scroll.contains("overflow-x: auto") && scroll.contains("max-width: 100%"));
    assert!(rule("\n.diff {").contains("white-space: pre"));
    assert!(rule("\n.changes-page,\n.diff-file {").contains("min-width: 0"));
    assert!(rule("\n\n.diff-file {").contains("overflow: hidden"));
    let tabs = rule("\n.settings-tabs {");
    assert!(tabs.contains("overflow-x: auto") && tabs.contains("overflow-y: hidden"));
    assert!(!rule("\n.settings-tabs a {").contains("margin-bottom"));
}

/// Killed after the change and its revision are written and before their
/// events: the whole end of the run is rolled back. The restart marks the run
/// interrupted once, then reads its kept working copy and records the change,
/// the revision and their events together. `aurora check` passes throughout.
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

    for sql in [
        "SELECT COUNT(*) FROM change",
        "SELECT COUNT(*) FROM change_revision",
        "SELECT COUNT(*) FROM event WHERE kind LIKE 'change.%'",
    ] {
        assert_eq!(count(&db, sql), 0, "after the crash: {sql}");
    }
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
    for sql in [
        "SELECT COUNT(*) FROM change",
        "SELECT COUNT(*) FROM change_revision",
        "SELECT COUNT(*) FROM event WHERE kind = 'change.created'",
        "SELECT COUNT(*) FROM event WHERE kind = 'change.revision_added'",
        "SELECT COUNT(*) FROM change_revision v JOIN run r ON r.id = v.run_id
         WHERE r.status = 'interrupted'",
    ] {
        assert_eq!(count(&db, sql), 1, "after the restart: {sql}");
    }
    let found = ok(
        &server.addr,
        &owner,
        "GET",
        "/api/v1/projects/AA/issues/1/change",
        None,
    );
    assert_eq!(found["change"]["state"], "open", "{found}");
    assert_checks_green(&db, "after the restart");
    server.kill();
}
