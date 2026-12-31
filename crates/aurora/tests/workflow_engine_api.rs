//! The workflow engine against the real binary and the fake agent: a chain of
//! three nodes, and a kill of the server in the middle of it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::common;
use common::harness::{Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);
const ENGINE: &[(&str, &str)] = &[("AURORA_WORKFLOW_ENGINE", "1")];

fn start(db: &Path, failpoint: Option<&str>) -> Server {
    let mut server = Server::spawn_with(db, failpoint, ENGINE);
    server.wait_ready(READY).expect("ready");
    server
}

fn ok(addr: &str, key: &str, method: &str, path: &str, body: Option<Value>) -> Value {
    let reply = request(addr, key, method, path, body.as_ref(), None).expect("answered");
    assert!(
        (200..300).contains(&reply.status),
        "{method} {path}: {} {}",
        reply.status,
        reply.body
    );
    serde_json::from_str(reply.body.trim()).unwrap_or(Value::Null)
}

fn fake_agent() -> PathBuf {
    let bin = PathBuf::from(common::harness::BIN);
    let name = format!("fake_agent{}", std::env::consts::EXE_SUFFIX);
    let path = bin.parent().expect("a folder").join("examples").join(name);
    assert!(
        path.exists(),
        "build the examples first: {}",
        path.display()
    );
    path
}

/// A project, three agents, and an enabled workflow: a new card starts `a`,
/// whose success starts `b`, whose success starts `c`.
fn chain(addr: &str, owner: &str) {
    project(addr, owner, &["a-bot", "b-bot", "c-bot"]);
    let node = |key: &str| {
        json!({"key": key, "role": key, "agent": format!("{key}-bot"),
               "message": format!("You are step {key}.")})
    };
    // The first node also asks for a context that does not exist yet.
    let mut first = node("a");
    first["context"] = json!("steps");
    first["create_context"] = json!(true);
    let next = |key: &str, from: &str, to: &str| {
        json!({"key": key, "from": from, "to": to, "on": "run.finished",
               "condition": {"field": "run_outcome", "op": "eq", "value": "success"},
               "action": {"kind": "start_node"}, "settle_seconds": 0})
    };
    enable(
        addr,
        owner,
        json!({
            "name": "chain",
            "budget": {"max_runs_per_day": 20},
            "nodes": [first, node("b"), node("c")],
            "links": [
                {"key": "start", "on": "issue.created", "action": {"kind": "start_node"},
                 "to": "a", "settle_seconds": 0},
                next("then-b", "a", "b"),
                next("then-c", "b", "c"),
            ],
        }),
    );
}

/// Project TRK with its agents, all the fake one.
fn project(addr: &str, owner: &str, agents: &[&str]) {
    ok(
        addr,
        owner,
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "TRK", "name": "Tracker"})),
    );
    ok(
        addr,
        owner,
        "POST",
        "/api/v1/projects/TRK/issue-types",
        Some(json!({"name": "Task"})),
    );
    for name in agents {
        ok(
            addr,
            owner,
            "POST",
            "/api/v1/agents",
            Some(
                json!({"name": name, "command": fake_agent().display().to_string(),
                        "args": ["--say", "FINISHED"], "projects": ["TRK"]}),
            ),
        );
    }
}

/// Stores the workflow `chain` and turns it on.
fn enable(addr: &str, owner: &str, definition: Value) {
    ok(
        addr,
        owner,
        "POST",
        "/api/v1/projects/TRK/workflows",
        Some(json!({"definition": definition})),
    );
    ok(
        addr,
        owner,
        "POST",
        "/api/v1/projects/TRK/workflows/chain/enable",
        None,
    );
}

fn card(addr: &str, owner: &str) {
    let columns = ok(addr, owner, "GET", "/api/v1/projects/TRK/columns", None);
    let column = columns[0]["id"].as_i64().expect("a column");
    ok(
        addr,
        owner,
        "POST",
        "/api/v1/projects/TRK/issues",
        Some(json!({"title": "one", "column_id": column})),
    );
}

