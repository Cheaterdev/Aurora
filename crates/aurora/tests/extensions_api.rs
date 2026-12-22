//! Extensions over HTTP and MCP against the real binary: registration, the
//! key, the permission gate, the event feed and its cursor across a restart,
//! the lifecycle, the sample extension end to end, and a kill in the middle of
//! a registration.

use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use serde_json::{Value, json};

use crate::common;
use common::harness::{Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);

fn start(db: &std::path::Path, failpoint: Option<&str>) -> Server {
    let mut server = Server::spawn(db, failpoint);
    server.wait_ready(READY).expect("ready");
    server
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

fn rpc(addr: &str, key: &str, method: &str, params: Value) -> Value {
    let message = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let reply = request(addr, key, "POST", "/mcp", Some(&message), None).expect("answered");
    reply.json()
}

fn manifest(name: &str, permissions: &[&str]) -> Value {
    json!({
        "name": name, "version": "1.0.0", "api_version": 1,
        "description": "A test extension.", "permissions": permissions,
    })
}

/// Registers and returns (id, key).
fn register(addr: &str, owner: &str, body: Value) -> (i64, String) {
    let made = ok(addr, owner, "POST", "/api/v1/extensions", Some(body));
    (
        made["id"].as_i64().expect("id"),
        made["key"].as_str().expect("key").to_string(),
    )
}

/// A project TRK with one issue type, a started and a completed column and
/// one issue; returns (started column, completed column).
fn board(addr: &str, owner: &str) -> (i64, i64) {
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
    let columns = ok(addr, owner, "GET", "/api/v1/projects/TRK/columns", None);
    let find = |state: &str| {
        columns
            .as_array()
            .and_then(|list| list.iter().find(|c| c["state_type"] == state))
            .and_then(|c| c["id"].as_i64())
            .expect("a column of that kind")
    };
    let (started, done) = (find("started"), find("completed"));
    ok(
        addr,
        owner,
        "POST",
        "/api/v1/projects/TRK/issues",
        Some(json!({"title": "one", "column_id": started})),
    );
    (started, done)
}

#[test]
fn registration_is_checked_the_key_is_shown_once_and_a_repeat_applies_once() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let server = start(&db, None);
    let addr = server.addr.clone();

    let post = |body: Value| call(&addr, &owner, "POST", "/api/v1/extensions", Some(body));
    for (label, body) in [
        ("bad name", manifest("Not A Slug", &[])),
        (
            "unknown permission",
            manifest("ext", &["issues.read", "issues.nuke"]),
        ),
        (
            "unsupported api_version",
            json!({"name": "ext", "version": "1.0.0", "api_version": 2, "permissions": []}),
        ),
        (
            "bad version",
            json!({"name": "ext", "version": "one", "api_version": 1, "permissions": []}),
        ),
    ] {
        let (status, body) = post(body);
        assert_eq!(status, 422, "{label}: {body}");
        assert!(
            body["error"].as_str().is_some_and(|e| !e.is_empty()),
            "{label}"
        );
    }
    let (status, body) = post(manifest("ext", &["issues.nuke"]));
    assert_eq!(status, 422);
    assert!(
        body["error"].as_str().unwrap_or("").contains("issues.nuke"),
        "{body}"
    );
    let (status, body) = post(json!({"name": "ext", "version": "1.0.0"}));
    assert!(
        (400..500).contains(&status),
        "a missing field is refused: {status} {body}"
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM extension"), 0);

    // The same request id twice: one extension, and the replay never repeats the key.
    let body = manifest("sample", &["events.read", "issues.read"]);
    let first = request(
        &addr,
        &owner,
        "POST",
        "/api/v1/extensions",
        Some(&body),
        Some("register-sample-1"),
    )
    .expect("answered");
    assert_eq!(first.status, 201, "{}", first.body);
    let key = first.json()["key"].as_str().expect("a key").to_string();
    assert!(key.starts_with("aur_"));
    assert!(first.headers.contains("no-store"));
    let again = request(
        &addr,
        &owner,
        "POST",
        "/api/v1/extensions",
        Some(&body),
        Some("register-sample-1"),
    )
    .expect("answered");
    assert_eq!(again.status, 201);
    assert!(again.replayed());
    assert!(
        !again.body.contains(&key),
        "a replay must not hold the secret"
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM extension"), 1);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM api_key WHERE name LIKE 'extension %'"
        ),
        1
    );

    // Another registration of the name is a conflict.
    let (status, _) = post(body.clone());
    assert_eq!(status, 409);

    // The key is never shown again; the manifest and permissions are.
    let id = first.json()["id"].as_i64().expect("id");
    let shown = ok(
        &addr,
        &owner,
        "GET",
        &format!("/api/v1/extensions/{id}"),
        None,
    );
    assert_eq!(shown["permissions"], json!(["events.read", "issues.read"]));
    assert_eq!(shown["enabled"], true);
    assert!(!shown.to_string().contains(&key));
    let listed = ok(&addr, &owner, "GET", "/api/v1/extensions", None);
    assert!(!listed.to_string().contains(&key[4..]));
    let keys = ok(
        &addr,
        &owner,
        "GET",
        &format!("/api/v1/keys?user_id={}", shown["user_id"]),
        None,
    );
    assert!(!keys.to_string().contains(&key[4..]));

    // Only the owner registers: an agent's key and an extension's own key are refused.
    let (status, _) = call(
        &addr,
        &key,
        "POST",
        "/api/v1/extensions",
        Some(manifest("other", &[])),
    );
    assert_eq!(status, 403);

    // The secret is in no event and no log line.
    assert_eq!(
        count(
            &db,
            &format!(
                "SELECT COUNT(*) FROM event WHERE payload_json LIKE '%{}%'",
                &key[4..]
            )
        ),
        0
    );
    assert!(
        !server.log_text().contains(&key[4..]),
        "the key must not be logged"
    );
    assert_checks_green(&db, "after registering");
}

