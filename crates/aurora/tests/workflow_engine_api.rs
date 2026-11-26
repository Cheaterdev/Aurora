//! The workflow engine against the real binary and the fake agent: a chain of
//! three nodes, and a kill of the server in the middle of it.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod common;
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
                        "projects": ["TRK"]}),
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
    drop(server);
    assert_checks_green(&db, "after the chain");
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