fn wait_for(db: &Path, sql: &str, want: i64) {
    let until = Instant::now() + Duration::from_secs(60);
    while Instant::now() < until {
        if count(db, sql) == want {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("{sql} never reached {want}, it is {}", count(db, sql));
}

const SUCCEEDED: &str = "SELECT COUNT(*) FROM run WHERE outcome = 'success'";

/// Three runs, one per node, in order, each with its markers and message.
fn assert_chain(db: &Path) {
    assert_eq!(count(db, "SELECT COUNT(*) FROM run"), 3);
    for (round, node) in [(1, "a"), (2, "b"), (3, "c")] {
        let sql = format!(
            "SELECT COUNT(*) FROM run WHERE workflow_node = '{node}' AND workflow_round = {round}
             AND id = {round} AND message LIKE '%You are step {node}.%'"
        );
        assert_eq!(count(db, &sql), 1, "node {node}");
    }
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM run r JOIN agent_context c ON c.id = r.context_id
             WHERE r.workflow_node = 'a' AND c.name = 'steps'"
        ),
        1
    );
    assert_eq!(
        count(
            db,
            "SELECT COUNT(*) FROM workflow_firing WHERE state = 'fired'"
        ),
        3
    );
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git on PATH");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn the_next_node_gets_the_commit_of_the_node_before() {
    let repo = tempfile::tempdir().expect("a folder");
    let dir = repo.path();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.email", "tests@example.invalid"]);
    git(dir, &["config", "user.name", "Tests"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
    git(
        dir,
        &["commit", "-q", "--allow-empty", "-m", "first commit"],
    );

    let data = tempfile::tempdir().expect("a folder");
    let db = data.path().join("t.db");
    let owner = bootstrap(&db);
    let server = start(&db, None);
    let addr = server.addr.clone();
    project(&addr, &owner, &[]);
    ok(
        &addr,
        &owner,
        "PATCH",
        "/api/v1/projects/TRK",
        Some(json!({"repo_path": dir.display().to_string(), "base_branch": "main"})),
    );
    for (name, file) in [("build-bot", "built.txt"), ("check-bot", "checked.txt")] {
        ok(
            &addr,
            &owner,
            "POST",
            "/api/v1/agents",
            Some(
                json!({"name": name, "command": fake_agent().display().to_string(),
                        "args": ["--touch", file, "--commit", "--say", "FINISHED"], "projects": ["TRK"]}),
            ),
        );
    }
    enable(
        &addr,
        &owner,
        json!({
            "name": "chain",
            "budget": {"max_runs_per_day": 5},
            "nodes": [
                {"key": "build", "role": "build", "agent": "build-bot"},
                {"key": "check", "role": "check", "agent": "check-bot"},
            ],
            "links": [
                {"key": "start", "on": "issue.created", "action": {"kind": "start_node"},
                 "to": "build", "settle_seconds": 0},
                {"key": "then-check", "from": "build", "to": "check", "on": "run.finished",
                 "condition": {"field": "run_outcome", "op": "eq", "value": "success"},
                 "action": {"kind": "start_node"}, "settle_seconds": 0},
            ],
        }),
    );
    card(&addr, &owner);
    wait_for(&db, SUCCEEDED, 2);

    // The checker's own commit sits on top of the builder's.
    let built = git(
        dir,
        &[
            "log",
            "--all",
            "--format=%H",
            "--diff-filter=A",
            "--",
            "built.txt",
        ],
    );
    let checked = git(
        dir,
        &[
            "log",
            "--all",
            "--format=%H",
            "--diff-filter=A",
            "--",
            "checked.txt",
        ],
    );
    assert_eq!(git(dir, &["rev-parse", &format!("{checked}^")]), built);

    let message = |node: &str| {
        let run = count(
            &db,
            &format!("SELECT id FROM run WHERE workflow_node = '{node}'"),
        );
        let found = ok(&addr, &owner, "GET", &format!("/api/v1/runs/{run}"), None);
        found["message"].as_str().expect("a message").to_string()
    };
    let first = message("build");
    assert!(
        first.contains("step \"build\" of workflow \"chain\" (link \"start\")"),
        "{first}"
    );
    let second = message("check");
    assert!(
        second.contains("step \"check\" of workflow \"chain\" (link \"then-check\")"),
        "{second}"
    );
    assert!(
        second.contains(&format!(
            "({}, made by build-bot in run 1, 1 file(s) changed)",
            &built[..12]
        )),
        "{second}"
    );
    assert!(!second.contains("A person started you"), "{second}");
}

/// The real runner starts the run of a `start_agent` block, with its message
/// and a context it makes, also with the engine off.
#[test]
fn a_start_agent_block_runs_an_agent_through_the_runner() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = Server::spawn_with(&db, None, &[]);
    server.wait_ready(READY).expect("ready");
    project(&server.addr, &owner, &["a-bot"]);
    enable(
        &server.addr,
        &owner,
        json!({
            "name": "chain",
            "budget": {"max_runs_per_day": 5},
            "links": [{"key": "go", "on": "issue.created", "settle_seconds": 0,
                       "action": {"kind": "start_agent", "agent": "a-bot", "context": "new",
                                  "message": "Look at {{issue.title}}."}}],
        }),
    );
    card(&server.addr, &owner);
    wait_for(&db, SUCCEEDED, 1);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM run r JOIN agent_context c ON c.id = r.context_id
             WHERE c.name = 'new'"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM run WHERE workflow_link = 'go' AND workflow_node IS NULL
               AND message LIKE '%Look at one.%'"
        ),
        1
    );
    drop(server);
    assert_checks_green(&db, "after a start_agent block");
}

#[test]
fn a_three_node_chain_runs_in_order() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let server = start(&db, None);
    chain(&server.addr, &owner);
    card(&server.addr, &owner);
    wait_for(&db, SUCCEEDED, 3);
    std::thread::sleep(Duration::from_millis(1000));
    assert_chain(&db);
    assert_activity(&server.addr, &owner);
    assert_visible(&server.addr, &owner);
    drop(server);
    assert_checks_green(&db, "after the chain");
}

/// The chain's activity over HTTP and MCP: newest first, paged, and only for
/// whoever may read the workflow.
fn assert_activity(addr: &str, owner: &str) {
    const PATH: &str = "/api/v1/projects/TRK/workflows/chain/activity";
    let all = ok(addr, owner, "GET", PATH, None);
    let all = all.as_array().expect("a list");
    assert_eq!(all.len(), 3, "{all:?}");
    for (entry, (run, link)) in all.iter().zip([(3, "then-c"), (2, "then-b"), (1, "start")]) {
        assert_eq!(entry["link"], link, "{entry}");
        assert_eq!(entry["run_id"], run, "{entry}");
        assert_eq!(entry["state"], "fired", "{entry}");
        assert_eq!(entry["issue"], "TRK-1", "{entry}");
        assert_eq!(entry["version"], 1, "{entry}");
        assert_eq!(entry["marker"], Value::Null, "{entry}");
        assert!(entry["decided"].is_i64(), "{entry}");
    }
    assert_eq!(
        all[2]["action"], "start a run of agent a-bot (node a)",
        "{all:?}"
    );
    let older = format!("{PATH}?before={}&limit=1", all[0]["id"]);
    assert_eq!(ok(addr, owner, "GET", &older, None), json!([all[1]]));

    let agent = ok(
        addr,
        owner,
        "POST",
        "/api/v1/agents",
        Some(
            json!({"name": "reader-bot", "command": "x", "projects": ["TRK"],
                    "on_assign": false, "on_mention": false, "create_key": true}),
        ),
    );
    let key = agent["key"].as_str().expect("a key");
    let refused = request(addr, key, "GET", PATH, None, None).expect("answered");
    assert_eq!(refused.status, 403, "{}", refused.body);
    let unknown = "/api/v1/projects/TRK/workflows/none/activity";
    let missing = request(addr, owner, "GET", unknown, None, None).expect("answered");
    assert_eq!(missing.status, 404, "{}", missing.body);

    let tool = |key: &str| {
        ok(
            addr,
            key,
            "POST",
            "/mcp",
            Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": {"name": "list_workflow_activity",
                                   "arguments": {"project": "TRK", "name": "chain",
                                                 "limit": 2}}})),
        )
    };
    let reply = tool(owner);
    let page = &reply["result"]["structuredContent"];
    assert_eq!(page["firings"], json!([all[0], all[1]]), "{reply}");
    assert_eq!(page["next_before"], all[1]["id"], "{reply}");
    let reply = tool(key);
    assert_eq!(reply["result"]["isError"], true, "{reply}");
}