#[test]
fn the_gate_names_the_missing_permission_for_rest_and_mcp() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let server = start(&db, None);
    let addr = server.addr.clone();
    board(&addr, &owner);
    let (_, reader) = register(
        &addr,
        &owner,
        manifest("reader", &["events.read", "issues.read"]),
    );
    let (_, writer) = register(
        &addr,
        &owner,
        manifest("writer", &["issues.read", "issues.write", "comments.write"]),
    );

    // Allowed reads.
    ok(&addr, &reader, "GET", "/api/v1/projects", None);
    ok(&addr, &reader, "GET", "/api/v1/projects/TRK/issues", None);
    ok(&addr, &reader, "GET", "/api/v1/projects/TRK/issues/1", None);
    let me = ok(&addr, &reader, "GET", "/api/v1/auth/me", None);
    assert_eq!(me["user"]["kind"], "extension");
    let own = ok(&addr, &reader, "GET", "/api/v1/extensions/self", None);
    assert_eq!(own["extension"]["name"], "reader");
    assert_eq!(own["api_version"], 1);

    // Writes without the permission: 403 naming it, and nothing changes.
    let (status, body) = call(
        &addr,
        &reader,
        "POST",
        "/api/v1/projects/TRK/issues",
        Some(json!({"title": "no"})),
    );
    assert_eq!(status, 403);
    assert!(
        body["error"]
            .as_str()
            .unwrap_or("")
            .contains("issues.write"),
        "{body}"
    );
    let (status, body) = call(
        &addr,
        &reader,
        "POST",
        "/api/v1/projects/TRK/issues/1/comments",
        Some(json!({"body": "hi"})),
    );
    assert_eq!(status, 403);
    assert!(
        body["error"]
            .as_str()
            .unwrap_or("")
            .contains("comments.write"),
        "{body}"
    );
    let (status, body) = call(
        &addr,
        &reader,
        "GET",
        "/api/v1/projects/TRK/issues/1/comments",
        None,
    );
    assert_eq!(status, 403);
    assert!(
        body["error"]
            .as_str()
            .unwrap_or("")
            .contains("comments.read"),
        "{body}"
    );
    let (status, body) = call(
        &addr,
        &reader,
        "GET",
        "/api/v1/projects/TRK/documents",
        None,
    );
    assert_eq!(status, 403);
    assert!(
        body["error"]
            .as_str()
            .unwrap_or("")
            .contains("documents.read"),
        "{body}"
    );
    assert_eq!(count(&db, "SELECT COUNT(*) FROM issue"), 1);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM comment"), 0);

    // Allowed writes with the permission, recorded as the extension.
    ok(
        &addr,
        &writer,
        "POST",
        "/api/v1/projects/TRK/issues/1/comments",
        Some(json!({"body": "from the writer"})),
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM comment c JOIN user u ON u.id = c.author_id WHERE u.name = 'writer'"
        ),
        1
    );
    let created = ok(
        &addr,
        &writer,
        "POST",
        "/api/v1/projects/TRK/issues",
        Some(json!({"title": "two"})),
    );
    assert_eq!(created["number"], 2);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event e JOIN user u ON u.id = e.actor_id
             WHERE u.name = 'writer' AND e.kind = 'issue.created'"
        ),
        1
    );

    // Endpoints no permission covers, whatever the extension holds.
    for (method, path) in [
        ("GET", "/api/v1/users"),
        ("GET", "/api/v1/keys"),
        ("GET", "/api/v1/agents"),
        ("GET", "/api/v1/consumers"),
        ("GET", "/api/v1/events"),
        ("GET", "/api/v1/search?q=one"),
        ("GET", "/api/v1/extensions"),
        ("POST", "/api/v1/projects"),
        ("PATCH", "/api/v1/projects/TRK"),
        ("GET", "/api/v1/projects/TRK/completion-policy"),
        ("GET", "/api/v1/runs/1/transcript"),
    ] {
        let body = (method != "GET").then(|| json!({}));
        let (status, reply) = call(&addr, &writer, method, path, body);
        assert_eq!(status, 403, "{method} {path}: {reply}");
    }
    // Its own feed needs events.read, which the writer lacks.
    let (status, body) = call(
        &addr,
        &writer,
        "GET",
        "/api/v1/extensions/self/events",
        None,
    );
    assert_eq!(status, 403);
    assert!(
        body["error"].as_str().unwrap_or("").contains("events.read"),
        "{body}"
    );
    // The owner's endpoints for self are not for people.
    let (status, _) = call(&addr, &owner, "GET", "/api/v1/extensions/self", None);
    assert_eq!(status, 403);

    // MCP: only the covered tools are listed, and others name the permission.
    let listed = rpc(&addr, &reader, "tools/list", json!({}));
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(
        names.contains(&"get_issue") && names.contains(&"list_issues"),
        "{names:?}"
    );
    assert!(
        !names.contains(&"create_issue") && !names.contains(&"add_comment"),
        "{names:?}"
    );
    assert!(
        !names.contains(&"search") && !names.contains(&"list_agents"),
        "{names:?}"
    );
    let denied = rpc(
        &addr,
        &reader,
        "tools/call",
        json!({"name": "add_comment", "arguments": {"issue": "TRK-1", "body": "no"}}),
    );
    assert_eq!(denied["result"]["isError"], true);
    assert!(
        denied["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .contains("comments.write")
    );
    let allowed = rpc(
        &addr,
        &writer,
        "tools/call",
        json!({"name": "add_comment", "arguments": {"issue": "TRK-1", "body": "via mcp"}}),
    );
    assert_ne!(allowed["result"]["isError"], true, "{allowed}");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM comment"), 2);
    let sneaky = rpc(
        &addr,
        &reader,
        "tools/call",
        json!({"name": "search", "arguments": {"query": "one"}}),
    );
    assert_eq!(sneaky["result"]["isError"], true);

    // Narrowing the manifest applies to the very next call.
    let id = ok(&addr, &owner, "GET", "/api/v1/extensions", None)
        .as_array()
        .and_then(|l| l.iter().find(|e| e["name"] == "writer"))
        .and_then(|e| e["id"].as_i64())
        .expect("writer id");
    let mut narrower = manifest("writer", &["issues.read"]);
    narrower["version"] = json!("1.1.0");
    ok(
        &addr,
        &owner,
        "PUT",
        &format!("/api/v1/extensions/{id}"),
        Some(narrower.clone()),
    );
    let (status, _) = call(
        &addr,
        &writer,
        "POST",
        "/api/v1/projects/TRK/issues",
        Some(json!({"title": "three"})),
    );
    assert_eq!(status, 403);
    // The same version again is a conflict.
    let (status, _) = call(
        &addr,
        &owner,
        "PUT",
        &format!("/api/v1/extensions/{id}"),
        Some(narrower),
    );
    assert_eq!(status, 409);
    assert_checks_green(&db, "after the gate tests");
}

