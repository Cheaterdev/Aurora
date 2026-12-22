//! Coordinator notes over HTTP against the real binary: who may pin, one pin
//! per project, repeating a request, archiving the pinned document, the
//! agent role, and that an agent without the project learns nothing.

use std::time::Duration;

use serde_json::{Value, json};

use crate::common;
use common::harness::{Server, bootstrap, request};

const READY: Duration = Duration::from_secs(60);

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

fn agent_key(addr: &str, owner: &str, name: &str, projects: &[&str]) -> String {
    let made = ok(
        addr,
        owner,
        "POST",
        "/api/v1/agents",
        Some(json!({"name": name, "command": "x", "projects": projects, "create_key": true})),
    );
    made["key"].as_str().expect("key").to_string()
}

fn document(addr: &str, owner: &str, project: &str, title: &str, body: &str) -> i64 {
    ok(
        addr,
        owner,
        "POST",
        &format!("/api/v1/projects/{project}/documents"),
        Some(json!({"title": title, "body": body})),
    )["id"]
        .as_i64()
        .expect("id")
}

#[test]
fn notes_are_pinned_by_an_owner_one_per_project_and_unpinned_when_archived() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = Server::spawn(&db, None);
    server.wait_ready(READY).expect("ready");
    let addr = server.addr.clone();

    for key in ["TRK", "OTH"] {
        ok(
            &addr,
            &owner,
            "POST",
            "/api/v1/projects",
            Some(json!({"key": key, "name": key})),
        );
    }
    let notes = document(&addr, &owner, "TRK", "Coordinator notes", "state of play");
    let second = document(&addr, &owner, "TRK", "Other notes", "x");
    let elsewhere = document(&addr, &owner, "OTH", "Elsewhere", "x");

    let none = ok(&addr, &owner, "GET", "/api/v1/projects/TRK/notes", None);
    assert_eq!(none["pinned"], Value::Null);
    assert_eq!(none["project"], "TRK");

    let worker = agent_key(&addr, &owner, "worker", &["TRK"]);
    let (status, _) = call(
        &addr,
        &worker,
        "PUT",
        "/api/v1/projects/TRK/notes",
        Some(json!({"document_id": notes})),
    );
    assert_eq!(status, 403, "an agent cannot pin");

    // Another project's document, and one that is not there.
    for bad in [elsewhere, 99_999] {
        let (status, _) = call(
            &addr,
            &owner,
            "PUT",
            "/api/v1/projects/TRK/notes",
            Some(json!({"document_id": bad})),
        );
        assert_eq!(status, 404, "document {bad}");
    }
    let (status, _) = call(
        &addr,
        &owner,
        "PUT",
        "/api/v1/projects/TRK/notes",
        Some(json!({"document_id": notes, "extra": 1})),
    );
    assert_eq!(status, 422, "unknown fields are refused");

    // A repeated request with the same request id answers the same, once.
    let body = json!({"document_id": notes});
    let first = request(
        &addr,
        &owner,
        "PUT",
        "/api/v1/projects/TRK/notes",
        Some(&body),
        Some("pin-notes-0001"),
    )
    .expect("answered");
    assert_eq!(first.status, 200);
    let again = request(
        &addr,
        &owner,
        "PUT",
        "/api/v1/projects/TRK/notes",
        Some(&body),
        Some("pin-notes-0001"),
    )
    .expect("answered");
    assert!(again.replayed());
    assert_eq!(again.body, first.body);

    let got = ok(&addr, &owner, "GET", "/api/v1/projects/TRK/notes", None);
    assert_eq!(got["pinned"]["document_id"], notes);
    assert_eq!(got["pinned"]["title"], "Coordinator notes");
    assert_eq!(got["pinned"]["chars"], "state of play".len());
    // An agent of the project reads which document it is.
    let seen = ok(&addr, &worker, "GET", "/api/v1/projects/TRK/notes", None);
    assert_eq!(seen["pinned"]["document_id"], notes);

    // One pin per project: another document replaces it.
    let swapped = ok(
        &addr,
        &owner,
        "PUT",
        "/api/v1/projects/TRK/notes",
        Some(json!({"document_id": second})),
    );
    assert_eq!(swapped["pinned"]["document_id"], second);

    // Archiving the pinned document unpins it.
    ok(
        &addr,
        &owner,
        "POST",
        &format!("/api/v1/projects/TRK/documents/{second}/archive"),
        None,
    );
    let after = ok(&addr, &owner, "GET", "/api/v1/projects/TRK/notes", None);
    assert_eq!(after["pinned"], Value::Null);

    ok(
        &addr,
        &owner,
        "PUT",
        "/api/v1/projects/TRK/notes",
        Some(json!({"document_id": notes})),
    );
    let (status, _) = call(&addr, &worker, "DELETE", "/api/v1/projects/TRK/notes", None);
    assert_eq!(status, 403, "an agent cannot unpin");
    let gone = ok(&addr, &owner, "DELETE", "/api/v1/projects/TRK/notes", None);
    assert_eq!(gone["pinned"], Value::Null);

    let events = ok(&addr, &owner, "GET", "/api/v1/events?limit=500", None);
    let kinds: Vec<&str> = events
        .as_array()
        .or_else(|| events["events"].as_array())
        .expect("a list of events")
        .iter()
        .filter_map(|e| e["kind"].as_str())
        .filter(|k| k.starts_with("project.notes_"))
        .collect();
    assert_eq!(
        kinds,
        [
            "project.notes_pinned",
            "project.notes_pinned",
            "project.notes_unpinned",
            "project.notes_pinned",
            "project.notes_unpinned"
        ]
    );
}