/// What the API and the pages say about the chain's runs, also after the
/// workflow is deleted.
fn assert_visible(addr: &str, owner: &str) {
    let step = json!({"workflow_id": 1, "workflow": "chain", "version": 1,
                      "node": "b", "link": "then-b", "round": 2});
    let run = ok(addr, owner, "GET", "/api/v1/runs/2", None);
    assert_eq!(run["workflow_step"], step);
    let listed = ok(addr, owner, "GET", "/api/v1/runs?issue=TRK-1", None);
    assert!(
        listed.to_string().contains("\"link\":\"then-b\""),
        "{listed}"
    );

    // The card is where its latest run of the workflow is.
    let issue = ok(addr, owner, "GET", "/api/v1/projects/TRK/issues/1", None);
    assert_eq!(
        issue["workflow_steps"],
        json!([{"run_id": 3, "workflow_id": 1, "workflow": "chain", "version": 1,
                "node": "c", "link": "then-c", "round": 3}])
    );

    let page = |path: &str| {
        let reply = request(addr, owner, "GET", path, None, None).expect("answered");
        assert_eq!(reply.status, 200, "{path}: {}", reply.body);
        reply.body
    };
    let started = "Started by workflow chain: node b via link then-b (round 2)";
    let body = page("/p/TRK/runs/2");
    assert!(body.contains(started), "{body}");
    let body = page("/p/TRK/1");
    assert!(
        body.contains(
            "Workflow chain: at node c, started by link then-c \
             (<a href=\"/p/TRK/runs/3\">run 3</a>)"
        ),
        "{body}"
    );
    assert_eq!(body.matches("at node").count(), 1, "{body}");

    ok(
        addr,
        owner,
        "DELETE",
        "/api/v1/projects/TRK/workflows/chain",
        None,
    );
    let run = ok(addr, owner, "GET", "/api/v1/runs/2", None);
    assert_eq!(run["workflow_step"]["workflow"], Value::Null);
    assert_eq!(run["workflow_step"]["node"], "b");
    let body = page("/p/TRK/runs/2");
    assert!(
        body.contains("Started by a deleted workflow: node b via link then-b (round 2)"),
        "{body}"
    );
    let body = page("/p/TRK/1");
    assert!(body.contains("A deleted workflow: at node c"), "{body}");
}

#[test]
fn a_kill_while_paused_leaves_it_paused_and_resume_acts_once() {
    const PENDING: &str = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'pending'";
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = start(&db, None);
    chain(&server.addr, &owner);
    let paused = ok(
        &server.addr,
        &owner,
        "POST",
        "/api/v1/projects/TRK/workflows/chain/pause",
        Some(json!({"reason": "replanning"})),
    );
    assert_eq!(paused["workflow"]["paused"]["reason"], "replanning");
    card(&server.addr, &owner);
    wait_for(&db, PENDING, 1);
    server.kill();
    assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 0);

    let server = start(&db, None);
    let path = "/api/v1/projects/TRK/workflows/chain";
    let shown = ok(&server.addr, &owner, "GET", path, None);
    assert_eq!(shown["paused"]["reason"], "replanning", "{shown}");
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 0);
    let resumed = ok(
        &server.addr,
        &owner,
        "POST",
        &format!("{path}/resume"),
        None,
    );
    assert_eq!(resumed["workflow"]["paused"], Value::Null, "{resumed}");
    assert_eq!(resumed["held"][0]["issue"], "TRK-1", "{resumed}");
    wait_for(&db, SUCCEEDED, 3);
    assert_chain(&db);
    drop(server);
    assert_checks_green(&db, "after a kill while paused");
}

/// A new card asks a person before it starts `a`.
fn gated(addr: &str, owner: &str) {
    project(addr, owner, &["a-bot"]);
    enable(
        addr,
        owner,
        json!({
            "name": "chain",
            "budget": {"max_runs_per_day": 20},
            "nodes": [{"key": "a", "role": "a", "agent": "a-bot"}],
            "links": [{"key": "start", "on": "issue.created", "action": {"kind": "start_node"},
                       "to": "a", "requires_confirmation": true, "settle_seconds": 0}],
        }),
    );
}

const WAITING: &str = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'waiting'";
const FIRING: &str = "SELECT COALESCE(MAX(id), 0) FROM workflow_firing";

#[test]
fn only_a_person_confirms_and_a_repeated_request_changes_nothing() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let server = start(&db, None);
    let addr = server.addr.as_str();
    gated(addr, &owner);
    let agent = ok(
        addr,
        &owner,
        "POST",
        "/api/v1/agents",
        Some(
            json!({"name": "other-bot", "command": "agent", "projects": ["TRK"],
                    "create_key": true}),
        ),
    );
    let extension = ok(
        addr,
        &owner,
        "POST",
        "/api/v1/extensions",
        Some(
            json!({"name": "helper", "version": "1.0.0", "api_version": 1,
                    "permissions": ["workflows.manage", "issues.write"]}),
        ),
    );
    ok(
        addr,
        &owner,
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "OTH", "name": "Other"})),
    );
    card(addr, &owner);
    wait_for(&db, WAITING, 1);
    let id = count(&db, FIRING);
    let path = |project: &str, answer: &str| {
        format!("/api/v1/projects/{project}/workflows/firings/{id}/{answer}")
    };
    let post = |key: &str, path: &str, request_id: &str| {
        request(addr, key, "POST", path, None, Some(request_id)).expect("answered")
    };
    for (who, key) in [("agent", &agent["key"]), ("extension", &extension["key"])] {
        let key = key.as_str().expect("a key");
        for answer in ["confirm", "reject"] {
            let reply = post(key, &path("TRK", answer), &format!("{who}-{answer}-0001"));
            assert_eq!(reply.status, 403, "{who} {answer}: {}", reply.body);
        }
    }
    let elsewhere = post(&owner, &path("OTH", "confirm"), "elsewhere-0001");
    assert_eq!(elsewhere.status, 404, "{}", elsewhere.body);
    assert_eq!(count(&db, WAITING), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 0);

    let first = post(&owner, &path("TRK", "confirm"), "confirm-0001");
    assert_eq!(first.status, 200, "{}", first.body);
    let again = post(&owner, &path("TRK", "confirm"), "confirm-0001");
    assert_eq!(again.status, 200, "{}", again.body);
    assert!(again.replayed());
    let other = post(&owner, &path("TRK", "reject"), "reject-0001");
    assert_eq!(other.status, 409, "{}", other.body);
    wait_for(&db, SUCCEEDED, 1);
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 1);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'workflow.confirmed'"
        ),
        1
    );
    drop(server);
    assert_checks_green(&db, "after the confirmation");
}

#[test]
fn a_kill_in_the_middle_of_a_confirmation_loses_and_repeats_nothing() {
    // While the answer is being written, then while the confirmed link acts
    // (the first decision of the engine is the question itself).
    for failpoint in ["workflow_mid_answer:1", "workflow_mid_fire:2"] {
        let dir = tempfile::tempdir().expect("a folder");
        let db = dir.path().join("test.db");
        let owner = bootstrap(&db);
        let mut server = start(&db, Some(failpoint));
        gated(&server.addr, &owner);
        card(&server.addr, &owner);
        wait_for(&db, WAITING, 1);
        let path = format!(
            "/api/v1/projects/TRK/workflows/firings/{}/confirm",
            count(&db, FIRING)
        );
        let confirm = |addr: &str| request(addr, &owner, "POST", &path, None, Some("confirm-0001"));
        // The server may die before it has answered.
        let _ = confirm(&server.addr);
        assert!(
            server.wait_exit(Duration::from_secs(60)).is_some(),
            "{failpoint}: the failpoint never hit"
        );
        drop(server);
        assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 0, "{failpoint}");
        let answered = i64::from(failpoint != "workflow_mid_answer:1");
        assert_eq!(count(&db, WAITING), 1 - answered, "{failpoint}");

        let again = start(&db, None);
        let reply = confirm(&again.addr).expect("answered");
        assert_eq!(reply.status, 200, "{failpoint}: {}", reply.body);
        wait_for(&db, SUCCEEDED, 1);
        std::thread::sleep(Duration::from_millis(1000));
        assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 1, "{failpoint}");
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM event WHERE kind = 'workflow.confirmed'"
            ),
            1,
            "{failpoint}"
        );
        drop(again);
        assert_checks_green(&db, failpoint);
    }
}