#[test]
fn the_feed_delivers_acknowledges_and_resumes_after_a_restart() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = start(&db, None);
    let addr = server.addr.clone();
    let (_, key) = register(
        &addr,
        &owner,
        manifest("feed", &["events.read", "issues.read"]),
    );
    board(&addr, &owner);

    let page = ok(
        &addr,
        &key,
        "GET",
        "/api/v1/extensions/self/events?limit=2",
        None,
    );
    assert_eq!(page["api_version"], 1);
    let events = page["events"].as_array().expect("events");
    assert_eq!(events.len(), 2);
    assert_eq!(page["more"], true);
    for event in events {
        for field in [
            "id",
            "kind",
            "time",
            "actor",
            "subject",
            "payload",
            "api_version",
        ] {
            assert!(event.get(field).is_some(), "{field} in {event}");
        }
        assert!(
            !event["kind"].as_str().unwrap_or("").starts_with("key.")
                && !event["kind"]
                    .as_str()
                    .unwrap_or("")
                    .starts_with("extension."),
            "{event}"
        );
    }
    // Without an ack the same events come again.
    let same = ok(
        &addr,
        &key,
        "GET",
        "/api/v1/extensions/self/events?limit=2",
        None,
    );
    assert_eq!(same["events"], page["events"]);

    // Acknowledge, then kill the server and come back: the cursor is where it was left.
    let through = page["through"].as_i64().expect("through");
    let cursor = ok(
        &addr,
        &key,
        "POST",
        "/api/v1/extensions/self/ack",
        Some(json!({"up_to": through})),
    );
    assert_eq!(cursor["last_event_id"], through);
    let (status, _) = call(
        &addr,
        &key,
        "POST",
        "/api/v1/extensions/self/ack",
        Some(json!({"up_to": 1_000_000})),
    );
    assert_eq!(status, 422);
    server.kill();

    let mut again = start(&db, None);
    let addr = again.addr.clone();
    let after = ok(
        &addr,
        &key,
        "GET",
        "/api/v1/extensions/self/events?limit=500",
        None,
    );
    let first = after["events"][0]["id"].as_i64().expect("an event");
    assert!(
        first > through,
        "delivery resumes after the acknowledged event"
    );
    assert_eq!(after["cursor"]["last_event_id"], through);
    // `after` rereads without moving the cursor.
    let old = ok(
        &addr,
        &key,
        "GET",
        "/api/v1/extensions/self/events?after=0&limit=1",
        None,
    );
    assert!(old["events"][0]["id"].as_i64().expect("id") <= through);

    // Drain: ack `through` and nothing is left.
    let up_to = after["through"].as_i64().expect("through");
    ok(
        &addr,
        &key,
        "POST",
        "/api/v1/extensions/self/ack",
        Some(json!({"up_to": up_to})),
    );
    let empty = ok(&addr, &key, "GET", "/api/v1/extensions/self/events", None);
    assert_eq!(empty["events"], json!([]));
    assert_eq!(empty["more"], false);

    // The feed shows an extension's own consumer but it cannot be deleted as one.
    let (status, _) = call(
        &addr,
        &owner,
        "DELETE",
        "/api/v1/consumers/extension.feed",
        None,
    );
    assert_eq!(status, 409);
    again.kill();
    assert_checks_green(&db, "after the feed");
}

