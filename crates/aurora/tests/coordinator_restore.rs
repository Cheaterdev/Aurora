//! Coordinator notes survive a backup and a restore onto a fresh folder: the
//! pin and the agent role come back, and a coordinator run started on the
//! restored data file alone is told the notes, the handoffs and the board.

use crate::common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use aurora_store::snapshot;
use common::harness::{Server, bootstrap, request};
use serde_json::{Value, json};

const READY: Duration = Duration::from_secs(60);
const NOTES: &str = "NOTES-MARKER: ship the importer before the exporter";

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

fn aurora(args: &[&str]) -> String {
    let out = Command::new(common::harness::BIN)
        .args(args)
        .env_remove("AURORA_TEST_FAILPOINT")
        .output()
        .expect("run aurora");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "aurora {args:?}: {text}");
    text
}

fn column(addr: &str, key: &str, state_type: &str) -> i64 {
    let columns = ok(addr, key, "GET", "/api/v1/projects/DEMO/columns", None);
    columns
        .as_array()
        .expect("columns")
        .iter()
        .find(|c| c["state_type"] == state_type)
        .and_then(|c| c["id"].as_i64())
        .unwrap_or_else(|| panic!("no {state_type} column"))
}

struct Seeded {
    agent: i64,
}

/// A project with a pinned notes document, a finished card with a worker's
/// handoff, a `decision` card, a card waiting for confirmation, an open card
/// in progress, and a coordinator agent that runs the fake agent.
fn seed(addr: &str, key: &str) -> Seeded {
    ok(
        addr,
        key,
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "DEMO", "name": "Demo"})),
    );
    ok(
        addr,
        key,
        "POST",
        "/api/v1/projects/DEMO/issue-types",
        Some(json!({"name": "Task"})),
    );
    let label = ok(
        addr,
        key,
        "POST",
        "/api/v1/projects/DEMO/labels",
        Some(json!({"name": "decision"})),
    )["id"]
        .as_i64()
        .expect("label id");
    let worker = ok(
        addr,
        key,
        "POST",
        "/api/v1/agents",
        Some(json!({"name": "worker", "command": "x", "projects": ["DEMO"], "create_key": true})),
    )["key"]
        .as_str()
        .expect("key")
        .to_string();

    let titles = ["Finished card", "Pick a database", "Check the look", "Plan"];
    for title in titles {
        let body = if title == "Pick a database" {
            json!({"title": title, "labels": [label]})
        } else {
            json!({"title": title})
        };
        ok(
            addr,
            key,
            "POST",
            "/api/v1/projects/DEMO/issues",
            Some(body),
        );
    }
    let done = column(addr, key, "completed");
    let started = column(addr, key, "started");

    ok(
        addr,
        &worker,
        "POST",
        "/api/v1/projects/DEMO/issues/1/comments",
        Some(json!({"body": "HANDOFF-MARKER the importer is done\nsecond line stays out"})),
    );
    ok(
        addr,
        &worker,
        "POST",
        "/api/v1/projects/DEMO/issues/1/move",
        Some(json!({"column_id": done})),
    );
    ok(
        addr,
        key,
        "PUT",
        "/api/v1/projects/DEMO/issues/3/confirmation",
        Some(json!({"required": true})),
    );
    let (status, held) = call(
        addr,
        &worker,
        "POST",
        "/api/v1/projects/DEMO/issues/3/move",
        Some(json!({"column_id": done, "note": "Look at the header"})),
    );
    assert_eq!(status, 409, "{held}");
    ok(
        addr,
        key,
        "POST",
        "/api/v1/projects/DEMO/issues/4/move",
        Some(json!({"column_id": started})),
    );

    let notes = ok(
        addr,
        key,
        "POST",
        "/api/v1/projects/DEMO/documents",
        Some(json!({"title": "Coordinator notes", "body": NOTES})),
    )["id"]
        .as_i64()
        .expect("document id");
    ok(
        addr,
        key,
        "PUT",
        "/api/v1/projects/DEMO/notes",
        Some(json!({"document_id": notes})),
    );

    let made = ok(
        addr,
        key,
        "POST",
        "/api/v1/agents",
        Some(json!({
            "name": "chief",
            "command": fake_agent().display().to_string(),
            "args": ["--say", "coordinated"],
            "projects": ["DEMO"],
            "role": "coordinator",
        })),
    );
    Seeded {
        agent: made["id"]
            .as_i64()
            .or(made["agent"]["id"].as_i64())
            .expect("agent id"),
    }
}

/// Backs up the live data file at `db` and restores it into a new folder;
/// returns the restored data file and the manifest.
fn backup_and_restore(root: &Path, db: &Path) -> (PathBuf, snapshot::Manifest) {
    let backups = root.join("backups");
    aurora(&[
        "backup",
        "--db",
        db.to_str().expect("utf-8"),
        "--to",
        backups.to_str().expect("utf-8"),
    ]);
    let folder = snapshot::list(&backups).pop().expect("a backup");
    let manifest = snapshot::verify(&folder).expect("the backup verifies");
    let target = root.join("fresh").join("aurora.db");
    aurora(&[
        "restore",
        folder.to_str().expect("utf-8"),
        "--db",
        target.to_str().expect("utf-8"),
    ]);
    (target, manifest)
}