#[test]
fn a_kill_around_a_limit_marker_loses_and_repeats_nothing() {
    const OPEN: &str = "SELECT COUNT(*) FROM workflow_firing WHERE marker = 'open'";
    const TOLD: &str = "SELECT COUNT(*) FROM notification WHERE kind = 'workflow_limit'";
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    // The second decision of the engine is the stop at the budget.
    let mut server = start(&db, Some("workflow_mid_fire:2"));
    let addr = server.addr.clone();
    project(&addr, &owner, &["a-bot"]);
    enable(
        &addr,
        &owner,
        json!({
            "name": "chain",
            "budget": {"max_runs_per_day": 1},
            "nodes": [{"key": "a", "role": "a", "agent": "a-bot"}],
            "links": [{"key": "start", "on": "issue.created", "action": {"kind": "start_node"},
                       "to": "a", "settle_seconds": 0}],
        }),
    );
    let agent = ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/agents",
        Some(
            json!({"name": "other-bot", "command": "agent", "projects": ["TRK"],
                    "create_key": true}),
        ),
    );
    card(&addr, &owner);
    wait_for(&db, SUCCEEDED, 1);
    card(&addr, &owner);
    assert!(
        server.wait_exit(Duration::from_secs(60)).is_some(),
        "the failpoint never hit"
    );
    drop(server);
    assert_eq!(count(&db, OPEN), 0);
    assert_eq!(count(&db, TOLD), 0);

    let mut server = start(&db, Some("workflow_mid_answer:1"));
    wait_for(&db, OPEN, 1);
    assert_eq!(count(&db, TOLD), 1);
    let path = "/api/v1/projects/TRK/workflows/chain/activity?limit=1";
    let stop = ok(&server.addr, &owner, "GET", path, None);
    assert_eq!(stop[0]["state"], "stopped_limit", "{stop}");
    assert_eq!(stop[0]["marker"], "open", "{stop}");
    assert_eq!(stop[0]["run_id"], Value::Null, "{stop}");
    assert!(
        stop[0]["reason"]
            .as_str()
            .is_some_and(|why| why.contains("max_runs_per_day")),
        "{stop}"
    );
    let id = count(&db, "SELECT id FROM workflow_firing WHERE marker = 'open'");
    let path = format!("/api/v1/projects/TRK/workflows/firings/{id}/dismiss");
    let key = agent["key"].as_str().expect("a key");
    let refused =
        request(&server.addr, key, "POST", &path, None, Some("agent-0001")).expect("answered");
    assert_eq!(refused.status, 403, "{}", refused.body);
    let dismiss = |addr: &str| request(addr, &owner, "POST", &path, None, Some("dismiss-0001"));
    // The server dies before it has answered.
    let _ = dismiss(&server.addr);
    assert!(
        server.wait_exit(Duration::from_secs(60)).is_some(),
        "the failpoint never hit"
    );
    drop(server);
    assert_eq!(count(&db, OPEN), 1);

    let again = start(&db, None);
    for _ in 0..2 {
        let reply = dismiss(&again.addr).expect("answered");
        assert_eq!(reply.status, 200, "{}", reply.body);
    }
    assert_eq!(count(&db, OPEN), 0);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'workflow.dismissed'"
        ),
        1
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 1);
    drop(again);
    assert_checks_green(&db, "after the dismissal");
}

/// The first fire is the run of blocks; the second the block that waits.
#[test]
fn a_kill_in_the_middle_of_a_run_of_blocks_keeps_all_or_none() {
    for (failpoint, waits) in [
        ("workflow_mid_fire:1", false),
        ("workflow_mid_fire:2", true),
    ] {
        let dir = tempfile::tempdir().expect("a folder");
        let db = dir.path().join("test.db");
        let owner = bootstrap(&db);
        let mut server = start(&db, Some(failpoint));
        let addr = server.addr.clone();
        project(&addr, &owner, &[]);
        let columns = ok(&addr, &owner, "GET", "/api/v1/projects/TRK/columns", None);
        let target = columns[1]["id"].as_i64().expect("a second column");
        let mut make = json!({"key": "make", "after": "note",
            "action": {"kind": "create_card", "title": "next", "column_id": target}});
        if waits {
            make["settle_seconds"] = json!(1);
        }
        enable(
            &addr,
            &owner,
            json!({
                "name": "chain",
                "links": [
                    {"key": "note", "on": "issue.created", "settle_seconds": 0,
                     "condition": {"field": "title", "op": "eq", "value": "one"},
                     "action": {"kind": "comment", "text": "noted"}},
                    make,
                    {"key": "shift", "after": "make",
                     "action": {"kind": "move", "column_id": target}},
                ],
            }),
        );
        card(&addr, &owner);
        assert!(
            server.wait_exit(Duration::from_secs(60)).is_some(),
            "{failpoint}: the failpoint never hit"
        );
        drop(server);
        let note = "SELECT COUNT(*) FROM comment WHERE body = 'noted'";
        let made = "SELECT COUNT(*) FROM issue WHERE title = 'next'";
        let moved = "SELECT COUNT(*) FROM event WHERE kind = 'issue.moved'";
        assert_eq!(count(&db, note), i64::from(waits), "{failpoint}");
        assert_eq!(count(&db, made), 0, "{failpoint}: half a run was kept");
        assert_eq!(count(&db, moved), 0, "{failpoint}: half a run was kept");

        let again = start(&db, None);
        wait_for(&db, moved, 1);
        std::thread::sleep(Duration::from_millis(1000));
        for effect in [note, made, moved] {
            assert_eq!(count(&db, effect), 1, "{failpoint}: {effect}");
        }
        drop(again);
        assert_checks_green(&db, failpoint);
    }
}