#[test]
fn disable_enable_rotate_and_delete_change_what_the_key_can_do() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let server = start(&db, None);
    let addr = server.addr.clone();
    board(&addr, &owner);
    let (id, key) = register(
        &addr,
        &owner,
        manifest("life", &["events.read", "issues.read"]),
    );
    let path = |tail: &str| format!("/api/v1/extensions/{id}{tail}");

    ok(&addr, &key, "GET", "/api/v1/projects", None);
    let off = ok(&addr, &owner, "POST", &path("/disable"), None);
    assert_eq!(off["enabled"], false);
    let (status, _) = call(&addr, &key, "GET", "/api/v1/projects", None);
    assert_eq!(status, 401, "a disabled extension's key finds nothing");
    let (status, _) = call(&addr, &key, "GET", "/api/v1/extensions/self/events", None);
    assert_eq!(status, 401);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM consumer_cursor WHERE name = 'extension.life'"
        ),
        1,
        "the cursor is kept"
    );
    ok(&addr, &owner, "POST", &path("/disable"), None);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'extension.disabled'"
        ),
        1,
        "repeating writes no second event"
    );
    ok(&addr, &owner, "POST", &path("/enable"), None);
    ok(&addr, &key, "GET", "/api/v1/projects", None);

    // A new key replaces the old one.
    let rotated = ok(&addr, &owner, "POST", &path("/rotate-key"), None);
    let fresh = rotated["key"].as_str().expect("a key").to_string();
    assert_ne!(fresh, key);
    let (status, _) = call(&addr, &key, "GET", "/api/v1/projects", None);
    assert_eq!(status, 401);
    ok(&addr, &fresh, "GET", "/api/v1/projects", None);

    // Deleting revokes the key, removes the cursor and frees the name.
    let (status, _) = call(&addr, &owner, "DELETE", &path(""), None);
    assert_eq!(status, 204);
    let (status, _) = call(&addr, &fresh, "GET", "/api/v1/projects", None);
    assert_eq!(status, 401);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM consumer_cursor WHERE name = 'extension.life'"
        ),
        0
    );
    let (status, _) = call(&addr, &owner, "GET", &path(""), None);
    assert_eq!(status, 404);
    register(&addr, &owner, manifest("life", &["events.read"]));

    let kinds: Vec<String> = ok(&addr, &owner, "GET", "/api/v1/events?limit=500", None)["events"]
        .as_array()
        .expect("events")
        .iter()
        .filter_map(|e| e["kind"].as_str().map(str::to_string))
        .filter(|k| k.starts_with("extension."))
        .collect();
    assert_eq!(
        kinds,
        [
            "extension.registered",
            "extension.disabled",
            "extension.enabled",
            "extension.deleted",
            "extension.registered"
        ]
    );
    assert_checks_green(&db, "after the lifecycle");
}

