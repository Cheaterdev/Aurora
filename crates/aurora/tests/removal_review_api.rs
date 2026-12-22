//! The starter workflow's removal review node against the real binary: the
//! fake agent reviews removal requests and tries what it may not do.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::common;
use common::harness::{Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);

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
    /// Where the calls of the reviewing agent are read from.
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

    fn card(&self, number: i64) -> Value {
        self.ok("GET", &format!("/api/v1/projects/AA/issues/{number}"), None)
    }

    /// Asks for the card to be canceled, waits for its review run to end and
    /// returns that run's transcript. `busy` is a run in flight on the card:
    /// the review must not start before it is canceled.
    fn review(&self, number: i64, busy: Option<i64>, calls: Value) -> String {
        let file = self.calls.join(format!("AA-{number}.json"));
        std::fs::write(file, calls.to_string()).expect("written");
        self.ok(
            "POST",
            &format!("/api/v1/projects/AA/issues/{number}/removal"),
            Some(json!({"request": {"reason": "not needed"}})),
        );
        if let Some(run) = busy {
            std::thread::sleep(Duration::from_secs(2));
            let started = format!(
                "SELECT COUNT(*) FROM workflow_firing f JOIN issue i ON i.id = f.issue_id
                 WHERE i.number = {number} AND f.state <> 'pending'"
            );
            assert_eq!(count(&self.db, &started), 0, "AA-{number} did not wait");
            self.ok("POST", &format!("/api/v1/runs/{run}/cancel"), None);
        }
        let sql = format!(
            "SELECT COALESCE(MAX(r.id), 0) FROM run r JOIN issue i ON i.id = r.issue_id
             WHERE i.number = {number} AND r.workflow_node = 'removal-review'
               AND r.status NOT IN ('queued', 'starting', 'running')"
        );
        let until = Instant::now() + Duration::from_secs(60);
        let run = loop {
            let run = count(&self.db, &sql);
            if run > 0 {
                break run;
            }
            assert!(Instant::now() < until, "AA-{number} was never reviewed");
            std::thread::sleep(Duration::from_millis(100));
        };
        request(
            &self.server.addr,
            &self.owner,
            "GET",
            &format!("/api/v1/runs/{run}/transcript.txt"),
            None,
            None,
        )
        .expect("answered")
        .body
    }

    fn comments(&self, number: i64) -> String {
        let path = format!("/api/v1/projects/AA/issues/{number}/comments");
        self.ok("GET", &path, None).to_string()
    }
}

/// Cards 1 blocks 2, 2 blocks 3, 3 blocks 6; cards 4, 5 and 7 stand alone. Then
/// the starter workflow is turned on, with its removal link only.
fn board(dir: &Path) -> Board {
    let db = dir.join("test.db");
    let calls = dir.join("calls");
    std::fs::create_dir(&calls).expect("a folder");
    let owner = bootstrap(&db);
    let mut server = Server::spawn_with(&db, None, &[("AURORA_WORKFLOW_ENGINE", "1")]);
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
    let columns = board.ok("GET", "/api/v1/projects/AA/columns", None);
    let todo = columns
        .as_array()
        .expect("a list")
        .iter()
        .find(|c| c["state_type"] == "unstarted")
        .expect("a column")["id"]
        .clone();
    for number in 1..=7 {
        board.ok(
            "POST",
            "/api/v1/projects/AA/issues",
            Some(json!({"title": format!("card {number}")})),
        );
        board.ok(
            "POST",
            &format!("/api/v1/projects/AA/issues/{number}/move"),
            Some(json!({"column_id": todo})),
        );
    }
    for (from, to) in [(1, 2), (2, 3), (3, 6)] {
        board.ok(
            "POST",
            &format!("/api/v1/projects/AA/issues/{from}/links"),
            Some(json!({"kind": "blocks", "to": to})),
        );
    }
    let command = fake_agent().display().to_string();
    let folder = board.calls.display().to_string();
    for (name, args) in [
        ("reviewer", json!(["--calls", folder])),
        ("worker", json!(["--sleep", "120"])),
    ] {
        board.ok(
            "POST",
            "/api/v1/agents",
            Some(json!({"name": name, "command": command, "args": args, "projects": ["AA"]})),
        );
    }
    board.ok(
        "PATCH",
        "/api/v1/projects/AA/intake",
        Some(json!({"review_removals": true})),
    );
    let mut template: Value =
        serde_json::from_str(include_str!("../../aurora-store/templates/starter.json"))
            .expect("the starter template");
    let workflow = &mut template["workflow"];
    let nodes = workflow["nodes"].as_array_mut().expect("nodes");
    nodes.retain(|n| n["key"] == "removal-review");
    let links = workflow["links"].as_array_mut().expect("links");
    links.retain(|l| l["key"] == "removal-requested");
    links[0]["settle_seconds"] = json!(0);
    board.ok(
        "POST",
        "/api/v1/projects/AA/workflow-templates/import",
        Some(json!({"template": template, "roles": {"Planner": "reviewer"}})),
    );
    board.ok("POST", "/api/v1/projects/AA/workflows/starter/enable", None);
    board
}

fn review_call(options: Value) -> Value {
    json!({"tool": "review_removal",
           "arguments": {"options": options, "recommended": 1, "why": "least is lost"}})
}