#[test]
fn a_kill_in_the_middle_of_a_board_action_loses_and_repeats_nothing() {
    for kind in ["create_card", "comment", "move", "delegate"] {
        let dir = tempfile::tempdir().expect("a folder");
        let db = dir.path().join("test.db");
        let owner = bootstrap(&db);
        let mut server = start(&db, Some("workflow_mid_fire:1"));
        let addr = server.addr.clone();
        project(&addr, &owner, &["a-bot"]);
        let columns = ok(&addr, &owner, "GET", "/api/v1/projects/TRK/columns", None);
        let target = columns[1]["id"].as_i64().expect("a second column");
        let action = match kind {
            "create_card" => json!({"kind": kind, "title": "next", "column_id": target}),
            "comment" => json!({"kind": kind, "text": "noted"}),
            "move" => json!({"kind": kind, "column_id": target}),
            _ => json!({"kind": kind}),
        };
        enable(
            &addr,
            &owner,
            json!({
                "name": "chain",
                "budget": {"max_runs_per_day": 20},
                "nodes": [{"key": "a", "role": "a", "agent": "a-bot",
                           "rights": ["read", "comment", "move", "create_cards", "delegate"]}],
                "links": [{"key": "act", "on": "issue.created", "action": action, "to": "a",
                           "round_limit": 1, "settle_seconds": 0}],
            }),
        );
        card(&addr, &owner);
        assert!(
            server.wait_exit(Duration::from_secs(60)).is_some(),
            "{kind}: the failpoint never hit"
        );
        drop(server);
        let effect = match kind {
            "create_card" => "SELECT COUNT(*) FROM issue WHERE workflow_node = 'a'".to_string(),
            "comment" => "SELECT COUNT(*) FROM comment WHERE body = 'noted'".to_string(),
            "move" => "SELECT COUNT(*) FROM event WHERE kind = 'issue.moved'".to_string(),
            _ => "SELECT COUNT(*) FROM issue WHERE assignee_id IS NOT NULL".to_string(),
        };
        assert_eq!(count(&db, &effect), 0, "{kind}: half an action was kept");

        let again = start(&db, None);
        wait_for(&db, &effect, 1);
        if kind == "create_card" {
            // The new card sets the link off once more, which the limit stops.
            wait_for(
                &db,
                "SELECT COUNT(*) FROM workflow_firing WHERE state = 'stopped_limit'",
                1,
            );
        }
        std::thread::sleep(Duration::from_millis(1000));
        assert_eq!(count(&db, &effect), 1, "{kind}");
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(*) FROM workflow_firing WHERE state = 'fired'"
            ),
            1,
            "{kind}"
        );
        if kind == "create_card" {
            let page =
                request(&again.addr, &owner, "GET", "/p/TRK/2", None, None).expect("answered");
            assert_eq!(page.status, 200, "{}", page.body);
            assert!(
                page.body.contains("Created by workflow chain, node a"),
                "{}",
                page.body
            );
        }
        drop(again);
        assert_checks_green(&db, kind);
    }
}

/// Projects TRK, OTH and NO, an agent that may use the first two, and the
/// workflow `chain` whose node, with these rights and scope, starts on a new
/// card. Returns the agent's own key. The run stays up for a minute.
fn limited(addr: &str, owner: &str, dir: &Path, rights: Value, scope: Value) -> String {
    project(addr, owner, &[]);
    for key in ["OTH", "NO"] {
        ok(
            addr,
            owner,
            "POST",
            "/api/v1/projects",
            Some(json!({"key": key, "name": key})),
        );
    }
    // A command with this name is handed the run's key in a file.
    let claude = dir.join(format!("claude{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(fake_agent(), &claude).expect("a copy");
    let agent = ok(
        addr,
        owner,
        "POST",
        "/api/v1/agents",
        Some(
            json!({"name": "a-bot", "command": claude.display().to_string(),
                    "args": ["--sleep", "60"], "projects": ["TRK", "OTH"], "create_key": true,
                    "max_concurrent": 1}),
        ),
    );
    enable(
        addr,
        owner,
        json!({
            "name": "chain",
            "budget": {"max_runs_per_day": 20},
            "nodes": [{"key": "a", "role": "a", "agent": "a-bot",
                       "rights": rights, "scope": scope}],
            "links": [{"key": "start", "on": "issue.created", "action": {"kind": "start_node"},
                       "to": "a", "settle_seconds": 0}],
        }),
    );
    agent["key"].as_str().expect("a key").to_string()
}

fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_file(&path, name) {
                return Some(found);
            }
        } else if entry.file_name() == name {
            return Some(path);
        }
    }
    None
}

/// The key of the one run, once it is running.
fn run_key(db: &Path) -> String {
    wait_for(db, "SELECT COUNT(*) FROM run WHERE status = 'running'", 1);
    let dir = db.parent().expect("a folder");
    let until = Instant::now() + Duration::from_secs(60);
    while Instant::now() < until {
        let key = find_file(dir, "mcp.json")
            .and_then(|path| std::fs::read_to_string(path).ok())
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|config| {
                let header = &config["mcpServers"]["aurora"]["headers"]["Authorization"];
                Some(header.as_str()?.strip_prefix("Bearer ")?.to_string())
            });
        if let Some(key) = key {
            return key;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("the run's key never appeared");
}

fn send(addr: &str, key: &str, method: &str, path: &str, body: Option<Value>) -> (u16, String) {
    let reply = request(addr, key, method, path, body.as_ref(), None).expect("answered");
    (reply.status, reply.body)
}

fn tool(addr: &str, key: &str, name: &str, arguments: Value) -> Value {
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                      "params": {"name": name, "arguments": arguments}});
    ok(addr, key, "POST", "/mcp", Some(call))["result"].clone()
}

fn refused(addr: &str, key: &str, method: &str, path: &str, body: Option<Value>, why: &str) {
    let (status, text) = send(addr, key, method, path, body);
    assert_eq!(status, 403, "{method} {path}: {text}");
    assert!(text.contains(why), "{method} {path}: {text}");
}

const REFUSALS: &str = "SELECT COUNT(*) FROM event WHERE kind = 'run.access_refused'";