fn sample_binary() -> PathBuf {
    let name = format!("sample_extension{}", std::env::consts::EXE_SUFFIX);
    let path = PathBuf::from(common::harness::BIN)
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

fn run_sample(addr: &str, key: &str) -> String {
    let output = Command::new(sample_binary())
        .arg("--once")
        .env("AURORA_ADDR", addr)
        .env("AURORA_EXTENSION_KEY", key)
        .output()
        .expect("run the sample");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.status.success(), "the sample failed:\n{text}");
    text
}

#[test]
fn the_sample_extension_works_end_to_end_against_the_real_server() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let server = start(&db, None);
    let addr = server.addr.clone();
    let (_, done) = board(&addr, &owner);

    // A person registers it, exactly as `docs/extensions.md` shows.
    let made = ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/extensions",
        Some(json!({
            "name": "sample-thanks", "version": "1.0.0", "api_version": 1,
            "description": "Comments when an issue is completed.",
            "permissions": ["events.read", "issues.read", "comments.write"],
            "subscribes": ["issue.moved"],
        })),
    );
    let key = made["key"].as_str().expect("key").to_string();

    // Nothing has happened yet.
    let feed = ok(&addr, &key, "GET", "/api/v1/extensions/self/events", None);
    assert_eq!(feed["events"], json!([]), "{feed}");
    let text = run_sample(&addr, &key);
    assert!(text.contains("running as \"sample-thanks\""), "{text}");
    assert!(text.contains("handled 0 events"), "{text}");

    // An issue reaches a completed column; the sample reacts.
    ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/TRK/issues/1/move",
        Some(json!({"column_id": done})),
    );
    let text = run_sample(&addr, &key);
    assert!(text.contains("commented on TRK-1"), "{text}");
    let comments = ok(
        &addr,
        &owner,
        "GET",
        "/api/v1/projects/TRK/issues/1/comments",
        None,
    );
    let list = comments.as_array().expect("comments");
    assert_eq!(list.len(), 1, "{comments}");
    assert_eq!(list[0]["body"], "Completed. Thank you!");
    assert_eq!(list[0]["author"]["name"], "sample-thanks");

    // It acknowledged what it handled: running it again does nothing.
    let text = run_sample(&addr, &key);
    assert!(text.contains("handled 0 events"), "{text}");
    assert_eq!(count(&db, "SELECT COUNT(*) FROM comment"), 1);

    // Delivered again (the cursor goes back), it still comments once: the
    // request id is made from the event id.
    let log_key = &key[4..];
    ok(
        &addr,
        &key,
        "GET",
        "/api/v1/extensions/self/events?after=0",
        None,
    );
    {
        let conn = aurora_store::rusqlite::Connection::open(&db).expect("open");
        conn.execute(
            "UPDATE consumer_cursor SET last_event_id = 0 WHERE name = 'extension.sample-thanks'",
            [],
        )
        .expect("rewind the cursor, as a crash before the acknowledgement would");
    }
    let text = run_sample(&addr, &key);
    assert!(
        text.contains("commented on TRK-1"),
        "it handled the event again: {text}"
    );
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM comment"),
        1,
        "a repeated command is applied once"
    );
    assert!(
        !server.log_text().contains(log_key),
        "the key must not be logged"
    );
    assert_checks_green(&db, "after the sample");
}