#[test]
fn the_review_node_offers_valid_options_and_removes_nothing() {
    let dir = tempfile::tempdir().expect("a folder");
    let b = board(dir.path());
    let canceled = count(
        &b.db,
        "SELECT id FROM \"column\" WHERE state_type = 'canceled'",
    );

    // A leaf card: what it may not do is refused, then the simple options.
    let column = b.card(4)["column_id"].clone();
    let said = b.review(
        4,
        None,
        json!([
            {"tool": "move_issue", "arguments": {"column_id": canceled}},
            {"tool": "archive_issue", "arguments": {}},
            review_call(json!([{"kind": "cancel_cascade", "with": [1]}])),
            review_call(json!([{"kind": "cancel_reconnect"}, {"kind": "merge", "into": 4}])),
            review_call(json!([
                {"kind": "cancel_reconnect"},
                {"kind": "park"},
                {"kind": "keep", "reason": "still useful"},
            ])),
        ]),
    );
    for refused in ["move_issue", "archive_issue"] {
        let line = format!("CALL {refused}: http 200 error=true");
        assert!(said.contains(&line), "{said}");
    }
    let reviews: Vec<&str> = said
        .lines()
        .filter(|l| l.starts_with("CALL review_removal"))
        .collect();
    assert_eq!(
        reviews,
        [
            "CALL review_removal: http 200 error=true",
            "CALL review_removal: http 200 error=true",
            "CALL review_removal: http 200 error=false",
        ],
        "{said}"
    );
    let card = b.card(4);
    assert_eq!(
        (&card["column_id"], &card["archived"]),
        (&column, &json!(false))
    );
    let options = &card["removal"]["options"];
    assert_eq!(options.as_array().map(Vec::len), Some(3), "{card}");
    assert_eq!(options[0]["plan"]["remove"], json!([4]));
    assert_eq!(options[0]["plan"]["link"], json!([]));
    assert_eq!(options[0]["recommended"], "least is lost");
    assert!(b.comments(4).contains("remove only this card"));

    // A card that blocks others, while one of them has a run in flight.
    let agent = count(
        &b.db,
        "SELECT a.id FROM agent a JOIN user u ON u.id = a.user_id WHERE u.name = 'worker'",
    );
    b.ok(
        "POST",
        &format!("/api/v1/agents/{agent}/runs"),
        Some(json!({"issue": "AA-3"})),
    );
    let busy = count(&b.db, "SELECT MAX(id) FROM run");
    let said = b.review(
        2,
        None,
        json!([review_call(json!([
            {"kind": "cancel_reconnect"},
            {"kind": "cancel_cascade", "with": [3]},
            {"kind": "merge", "into": 5},
        ]))]),
    );
    assert!(
        said.contains(&format!("run {busy} on AA-3 by worker")),
        "{said}"
    );
    assert!(said.contains("Blocks:\n- AA-3 \"card 3\""), "{said}");
    let card = b.card(2);
    let options = &card["removal"]["options"];
    let ends = |option: usize, list: &str| -> Vec<(String, i64, i64)> {
        options[option]["plan"][list]
            .as_array()
            .expect("links")
            .iter()
            .map(|l| {
                // A removed link starts with its id.
                let at = usize::from(list == "unlink");
                (
                    l[at].as_str().expect("a kind").to_string(),
                    l[at + 1].as_i64().expect("from"),
                    l[at + 2].as_i64().expect("to"),
                )
            })
            .collect()
    };
    let blocks = |from, to| ("blocks".to_string(), from, to);
    assert_eq!(options[0]["plan"]["remove"], json!([2]));
    assert_eq!(ends(0, "unlink"), [blocks(2, 3)]);
    assert_eq!(ends(0, "link"), [blocks(1, 3)]);
    assert_eq!(options[1]["plan"]["remove"], json!([2, 3]));
    assert_eq!(ends(1, "unlink"), [blocks(3, 6)]);
    assert_eq!(ends(1, "link"), [blocks(1, 6)]);
    assert_eq!(options[2]["plan"]["remove"], json!([2]));
    assert_eq!(ends(2, "unlink"), [blocks(1, 2), blocks(2, 3)]);
    assert_eq!(
        ends(2, "link"),
        [blocks(1, 5), blocks(5, 3), ("duplicates".to_string(), 2, 5)]
    );
    let warning = format!("run {busy} is in flight on AA-3: the choice waits for it");
    assert!(
        options[1]["warnings"].to_string().contains(&warning),
        "{card}"
    );
    let comments = b.comments(2);
    assert!(comments.contains(&warning), "{comments}");
    assert!(
        comments.contains("merging into AA-6 would make a cycle"),
        "{comments}"
    );
    b.ok("POST", &format!("/api/v1/runs/{busy}/cancel"), None);

    // A request the node cannot assess goes back with the reason. The card has
    // a run in flight: the review waits for it to end.
    b.ok(
        "POST",
        &format!("/api/v1/agents/{agent}/runs"),
        Some(json!({"issue": "AA-7"})),
    );
    let own = count(&b.db, "SELECT MAX(id) FROM run");
    let said = b.review(
        7,
        Some(own),
        json!([{"tool": "review_removal",
                "arguments": {"cannot_assess": "the card says nothing"}}]),
    );
    assert!(
        said.contains("CALL review_removal: http 200 error=false"),
        "{said}"
    );
    assert_eq!(b.card(7)["removal"]["options"], json!([]));
    assert!(b.comments(7).contains("the card says nothing"));
    assert_eq!(
        count(
            &b.db,
            "SELECT COUNT(*) FROM event WHERE kind = 'issue.removal_decided'"
        ),
        0
    );

    let db = b.db.clone();
    drop(b);
    assert_checks_green(&db, "after the reviews");
}