#[test]
fn a_read_only_node_cannot_write_even_after_a_kill() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = start(&db, None);
    let addr = server.addr.clone();
    let own = limited(&addr, &owner, dir.path(), json!(["read"]), json!({}));
    card(&addr, &owner);
    let key = run_key(&db);
    let issue = "/api/v1/projects/TRK/issues/1";
    let comments = "/api/v1/projects/TRK/issues/1/comments";
    let said = json!({"body": "from the run"});
    let (status, text) = send(&addr, &key, "GET", issue, None);
    assert_eq!(status, 200, "{text}");

    let right = |name: &str| format!("does not have the right \\\"{name}\\\"");
    let writes = |addr: &str| {
        let to = json!({"column_id": 2});
        refused(
            addr,
            &key,
            "POST",
            comments,
            Some(said.clone()),
            &right("comment"),
        );
        let path = format!("{issue}/move");
        refused(addr, &key, "POST", &path, Some(to), &right("move"));
        let new = json!({"title": "two", "column_id": 1});
        let path = "/api/v1/projects/TRK/issues";
        refused(addr, &key, "POST", path, Some(new), &right("create_cards"));
        let hand = json!({"assignee_id": 1});
        refused(addr, &key, "PATCH", issue, Some(hand), &right("delegate"));
        let more = json!({"name": "another"});
        refused(
            addr,
            &key,
            "POST",
            "/api/v1/keys",
            Some(more),
            "no node right",
        );
    };
    writes(&addr);
    let said_by_tool = tool(
        &addr,
        &key,
        "add_comment",
        json!({"issue": "TRK-1", "body": "from the run"}),
    );
    assert_eq!(said_by_tool["isError"], true, "{said_by_tool}");
    assert!(
        said_by_tool.to_string().contains("comment"),
        "{said_by_tool}"
    );
    // Each reason is recorded once, however often it is tried.
    let recorded = count(&db, REFUSALS);
    assert_eq!(recorded, 5);
    writes(&addr);
    assert_eq!(count(&db, REFUSALS), recorded);

    // Adding the right during the run does not widen it.
    let one = "/api/v1/projects/TRK/workflows/chain";
    let stored = ok(&addr, &owner, "GET", one, None);
    let mut definition = stored["definition"].clone();
    definition["nodes"][0]["rights"] = json!(["read", "comment"]);
    let edit = json!({"version": stored["version"], "definition": definition});
    ok(&addr, &owner, "PUT", one, Some(edit));
    refused(
        &addr,
        &key,
        "POST",
        comments,
        Some(said.clone()),
        &right("comment"),
    );
    // The agent itself may: only the node's run is narrowed.
    let (status, text) = send(&addr, &own, "POST", comments, Some(said.clone()));
    assert_eq!(status, 201, "{text}");

    server.kill();
    drop(server);
    let again = start(&db, None);
    let (status, text) = send(&again.addr, &key, "POST", comments, Some(said));
    assert_eq!(status, 401, "the key died with the run: {text}");
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM comment WHERE body = 'from the run'"
        ),
        1
    );
    assert_eq!(count(&db, REFUSALS), recorded);
    drop(again);
    assert_checks_green(&db, "after the refusals");
}

#[test]
fn a_scoped_node_sees_and_acts_on_its_cards_only() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let server = start(&db, None);
    let addr = server.addr.as_str();
    let scope = json!({"projects": ["TRK"], "cards": [1]});
    let own = limited(addr, &owner, dir.path(), json!(["read", "comment"]), scope);
    card(addr, &owner);
    let key = run_key(&db);
    // The engine itself does not act on a card outside the scope.
    card(addr, &owner);
    wait_for(
        &db,
        "SELECT COUNT(*) FROM workflow_firing
         WHERE state = 'refused' AND reason LIKE '%outside the scope%'",
        1,
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 1);

    let outside = "outside the node's scope";
    let wide = "only calls on one card";
    let two = "/api/v1/projects/TRK/issues/2";
    refused(addr, &key, "GET", two, None, outside);
    let said = json!({"body": "noted"});
    let path = format!("{two}/comments");
    refused(addr, &key, "POST", &path, Some(said.clone()), outside);
    refused(addr, &key, "GET", "/api/v1/projects/TRK/issues", None, wide);
    refused(addr, &key, "GET", "/api/v1/search?q=one", None, wide);
    refused(addr, &key, "GET", "/api/v1/projects/OTH", None, outside);
    // Narrowing gives nothing the agent does not have.
    let (status, text) = send(addr, &key, "GET", "/api/v1/projects/NO", None);
    assert_eq!(status, 403, "{text}");
    let (status, text) = send(addr, &own, "GET", "/api/v1/projects/OTH", None);
    assert_eq!(status, 200, "{text}");

    let one = "/api/v1/projects/TRK/issues/1";
    let seen = ok(addr, &key, "GET", one, None);
    assert!(seen.get("links").is_none(), "{seen}");
    ok(addr, &key, "POST", &format!("{one}/comments"), Some(said));
    let seen = tool(addr, &key, "get_issue", json!({"issue": "TRK-1"}));
    assert_eq!(seen["isError"], false, "{seen}");
    assert!(seen["structuredContent"].get("links").is_none(), "{seen}");
    let other = tool(addr, &key, "get_issue", json!({"issue": "TRK-2"}));
    assert_eq!(other["isError"], true, "{other}");
    drop(server);
    assert_checks_green(&db, "after the scoped run");
}

