//! The starter workflow's triage node against the real binary: the fake agent
//! triages the cards of a project with the intake gate on.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::common;
use common::harness::{Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);
const GOOD: &str = "Goal: a thing\nDone when: it works";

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

struct Board {
    server: Server,
    owner: String,
    /// Where the answers of the triage agent are read from.
    answers: PathBuf,
    db: PathBuf,
    size: i64,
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

    fn answer(&self, number: i64, answer: Value) {
        let file = self.answers.join(format!("AA-{number}.json"));
        std::fs::write(file, answer.to_string()).expect("written");
    }

    fn create(&self, title: &str, description: &str) -> i64 {
        let body = json!({"title": title, "description": description});
        let made = self.ok("POST", "/api/v1/projects/AA/issues", Some(body));
        made["number"].as_i64().expect("a number")
    }

    fn card(&self, number: i64) -> Value {
        self.ok("GET", &format!("/api/v1/projects/AA/issues/{number}"), None)
    }

    fn column(&self, state_type: &str, name: Option<&str>) -> i64 {
        let columns = self.ok("GET", "/api/v1/projects/AA/columns", None);
        columns
            .as_array()
            .expect("a list")
            .iter()
            .find(|c| c["state_type"] == state_type && name.is_none_or(|n| c["name"] == n))
            .and_then(|c| c["id"].as_i64())
            .expect("a column")
    }

