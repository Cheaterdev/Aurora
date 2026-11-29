//! Idea planning against the real binary: approving an idea starts the planner
//! node, and the fake agent asks and proposes.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

mod common;
use common::harness::{Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);
const ENGINE: &[(&str, &str)] = &[("AURORA_WORKFLOW_ENGINE", "1")];
const IDEAS: &str = "/api/v1/projects/AA/ideas";
const RUNS: &str = "SELECT COUNT(*) FROM run";
const ENDED: &str = "SELECT COUNT(*) FROM run WHERE status = 'succeeded'";
const PROPOSALS: &str = "SELECT COUNT(*) FROM idea_proposal";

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

fn wait_for(db: &Path, sql: &str, wanted: i64) {
    let until = Instant::now() + Duration::from_secs(60);
    loop {
        let found = count(db, sql);
        if found == wanted {
            return;
        }
        assert!(Instant::now() < until, "{sql}: {found}, wanted {wanted}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn text(db: &Path, sql: &str) -> String {
    let conn = aurora_store::rusqlite::Connection::open(db).expect("open");
    conn.busy_timeout(Duration::from_secs(5)).expect("timeout");
    conn.query_row(sql, [], |r| r.get(0)).expect("a text")
}

struct Board {
    server: Server,
    owner: String,
    /// Where the calls of the planner are read from.
    calls: PathBuf,
    db: PathBuf,
}

impl Board {
    fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let reply = request(
            &self.server.addr,
            &self.owner,
            method,
            path,
            body.as_ref(),
            None,
        )
        .expect("answered");
        assert!(
            (200..300).contains(&reply.status),
            "{method} {path}: {} {}",
            reply.status,
            reply.body
        );
        serde_json::from_str(reply.body.trim()).unwrap_or(Value::Null)
    }

    /// What the planner does in its next runs on card `AA-card`.
    fn script(&self, card: i64, calls: Value) {
        let file = self.calls.join(format!("AA-{card}.json"));
        std::fs::write(file, calls.to_string()).expect("written");
    }

    /// A proposed idea with two must requirements: its number and their ids.
    fn idea(&self, title: &str) -> (i64, [i64; 2]) {
        let made = self.ok("POST", IDEAS, Some(json!({"title": title})));
        let number = made["number"].as_i64().expect("a number");
        let ids = ["Readers can search", "Readers can export"].map(|wanted| {
            let added = self.ok(
                "POST",
                &format!("{IDEAS}/{number}/requirements"),
                Some(json!({"text": wanted, "kind": "must"})),
            );
            added["id"].as_i64().expect("an id")
        });
        (number, ids)
    }

    fn version(&self, number: i64) -> i64 {
        self.read(number)["version"].as_i64().expect("a version")
    }

    fn read(&self, number: i64) -> Value {
        self.ok("GET", &format!("{IDEAS}/{number}"), None)
    }

    fn approve(&self, number: i64) {
        self.ok(
            "POST",
            &format!("{IDEAS}/{number}/stage"),
            Some(json!({"stage": "approved"})),
        );
    }

    fn planned(&self, number: i64) -> Value {
        self.ok("GET", &format!("{IDEAS}/{number}/proposal"), None)
    }
}

/// A project with one card, AA-1, and an enabled workflow whose only link
/// starts the planner, an agent running the fake agent with `args`.
fn board(dir: &Path, args: &[&str]) -> Board {
    let db = dir.join("test.db");
    let calls = dir.join("calls");
    std::fs::create_dir(&calls).expect("a folder");
    let owner = bootstrap(&db);
    let mut server = Server::spawn_with(&db, None, ENGINE);
    server.wait_ready(READY).expect("ready");
    let board = Board {
        server,
        owner,
        calls,
        db,
    };
    board.ok(
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "AA", "name": "Tracker"})),
    );
    board.ok(
        "POST",
        "/api/v1/projects/AA/issue-types",
        Some(json!({"name": "Task"})),
    );
    board.ok(
        "POST",
        "/api/v1/projects/AA/issues",
        Some(json!({"title": "Existing work"})),
    );
    let mut args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
    if args.is_empty() {
        args = vec!["--calls".into(), board.calls.display().to_string()];
    }
    board.ok(
        "POST",
        "/api/v1/agents",
        Some(
            json!({"name": "planner", "command": fake_agent().display().to_string(),
                    "args": args, "projects": ["AA"]}),
        ),
    );
    board.ok(
        "POST",
        "/api/v1/projects/AA/workflows",
        Some(json!({"definition": {
            "name": "plan",
            "budget": {"max_runs_per_day": 20},
            "nodes": [{"key": "plan", "role": "Planner", "agent": "planner",
                       "message": "Plan the idea below.",
                       "rights": ["read", "plan_ideas"]}],
            "links": [{"key": "approved", "on": "idea.approved", "settle_seconds": 3,
                       "action": {"kind": "start_node"}, "to": "plan"}],
        }})),
    );
    board.ok("POST", "/api/v1/projects/AA/workflows/plan/enable", None);
    board
}