#[test]
fn an_agent_without_the_project_learns_nothing_about_its_notes() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = Server::spawn(&db, None);
    server.wait_ready(READY).expect("ready");
    let addr = server.addr.clone();

    for key in ["TRK", "OTH"] {
        ok(
            &addr,
            &owner,
            "POST",
            "/api/v1/projects",
            Some(json!({"key": key, "name": key})),
        );
    }
    let notes = document(&addr, &owner, "TRK", "Notes", "a secret plan");
    ok(
        &addr,
        &owner,
        "PUT",
        "/api/v1/projects/TRK/notes",
        Some(json!({"document_id": notes})),
    );
    let outsider = agent_key(&addr, &owner, "outsider", &["OTH"]);
    for path in [
        "/api/v1/projects/TRK/notes".to_string(),
        format!("/api/v1/projects/TRK/documents/{notes}"),
    ] {
        let reply = request(&addr, &outsider, "GET", &path, None, None).expect("answered");
        assert_eq!(reply.status, 403, "{path}");
        assert!(!reply.body.contains("secret"), "{path}: {}", reply.body);
        assert!(!reply.body.contains("Notes"), "{path}: {}", reply.body);
    }
}

#[test]
fn the_agent_role_is_set_by_the_owner_and_defaults_to_worker() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = Server::spawn(&db, None);
    server.wait_ready(READY).expect("ready");
    let addr = server.addr.clone();

    let made = ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/agents",
        Some(json!({"name": "lead", "command": "x"})),
    );
    assert_eq!(made["role"], "worker");
    let id = made["id"].as_i64().expect("id");
    let patched = ok(
        &addr,
        &owner,
        "PATCH",
        &format!("/api/v1/agents/{id}"),
        Some(json!({"role": "coordinator"})),
    );
    assert_eq!(patched["role"], "coordinator");
    let (status, _) = call(
        &addr,
        &owner,
        "PATCH",
        &format!("/api/v1/agents/{id}"),
        Some(json!({"role": "boss"})),
    );
    assert_eq!(status, 422);
    let coordinator = ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/agents",
        Some(json!({"name": "chief", "command": "x", "role": "coordinator"})),
    );
    assert_eq!(coordinator["role"], "coordinator");
}