    /// Waits until the card is as asked.
    fn until(&self, number: i64, what: &str, is: impl Fn(&Value) -> bool) -> Value {
        let until = Instant::now() + Duration::from_secs(60);
        loop {
            let card = self.card(number);
            if is(&card) {
                return card;
            }
            assert!(
                Instant::now() < until,
                "AA-{number} never {what}: {card}\nfirst run: {}",
                request(
                    &self.server.addr,
                    &self.owner,
                    "GET",
                    "/api/v1/runs/1/transcript.txt",
                    None,
                    None
                )
                .expect("answered")
                .body
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn in_column(&self, number: i64, column: i64) -> Value {
        self.until(number, "reached its column", |c| c["column_id"] == column)
    }

    /// Waits until `runs` triage runs of the card have ended.
    fn triaged(&self, number: i64, runs: i64) {
        let sql = format!(
            "SELECT COUNT(*) FROM run r JOIN issue i ON i.id = r.issue_id
             WHERE i.number = {number} AND r.workflow_node = 'triage' AND r.outcome IS NOT NULL"
        );
        let until = Instant::now() + Duration::from_secs(60);
        while count(&self.db, &sql) < runs {
            assert!(Instant::now() < until, "AA-{number}: no run {runs}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Project AA with the gate on and the starter workflow, without settle times.
fn board(dir: &Path) -> Board {
    let db = dir.join("test.db");
    let answers = dir.join("answers");
    std::fs::create_dir(&answers).expect("a folder");
    let owner = bootstrap(&db);
    let mut server = Server::spawn_with(&db, None, &[("AURORA_WORKFLOW_ENGINE", "1")]);
    server.wait_ready(READY).expect("ready");
    let mut board = Board {
        server,
        owner,
        answers,
        db,
        size: 0,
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
    let label = board.ok(
        "POST",
        "/api/v1/projects/AA/labels",
        Some(json!({"name": "size-S", "color": "#112233"})),
    );
    board.size = label["id"].as_i64().expect("a label");
    let command = fake_agent().display().to_string();
    let folder = board.answers.display().to_string();
    for (name, args) in [
        ("sorter", json!(["--triage", folder])),
        ("worker", json!([])),
    ] {
        board.ok(
            "POST",
            "/api/v1/agents",
            Some(json!({"name": name, "command": command, "args": args, "projects": ["AA"]})),
        );
    }
    let sorter = common::harness::count(&board.db, "SELECT id FROM user WHERE name = 'sorter'");
    board.ok(
        "PATCH",
        "/api/v1/projects/AA/intake",
        Some(json!({"enabled": true, "triage_agent_id": sorter})),
    );
    let mut template: Value =
        serde_json::from_str(include_str!("../../aurora-store/templates/starter.json"))
            .expect("the starter template");
    let workflow = &mut template["workflow"];
    for link in workflow["links"].as_array_mut().expect("links") {
        link["settle_seconds"] = json!(0);
    }
    // The test edits the board faster than the automatic pause allows, and
    // every card that becomes ready also starts the other nodes.
    workflow["burst"] = json!({"changes": 1000, "window_seconds": 1});
    workflow["budget"] = json!({"max_runs_per_day": 1000});
    let mut roles = json!({"Coordinator": "sorter"});
    for role in [
        "Planner",
        "Splitter",
        "Dispatcher",
        "Builder",
        "Validator",
        "Tester",
    ] {
        roles[role] = json!("worker");
    }
    board.ok(
        "POST",
        "/api/v1/projects/AA/workflow-templates/import",
        Some(json!({"template": template, "roles": roles})),
    );
    board.ok("POST", "/api/v1/projects/AA/workflows/starter/enable", None);
    board
}

#[test]
fn the_triage_node_decides_about_waiting_cards() {
    let dir = tempfile::tempdir().expect("a folder");
    let b = board(dir.path());
    let wanted = b.column("backlog", Some("Wanted"));
    let todo = b.column("unstarted", None);
    let canceled = b.column("canceled", None);
    let ready = |reason: &str, text: &str| {
        json!({"outcome": "ready", "reason": reason, "description": text,
               "labels": [b.size], "standalone_reason": "alone"})
    };

    // A complete card becomes ready; the original text stays.
    b.answer(1, ready("complete", "Goal: refined\nDone when: it works"));
    assert_eq!(b.create("complete", GOOD), 1);
    let card = b.in_column(1, todo);
    assert_eq!(card["description"], "Goal: refined\nDone when: it works");
    assert_eq!(card["original"]["description"], GOOD);

    // An incomplete card goes back with its questions.
    b.answer(
        2,
        json!({"outcome": "needs_info", "reason": "unclear", "questions": ["Which one?"]}),
    );
    assert_eq!(b.create("incomplete", "hm"), 2);
    let card = b.until(2, "got a question", |c| {
        c["readiness"]["open_question"] == "Which one?"
    });
    assert_eq!(card["column_id"], wanted);
    b.triaged(2, 1);

    // A person's edit triages it again.
    b.answer(2, ready("answered", GOOD));
    b.ok(
        "PATCH",
        "/api/v1/projects/AA/issues/2",
        Some(json!({"description": "The first one."})),
    );
    let card = b.in_column(2, todo);
    assert_eq!(card["original"]["description"], "hm");

    // A split creates linked cards.
    b.answer(
        3,
        json!({"outcome": "split", "reason": "two things", "cards": [
            {"title": "first half", "description": GOOD, "labels": [b.size], "ready": true},
            {"title": "second half", "description": GOOD, "labels": [b.size], "ready": true},
        ]}),
    );
    assert_eq!(b.create("big", "two things"), 3);
    let card = b.in_column(3, canceled);
    let parts = card["links"]["related"].as_array().expect("links");
    assert_eq!(parts.len(), 2, "{card}");
    for part in [4, 5] {
        assert_eq!(b.card(part)["column_id"], todo);
    }

    // A duplicate is linked.
    b.answer(
        6,
        json!({"outcome": "duplicate", "reason": "same", "duplicate_of": 1}),
    );
    assert_eq!(b.create("again", "the same thing"), 6);
    let card = b.in_column(6, canceled);
    assert_eq!(card["links"]["duplicates"][0]["number"], 1, "{card}");

    // While the node works the card says so; what it does not mark ready the
    // gate still refuses.
    b.answer(7, json!({"sleep_seconds": 3}));
    assert_eq!(b.create("undecided", GOOD), 7);
    b.until(7, "was being triaged", |c| {
        c["readiness"]["status"] == "triaging"
    });
    b.triaged(7, 1);
    assert_eq!(b.card(7)["readiness"]["status"], "waiting");
    let refused = request(
        &b.server.addr,
        &b.owner,
        "POST",
        "/api/v1/projects/AA/issues/7/move",
        Some(&json!({"column_id": todo})),
        None,
    )
    .expect("answered");
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert!(refused.body.contains("readiness gate"), "{}", refused.body);

    // An edit of a ready card brings it back and triages it again.
    b.answer(1, ready("still fine", "Goal: again\nDone when: it works"));
    b.ok(
        "PATCH",
        "/api/v1/projects/AA/issues/1",
        Some(json!({"description": "Goal: other\nDone when: it works"})),
    );
    b.triaged(1, 2);
    let card = b.in_column(1, todo);
    assert_eq!(card["description"], "Goal: again\nDone when: it works");
    assert_eq!(card["original"]["description"], GOOD);

    // An edit while the node works: its decision about the old text is
    // refused, and the new text is triaged.
    b.answer(8, {
        let mut late = ready("late", "Goal: stale\nDone when: never");
        late["sleep_seconds"] = json!(4);
        late
    });
    assert_eq!(b.create("moving", GOOD), 8);
    b.until(8, "was being triaged", |c| {
        c["readiness"]["status"] == "triaging"
    });
    b.answer(8, json!({"outcome": "backlog", "reason": "later"}));
    b.ok(
        "PATCH",
        "/api/v1/projects/AA/issues/8",
        Some(json!({"description": "Not now."})),
    );
    b.triaged(8, 2);
    let card = b.until(8, "left the wanted column", |c| c["column_id"] != wanted);
    assert_eq!(card["description"], "Not now.");

    let db = b.db.clone();
    drop(b);
    assert_checks_green(&db, "after triage");
}