fn task(key: &str, depends_on: &[&str]) -> Value {
    json!({"key": key, "title": format!("Build {key}"), "goal": "A goal",
           "done_when": "It works", "size": "small", "depends_on": depends_on})
}

fn propose(number: i64, version: i64, tasks: Value, coverage: Value) -> Value {
    json!({"tool": "propose_idea_breakdown",
           "arguments": {"project": "AA", "number": number, "version": version,
                         "tasks": tasks, "coverage": coverage}})
}

/// Covers the first requirement only.
fn uncovered(number: i64, version: i64, ids: [i64; 2]) -> Value {
    propose(
        number,
        version,
        json!([task("search", &[])]),
        json!([{"requirement_id": ids[0], "tasks": ["search"]}]),
    )
}

fn covering(number: i64, version: i64, ids: [i64; 2], first: &[&str]) -> Value {
    propose(
        number,
        version,
        json!([task("search", first), task("export", &["search"])]),
        json!([{"requirement_id": ids[0], "tasks": ["search"]},
               {"requirement_id": ids[1], "tasks": ["export"]}]),
    )
}

#[test]
fn the_planner_asks_resumes_is_sent_back_and_its_proposal_is_accepted() {
    let dir = tempfile::tempdir().expect("a folder");
    let b = board(dir.path(), &[]);
    let (number, ids) = b.idea("A library");
    let version = b.version(number);
    b.script(
        2,
        json!([{"tool": "ask_idea_questions",
                "arguments": {"project": "AA", "number": number, "version": version,
                              "questions": ["Which format?"]}}]),
    );
    b.approve(number);
    wait_for(&b.db, ENDED, 1);

    let first = text(&b.db, "SELECT message FROM run WHERE id = 1");
    for part in [
        "Plan the idea below.",
        "A library",
        &format!("version {version}"),
        "Readers can search",
        "Readers can export",
        "AA-1",
        "Existing work",
        "propose_idea_breakdown",
    ] {
        assert!(first.contains(part), "{part}: {first}");
    }
    let idea = b.read(number);
    assert_eq!(idea["stage"], "needs_answers", "{idea}");
    assert!(
        count(
            &b.db,
            "SELECT COUNT(*) FROM notification WHERE kind = 'idea_questions'"
        ) > 0
    );
    let question = idea["requirements"]
        .as_array()
        .expect("a list")
        .iter()
        .find(|r| r["kind"] == "question")
        .expect("the question")["id"]
        .clone();

    b.ok(
        "PATCH",
        &format!("{IDEAS}/{number}/requirements/{question}"),
        Some(json!({"status": "answered"})),
    );
    // Each run after this one reads what is there when it starts, which is after
    // the link's settle time.
    let version = b.version(number);
    b.script(2, json!([uncovered(number, version, ids)]));
    wait_for(&b.db, PROPOSALS, 1);
    b.script(2, json!([covering(number, version, ids, &["export"])]));
    wait_for(&b.db, PROPOSALS, 2);
    b.script(
        2,
        json!([
            covering(number, version, ids, &[]),
            {"tool": "accept_idea_proposal",
             "arguments": {"project": "AA", "number": number, "proposal_id": 3}},
        ]),
    );
    wait_for(&b.db, ENDED, 4);

    let problems = |id: i64| {
        text(
            &b.db,
            &format!("SELECT problems_json FROM idea_proposal WHERE id = {id}"),
        )
    };
    assert!(problems(1).contains(&ids[1].to_string()), "{}", problems(1));
    assert!(problems(2).contains("cycle"), "{}", problems(2));
    assert_eq!(problems(3), "[]");
    let again = text(&b.db, "SELECT message FROM run WHERE id = 3");
    assert!(
        again.contains("What was wrong with the last proposal"),
        "{again}"
    );
    // One card and one context for all four runs.
    assert_eq!(count(&b.db, "SELECT COUNT(DISTINCT issue_id) FROM run"), 1);
    assert_eq!(
        count(&b.db, "SELECT COUNT(DISTINCT context_id) FROM run"),
        1
    );
    assert_eq!(
        text(
            &b.db,
            "SELECT c.name FROM run r JOIN agent_context c ON c.id = r.context_id LIMIT 1"
        ),
        "idea-AA-1"
    );
    // The agent may propose, never accept.
    let said = request(
        &b.server.addr,
        &b.owner,
        "GET",
        "/api/v1/runs/4/transcript.txt",
        None,
        None,
    )
    .expect("answered")
    .body;
    assert!(
        said.contains("CALL accept_idea_proposal: http 200 error=true"),
        "{said}"
    );
    assert_eq!(b.read(number)["stage"], "breakdown_proposed");

    b.ok(
        "POST",
        &format!("{IDEAS}/{number}/proposal/accept"),
        Some(json!({"proposal_id": 3})),
    );
    assert_eq!(b.read(number)["stage"], "in_delivery");
    let planned = b.planned(number);
    assert_eq!(
        planned["cards"].as_array().map(Vec::len),
        Some(2),
        "{planned}"
    );
    assert_eq!(
        count(
            &b.db,
            "SELECT COUNT(*) FROM issue_link WHERE kind = 'blocks'"
        ),
        1
    );
    assert_eq!(
        count(&b.db, "SELECT COUNT(*) FROM idea_card_requirement"),
        2
    );
    // The new cards and the end of planning start nothing more.
    std::thread::sleep(Duration::from_secs(5));
    assert_eq!(count(&b.db, RUNS), 4);

    let db = b.db.clone();
    drop(b);
    assert_checks_green(&db, "after planning");
}