fn query<T: aurora_store::rusqlite::types::FromSql>(db: &Path, sql: &str) -> T {
    let conn = aurora_store::rusqlite::Connection::open_with_flags(
        db,
        aurora_store::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open read-only");
    conn.query_row(sql, [], |r| r.get(0)).expect("a row")
}

#[test]
fn a_backup_and_a_restore_keep_the_pinned_notes_and_the_agent_role() {
    let dir = tempfile::tempdir().expect("a folder");
    let live = dir.path().join("live");
    std::fs::create_dir_all(&live).expect("folder");
    let db = live.join("aurora.db");
    let key = bootstrap(&db);
    let mut server = Server::spawn(&db, None);
    server.wait_ready(READY).expect("ready");
    let seeded = seed(&server.addr, &key);
    let pinned: i64 = query(&db, "SELECT notes_document_id FROM project");

    let (restored, manifest) = backup_and_restore(dir.path(), &db);
    server.kill();

    assert_eq!(manifest.tables["project"], 1);
    assert_eq!(manifest.tables["document"], 1);
    assert_eq!(
        manifest.tables["agent"], 2,
        "the worker and the coordinator"
    );
    assert_eq!(manifest.tables["issue"], 4);
    assert_eq!(
        query::<i64>(&restored, "SELECT notes_document_id FROM project"),
        pinned
    );
    assert_eq!(
        query::<String>(
            &restored,
            &format!("SELECT role FROM agent WHERE id = {}", seeded.agent)
        ),
        "coordinator"
    );
    assert_eq!(
        query::<String>(
            &restored,
            "SELECT role FROM agent WHERE id <> (SELECT id FROM agent WHERE role = 'coordinator')"
        ),
        "worker"
    );
    common::harness::assert_checks_green(&restored, "after the restore");
}

#[test]
fn a_coordinator_run_on_a_restored_data_file_is_told_the_notes_handoffs_and_board() {
    let dir = tempfile::tempdir().expect("a folder");
    let live = dir.path().join("live");
    std::fs::create_dir_all(&live).expect("folder");
    let db = live.join("aurora.db");
    let key = bootstrap(&db);
    let mut server = Server::spawn(&db, None);
    server.wait_ready(READY).expect("ready");
    seed(&server.addr, &key);
    let (restored, _) = backup_and_restore(dir.path(), &db);
    server.kill();
    drop(server);
    // Nothing of the old folder is used from here on.
    std::fs::remove_dir_all(&live).expect("remove the old data");

    let mut fresh = Server::spawn(&restored, None);
    fresh.wait_ready(READY).expect("the restored server starts");
    let addr = fresh.addr.clone();
    let agents = ok(&addr, &key, "GET", "/api/v1/agents", None);
    let chief = agents
        .as_array()
        .expect("agents")
        .iter()
        .find(|a| a["role"] == "coordinator")
        .expect("the coordinator survived the restore");
    let id = chief["id"].as_i64().expect("id");

    let run = ok(
        &addr,
        &key,
        "POST",
        &format!("/api/v1/agents/{id}/runs"),
        Some(json!({"issue": "DEMO-4"})),
    );
    let run_id = run["id"].as_i64().expect("run id");
    let started = Instant::now();
    let finished = loop {
        let run = ok(&addr, &key, "GET", &format!("/api/v1/runs/{run_id}"), None);
        match run["status"].as_str() {
            Some("succeeded") => break run,
            Some("failed" | "interrupted" | "cancelled") => panic!("the run ended: {run}"),
            _ => {}
        }
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the run never finished: {run}"
        );
        std::thread::sleep(Duration::from_millis(50));
    };
    let message = finished["message"].as_str().expect("the first message");

    // The stored message is what the agent really read: it echoes its input.
    let path = format!("/api/v1/runs/{run_id}/transcript.txt");
    let transcript = request(&addr, &key, "GET", &path, None, None).expect("answered");
    assert_eq!(transcript.status, 200, "{}", transcript.body);
    let output = transcript.body.replace('\r', "");
    let echoed = output
        .split_once("STDIN-BEGIN\n")
        .and_then(|(_, rest)| rest.split_once("\nSTDIN-END"))
        .map(|(input, _)| input)
        .unwrap_or_else(|| panic!("the agent echoed no input: {output}"));
    assert_eq!(echoed.trim_end(), message.replace('\r', "").trim_end());

    assert!(message.contains(NOTES), "{message}");
    assert!(message.contains("## Handoffs"), "{message}");
    assert!(
        message.contains("DEMO-1 Finished card") && message.contains("HANDOFF-MARKER the importer"),
        "{message}"
    );
    assert!(!message.contains("second line stays out"), "{message}");
    assert!(message.contains("- backlog: 2\n"), "{message}");
    assert!(message.contains("- unstarted: 0\n"), "{message}");
    assert!(message.contains("- completed: 1\n"), "{message}");
    assert!(message.contains("- started: 1\n"), "{message}");
    assert!(message.contains("- canceled: 0"), "{message}");
    assert!(message.contains("## Needs a person"), "{message}");
    assert!(
        message.contains("DEMO-2 Pick a database (labelled decision)"),
        "{message}"
    );
    assert!(
        message.contains("DEMO-3 Check the look (waiting for confirmation)"),
        "{message}"
    );
    assert!(
        !message.contains("DEMO-1 Finished card (") && !message.contains("DEMO-4 Plan ("),
        "{message}"
    );
    fresh.kill();
}