/// The key of the running run of an agent: dead keys answer 401.
fn live_key(db: &Path, addr: &str, agent: &str) -> String {
    fn keys(dir: &Path, found: &mut Vec<String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                keys(&path, found);
            } else if entry.file_name() == "mcp.json"
                && let Ok(text) = std::fs::read_to_string(&path)
                && let Ok(config) = serde_json::from_str::<Value>(&text)
                && let Some(header) =
                    config["mcpServers"]["aurora"]["headers"]["Authorization"].as_str()
                && let Some(key) = header.strip_prefix("Bearer ")
            {
                found.push(key.to_string());
            }
        }
    }
    let name = format!("\"{agent}\"");
    let until = Instant::now() + Duration::from_secs(60);
    while Instant::now() < until {
        let mut found = Vec::new();
        keys(db.parent().expect("a folder"), &mut found);
        for key in found {
            let (status, text) = send(addr, &key, "GET", "/api/v1/auth/me", None);
            if status == 200 && text.contains(&name) {
                return key;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("no running run of {agent}");
}

#[test]
fn a_run_set_off_by_a_node_run_keeps_its_limits_even_after_a_kill() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = start(&db, None);
    let addr = server.addr.clone();
    let rights = json!(["read", "comment", "delegate"]);
    let scope = json!({"cards": [1, 2, 3]});
    limited(&addr, &owner, dir.path(), rights, scope);
    let claude = dir
        .path()
        .join(format!("claude{}", std::env::consts::EXE_SUFFIX));
    ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/agents",
        Some(
            json!({"name": "b-bot", "command": claude.display().to_string(),
                    "args": ["--sleep", "60"], "projects": ["TRK"]}),
        ),
    );
    card(&addr, &owner);
    let parent = run_key(&db);
    // Further cards are to start nothing by themselves.
    let one = "/api/v1/projects/TRK/workflows/chain";
    ok(&addr, &owner, "POST", &format!("{one}/disable"), None);
    for _ in 0..3 {
        card(&addr, &owner);
    }
    // The node hands a card to its own agent, which is busy: the run waits.
    let own_user = count(&db, "SELECT id FROM user WHERE name = 'a-bot'");
    let hand = json!({"assignee_id": own_user});
    let two = "/api/v1/projects/TRK/issues/2";
    ok(&addr, &parent, "PATCH", two, Some(hand));
    wait_for(&db, "SELECT COUNT(*) FROM run WHERE status = 'queued'", 1);
    server.kill();
    drop(server);

    let again = start(&db, None);
    let addr = again.addr.as_str();
    let child = live_key(&db, addr, "a-bot");
    assert_ne!(child, parent);
    let right = |name: &str| format!("does not have the right \\\"{name}\\\"");
    let outside = "outside the node's scope";
    let move_it = |key: &str, number: i64| {
        let path = format!("/api/v1/projects/TRK/issues/{number}/move");
        let to = Some(json!({"column_id": 2}));
        refused(addr, key, "POST", &path, to, &right("move"));
    };
    let beyond = |key: &str| {
        let four = "/api/v1/projects/TRK/issues/4";
        refused(addr, key, "GET", four, None, outside);
        let new = Some(json!({"title": "more", "column_id": 1}));
        let path = "/api/v1/projects/TRK/issues";
        refused(addr, key, "POST", path, new, &right("create_cards"));
        let named = Some(json!({"name": "another"}));
        refused(addr, key, "POST", "/api/v1/keys", named, "no node right");
    };
    move_it(&child, 2);
    beyond(&child);

    // A second hand-on, by mention this time and over MCP, to another agent.
    let said = tool(
        addr,
        &child,
        "add_comment",
        json!({"issue": "TRK-3", "body": "@b-bot your turn"}),
    );
    assert_eq!(said["isError"], false, "{said}");
    let grandchild = live_key(&db, addr, "b-bot");
    move_it(&grandchild, 3);
    beyond(&grandchild);
    let comments = "/api/v1/projects/TRK/issues/3/comments";
    let noted = json!({"body": "noted"});
    ok(addr, &grandchild, "POST", comments, Some(noted.clone()));

    // An edit takes away down the chain and never adds.
    let stored = ok(addr, &owner, "GET", one, None);
    let mut definition = stored["definition"].clone();
    definition["nodes"][0]["rights"] = json!(["read", "move", "create_cards"]);
    definition["nodes"][0]["scope"] = json!({});
    let edit = json!({"version": stored["version"], "definition": definition});
    ok(addr, &owner, "PUT", one, Some(edit));
    for key in [&child, &grandchild] {
        move_it(key, 2);
        beyond(key);
        refused(
            addr,
            key,
            "POST",
            comments,
            Some(noted.clone()),
            &right("comment"),
        );
    }
    // Both are runs of the workflow, on the node and round of the run that
    // handed on.
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM run WHERE reason <> 'manual'
             AND workflow_node = 'a' AND workflow_round = 1"
        ),
        2
    );
    drop(again);
    assert_checks_green(&db, "after the handed-on runs");
}

/// Hand-ons through a new card and an edited comment, and the runs automations
/// start in answer to a node run: all limited, and all counted by the workflow.
#[test]
fn every_run_that_grows_out_of_a_node_run_is_limited_and_counted() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let env = [ENGINE[0], ("AURORA_MAX_RUNS", "16")];
    let mut server = Server::spawn_with(&db, None, &env);
    server.wait_ready(READY).expect("ready");
    let addr = server.addr.as_str();
    let rights = json!(["read", "comment", "delegate", "create_cards", "move"]);
    limited(addr, &owner, dir.path(), rights, json!({}));
    let claude = dir
        .path()
        .join(format!("claude{}", std::env::consts::EXE_SUFFIX));
    for name in ["b-bot", "c-bot", "d-bot", "e-bot", "f-bot"] {
        let agent = json!({"name": name, "command": claude.display().to_string(),
                           "args": ["--sleep", "60"], "projects": ["TRK", "OTH"]});
        ok(addr, &owner, "POST", "/api/v1/agents", Some(agent));
    }
    let kind = json!({"name": "Task"});
    let kinds = "/api/v1/projects/OTH/issue-types";
    ok(addr, &owner, "POST", kinds, Some(kind));
    let one = "/api/v1/projects/TRK/workflows/chain";
    let rewrite = |change: &dyn Fn(&mut Value)| {
        let stored = ok(addr, &owner, "GET", one, None);
        let mut definition = stored["definition"].clone();
        change(&mut definition);
        let edit = json!({"version": stored["version"], "definition": definition});
        ok(addr, &owner, "PUT", one, Some(edit));
    };
    rewrite(&|d| {
        d["budget"] = json!({"max_runs_per_day": 6});
        d["links"][0]["round_limit"] = json!(1);
    });
    card(addr, &owner);
    let parent = run_key(&db);
    let user = |name: &str| count(&db, &format!("SELECT id FROM user WHERE name = '{name}'"));
    let marked = "SELECT COUNT(*) FROM run
                  WHERE workflow_node = 'a' AND workflow_link = 'start' AND workflow_round = 1";
    // Nothing the node lacks: `manage_workflows`.
    let held = |agent: &str| {
        let key = live_key(&db, addr, agent);
        let why = "does not have the right";
        refused(
            addr,
            &key,
            "GET",
            "/api/v1/projects/TRK/workflows",
            None,
            why,
        );
        key
    };
    let stopped = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'stopped_limit'
                   AND reason LIKE ";
    let rounds = format!("{stopped} 'round limit%'");

    // A new card with an assignee. The card is on the path of the link that
    // started the parent, so that link may not be followed again.
    let issues = "/api/v1/projects/TRK/issues";
    let new = json!({"title": "handed", "column_id": 1, "assignee_id": user("b-bot")});
    ok(addr, &parent, "POST", issues, Some(new));
    let second = held("b-bot");
    wait_for(&db, marked, 2);
    wait_for(&db, &rounds, 1);
    // The same for a card the handed-on run makes.
    let more = json!({"title": "more", "column_id": 1});
    ok(addr, &second, "POST", issues, Some(more));
    wait_for(&db, &rounds, 2);

    // An edited comment, on a card a person made in another project: the node's
    // limits go along, and it is still the node that is named.
    ok(addr, &owner, "POST", &format!("{one}/disable"), None);
    for _ in 0..3 {
        card(addr, &owner);
    }
    let columns = ok(addr, &owner, "GET", "/api/v1/projects/OTH/columns", None);
    let away = json!({"title": "away", "column_id": columns[0]["id"]});
    let others = "/api/v1/projects/OTH/issues";
    ok(addr, &owner, "POST", others, Some(away));
    let on = |number: i64, what: &str| format!("{issues}/{number}/{what}");
    let later = Some(json!({"body": "later"}));
    let said = ok(
        addr,
        &parent,
        "POST",
        &format!("{others}/1/comments"),
        later,
    );
    let comment = format!("/api/v1/projects/OTH/comments/{}", said["id"]);
    let edit = json!({"body": "@c-bot now"});
    ok(addr, &parent, "PATCH", &comment, Some(edit));
    let third = held("c-bot");
    ok(addr, &third, "GET", &format!("{others}/1"), None);
    wait_for(&db, marked, 3);

    // Automations answering the node run: one starts an agent, one assigns,
    // and one answers the end of a limited run.
    let rule = |name: &str, event: &str, action: Value| {
        let mut rule = json!({"name": name, "trigger": {"event": event}, "actions": [action]});
        // A rule that starts a run at the end of any run needs a condition.
        if event == "run.finished" {
            rule["condition"] = json!({"field": "run_outcome", "op": "eq", "value": "canceled"});
        }
        let path = "/api/v1/projects/TRK/automations";
        ok(addr, &owner, "POST", path, Some(rule))["id"]
            .as_i64()
            .expect("an id")
    };
    let start_d = json!({"kind": "start_agent", "agent": "d-bot"});
    let first = rule("start", "issue.moved", start_d);
    let to = Some(json!({"column_id": 2}));
    ok(addr, &parent, "POST", &on(5, "move"), to);
    held("d-bot");
    wait_for(&db, marked, 4);
    let path = format!("/api/v1/projects/TRK/automations/{first}/disable");
    ok(addr, &owner, "POST", &path, None);
    let assign = json!({"kind": "assign", "assignee_id": user("e-bot")});
    rule("assign", "comment.created", assign);
    let noted = Some(json!({"body": "noted"}));
    ok(addr, &parent, "POST", &on(6, "comments"), noted);
    held("e-bot");
    wait_for(&db, marked, 5);
    let start_f = json!({"kind": "start_agent", "agent": "f-bot"});
    rule("after", "run.finished", start_f);
    let ended = count(
        &db,
        &format!(
            "SELECT id FROM run WHERE agent_id =
             (SELECT id FROM agent WHERE user_id = {})",
            user("b-bot")
        ),
    );
    let cancel = format!("/api/v1/runs/{ended}/cancel");
    ok(addr, &owner, "POST", &cancel, None);
    held("f-bot");
    wait_for(&db, marked, 6);

    // All six count against the daily budget.
    ok(addr, &owner, "POST", &format!("{one}/enable"), None);
    card(addr, &owner);
    wait_for(&db, &format!("{stopped} 'budget max_runs_per_day%'"), 1);
    // The stop writes a comment, which the rule `assign` would answer: count
    // only after everything that reacts to events has read the log to its end.
    let settled = "SELECT COUNT(*) FROM consumer_cursor
                   WHERE name IN ('workflow-engine', 'runner')
                     AND last_event_id = (SELECT MAX(id) FROM event)";
    wait_for(&db, settled, 2);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 6);
    drop(server);
    assert_checks_green(&db, "after the counted runs");
}