#[test]
fn the_round_limit_stops_the_planner_and_a_trusted_idea_is_accepted_at_once() {
    let dir = tempfile::tempdir().expect("a folder");
    let b = board(dir.path(), &[]);
    let (number, ids) = b.idea("Never covered");
    b.script(2, json!([uncovered(number, b.version(number), ids)]));
    b.approve(number);
    wait_for(&b.db, ENDED, 3);
    // Longer than the link's settle time: no further run is on its way.
    std::thread::sleep(Duration::from_secs(6));
    assert_eq!(count(&b.db, RUNS), 3);
    assert_eq!(count(&b.db, PROPOSALS), 3);
    assert_eq!(b.read(number)["stage"], "breakdown_proposed");
    assert!(
        count(
            &b.db,
            "SELECT COUNT(*) FROM notification WHERE kind = 'idea_breakdown'"
        ) > 0
    );

    let (trusted, ids) = b.idea("Trusted");
    b.ok("PUT", &format!("{IDEAS}/{trusted}/auto-accept"), None);
    // The three cards before it: the existing one and the first planning card.
    b.script(3, json!([covering(trusted, b.version(trusted), ids, &[])]));
    b.approve(trusted);
    wait_for(&b.db, ENDED, 4);
    assert_eq!(b.read(trusted)["stage"], "in_delivery");
    let planned = b.planned(trusted);
    assert_eq!(
        planned["cards"].as_array().map(Vec::len),
        Some(2),
        "{planned}"
    );

    let db = b.db.clone();
    drop(b);
    assert_checks_green(&db, "after the round limit and auto-accept");
}

#[test]
fn a_server_killed_while_the_planner_runs_loses_nothing() {
    let dir = tempfile::tempdir().expect("a folder");
    let mut b = board(dir.path(), &["--sleep", "120"]);
    let (number, ids) = b.idea("Interrupted");
    let version = b.version(number);
    b.approve(number);
    wait_for(
        &b.db,
        "SELECT COUNT(*) FROM run WHERE status = 'running'",
        1,
    );
    b.server.kill();

    b.server = Server::spawn_with(&b.db, None, ENGINE);
    b.server.wait_ready(READY).expect("ready again");
    wait_for(
        &b.db,
        "SELECT COUNT(*) FROM run WHERE status = 'interrupted'",
        1,
    );
    std::thread::sleep(Duration::from_secs(5));
    // The same event starts no second run, and the idea still waits.
    assert_eq!(count(&b.db, RUNS), 1);
    assert_eq!(count(&b.db, "SELECT COUNT(*) FROM idea_planner_card"), 1);
    assert_eq!(b.read(number)["stage"], "approved");

    let mut body = covering(number, version, ids, &[])["arguments"].clone();
    let fields = body.as_object_mut().expect("an object");
    fields.remove("project");
    fields.remove("number");
    let proposal = b.ok("POST", &format!("{IDEAS}/{number}/proposal"), Some(body));
    b.ok(
        "POST",
        &format!("{IDEAS}/{number}/proposal/accept"),
        Some(json!({"proposal_id": proposal["id"]})),
    );
    assert_eq!(b.read(number)["stage"], "in_delivery");

    let db = b.db.clone();
    drop(b);
    assert_checks_green(&db, "after the kill");
}