#[test]
fn killing_the_server_during_a_registration_leaves_nothing_half_registered() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = start(&db, Some("extension_mid_register"));
    let addr = server.addr.clone();

    let lost = request(
        &addr,
        &owner,
        "POST",
        "/api/v1/extensions",
        Some(&manifest("doomed", &["events.read"])),
        Some("register-doomed"),
    );
    assert!(lost.is_err(), "the server dies before it can answer");
    assert!(
        server.wait_exit(Duration::from_secs(20)).is_some(),
        "it is gone"
    );

    for (what, sql) in [
        ("extensions", "SELECT COUNT(*) FROM extension"),
        ("users", "SELECT COUNT(*) FROM user WHERE name = 'doomed'"),
        (
            "keys",
            "SELECT COUNT(*) FROM api_key WHERE name LIKE 'extension %'",
        ),
        (
            "cursors",
            "SELECT COUNT(*) FROM consumer_cursor WHERE name LIKE 'extension.%'",
        ),
        (
            "events",
            "SELECT COUNT(*) FROM event WHERE kind LIKE 'extension.%' OR kind LIKE 'key.%'",
        ),
        (
            "request ids",
            "SELECT COUNT(*) FROM request_log WHERE request_id = 'register-doomed'",
        ),
    ] {
        assert_eq!(count(&db, sql), 0, "no half-registered {what}");
    }
    assert_checks_green(&db, "after the kill");

    // The restarted server takes the same request and registers it once.
    let mut again = start(&db, None);
    let addr = again.addr.clone();
    let reply = request(
        &addr,
        &owner,
        "POST",
        "/api/v1/extensions",
        Some(&manifest("doomed", &["events.read"])),
        Some("register-doomed"),
    )
    .expect("answered");
    assert_eq!(reply.status, 201, "{}", reply.body);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM extension"), 1);
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM user WHERE name = 'doomed'"),
        1
    );
    again.kill();
    assert_checks_green(&db, "after the retry");
}