#[test]
fn a_kill_in_the_middle_of_a_chain_loses_and_repeats_no_run() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    // Dies while deciding the second link, before the commit.
    let mut server = start(&db, Some("workflow_mid_fire:2"));
    chain(&server.addr, &owner);
    card(&server.addr, &owner);
    assert!(
        server.wait_exit(Duration::from_secs(60)).is_some(),
        "the failpoint never hit"
    );
    drop(server);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 1);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM workflow_firing WHERE state = 'pending'"
        ),
        1
    );
    let again = start(&db, None);
    wait_for(&db, SUCCEEDED, 3);
    std::thread::sleep(Duration::from_millis(1000));
    assert_chain(&db);
    drop(again);
    assert_checks_green(&db, "after the restart");
}

#[test]
fn a_kill_in_the_middle_of_collecting_a_batch_loses_and_repeats_no_item() {
    const ITEMS: &str = "SELECT COUNT(*) FROM workflow_batch_item";
    const SENT_BACK: &str = "SELECT COUNT(*) FROM comment WHERE body = 'back to you'";
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    // Dies with the first item stored and not yet committed.
    let mut server = start(&db, Some("workflow_mid_fire:1"));
    project(&server.addr, &owner, &[]);
    ok(
        &server.addr,
        &owner,
        "POST",
        "/api/v1/agents",
        Some(
            json!({"name": "a-bot", "command": fake_agent().display().to_string(),
                    "args": ["--say", "ITEM 1: DONE", "--say", "ITEM 2: FAILED no test"],
                    "projects": ["TRK"]}),
        ),
    );
    enable(
        &server.addr,
        &owner,
        json!({
            "name": "chain",
            "budget": {"max_runs_per_day": 20},
            "nodes": [{"key": "check", "role": "Tester", "agent": "a-bot",
                       "rights": ["read", "comment"],
                       "batch": {"mode": "count", "count": 2, "failed_link": "again"}}],
            "links": [
                {"key": "ready", "on": "issue.created", "action": {"kind": "start_node"},
                 "to": "check", "settle_seconds": 1},
                {"key": "again", "from": "check", "on": "run.finished", "settle_seconds": 0,
                 "action": {"kind": "comment", "text": "back to you"}},
            ],
        }),
    );
    card(&server.addr, &owner);
    assert!(
        server.wait_exit(Duration::from_secs(60)).is_some(),
        "the failpoint never hit"
    );
    drop(server);
    assert_eq!(count(&db, ITEMS), 0);

    // Now with the first item kept, and dying while the second is stored.
    let mut server = start(&db, Some("workflow_mid_fire:2"));
    wait_for(&db, ITEMS, 1);
    card(&server.addr, &owner);
    assert!(
        server.wait_exit(Duration::from_secs(60)).is_some(),
        "the failpoint never hit"
    );
    drop(server);
    assert_eq!(count(&db, ITEMS), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 0);

    let again = start(&db, None);
    wait_for(&db, SENT_BACK, 1);
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(count(&db, SENT_BACK), 1);
    assert_eq!(count(&db, ITEMS), 0);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM run"), 1);
    for kind in ["batched", "item_done", "item_failed"] {
        let sql = format!("SELECT COUNT(*) FROM event WHERE kind = 'workflow.{kind}'");
        let want = if kind == "batched" { 2 } else { 1 };
        assert_eq!(count(&db, &sql), want, "{kind}");
    }
    // The failed item's own card got it, with the agent's reason on record.
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM comment c JOIN issue i ON i.id = c.issue_id
             WHERE c.body = 'back to you' AND i.number = 2"
        ),
        1
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM workflow_firing WHERE reason = 'batch item failed: no test'"
        ),
        1
    );
    drop(again);
    assert_checks_green(&db, "after the batch");
}
