//! `aurora import-plan` as a person runs it, against a small server inside the
//! test that answers with invented data in the source's shapes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aurora_store::Store;
use axum::Router;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

const KEY: &str = "plan_test_key_0123456789abcdef";
const VARIABLE: &str = "PLAN_TEST_KEY";
/// More than one page of the issue list holds.
const ISSUES: i64 = 503;
const LONG: usize = 25_000;

#[derive(Default)]
struct Fake {
    /// Path without the query -> answer.
    answers: BTreeMap<String, Value>,
    /// Path -> status and `Retry-After`, used once each, first come first.
    failures: Mutex<Vec<(String, u16, Option<u64>)>>,
    seen: Mutex<Vec<String>>,
}

fn query(uri: &Uri, name: &str) -> Option<String> {
    uri.query()?.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then(|| decode(value))
    })
}

fn decode(value: &str) -> String {
    let mut parts = value.split('%');
    let mut out = parts.next().unwrap_or_default().to_string();
    for part in parts {
        out.push(char::from(u8::from_str_radix(&part[..2], 16).unwrap()));
        out.push_str(&part[2..]);
    }
    out
}

fn cursor() -> Value {
    json!({ "ts": "2030-01-01T00:00:12.000Z", "id": 71 })
}

async fn answer(
    State(fake): State<Arc<Fake>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
) -> Response {
    let path = uri.path().to_string();
    fake.seen.lock().unwrap().push(format!("{method} {uri}"));
    // An unfriendly server: its errors repeat the key it was sent.
    let sent = headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let echo = json!({ "error": format!("refused for {sent}") }).to_string();
    if method != Method::GET {
        return (StatusCode::METHOD_NOT_ALLOWED, echo).into_response();
    }
    if sent != KEY {
        return (StatusCode::UNAUTHORIZED, echo).into_response();
    }
    {
        let mut failures = fake.failures.lock().unwrap();
        if let Some(at) = failures.iter().position(|f| f.0 == path) {
            let (_, status, wait) = failures.remove(at);
            let status = StatusCode::from_u16(status).unwrap();
            return match wait {
                Some(wait) => (status, [("retry-after", wait.to_string())], echo).into_response(),
                None => (status, echo).into_response(),
            };
        }
    }
    let key = match path.as_str() {
        "/api/projects/DEMO/initiatives" => {
            format!("{path}#{}", query(&uri, "page").unwrap_or_default())
        }
        "/api/projects/DEMO/documents" if query(&uri, "archived").is_some() => {
            format!("{path}#archived")
        }
        _ if path.ends_with("/feed") => {
            // The cursor comes back as it was given.
            let page = query(&uri, "cursor").map_or("", |sent| {
                assert_eq!(serde_json::from_str::<Value>(&sent).unwrap(), cursor());
                "next"
            });
            format!("{path}#{page}")
        }
        _ => path.clone(),
    };
    let found = fake.answers.get(&key);
    // The issue list: newest first, filtered and cut like the real one.
    if path == "/api/projects/DEMO/issues" {
        assert_eq!(query(&uri, "includeArchived").as_deref(), Some("true"));
        let before = query(&uri, "updatedTo");
        let limit: usize = query(&uri, "limit").unwrap().parse().unwrap();
        let rows: Vec<Value> = found
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .filter(|row| {
                before
                    .as_deref()
                    .is_none_or(|b| row["updatedAt"].as_str().unwrap() < b)
            })
            .take(limit)
            .cloned()
            .collect();
        return axum::Json(rows).into_response();
    }
    match found {
        Some(value) => axum::Json(value.clone()).into_response(),
        // Issues beyond the first few have no comments or files.
        None if path.ends_with("/feed") => {
            axum::Json(json!({ "items": [], "nextCursor": null })).into_response()
        }
        None if path.ends_with("/attachments") => axum::Json(json!([])).into_response(),
        None => (StatusCode::NOT_FOUND, echo).into_response(),
    }
}

/// Serves `fake` on its own thread for the rest of the test; returns the base.
fn serve(fake: Arc<Fake>) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base = format!("http://{}/api/", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let app = Router::new().fallback(answer).with_state(fake);
            axum::serve(listener, app).await.unwrap();
        });
    });
    base
}

fn time(second: i64) -> String {
    format!("2030-01-01T{:02}:{:02}:00.000Z", second / 60, second % 60)
}

fn issue(n: i64) -> Value {
    json!({
        "id": 1000 + n, "projectId": 9, "sequenceNumber": n, "identifier": format!("DEMO-{n}"),
        "title": format!("Invented task {n}"), "description": null, "typeId": 21,
        "columnId": 11, "initiative": null, "cycle": null, "parentId": null,
        "assigneeUserId": null, "delegateUserId": null, "priority": null, "startDate": null,
        "dueDate": null, "estimatePoints": null, "estimateMinutes": null, "loggedMinutes": 0,
        "labelIds": [], "createdAt": time(0),
        // Newest first by number; the pairs around the page boundary share a time.
        "updatedAt": time(if (499..=502).contains(&n) { 100 } else { 600 - n }),
        "archivedAt": null, "links": [], "checklists": [], "fieldValues": [], "watchers": [],
        "parent": null
    })
}

fn comment(id: i64, reply_to: Option<i64>, author: &str, body: &str) -> Value {
    json!({
        "id": id, "issueId": 1001, "kind": "comment", "replyToId": reply_to,
        "actorUserId": "u-ada", "actorName": author, "body": body, "action": null,
        "payload": {}, "createdAt": time(id % 60), "editedAt": null, "reactions": []
    })
}

fn document(id: i64, parent: Option<i64>) -> Value {
    json!({
        "id": id, "projectId": 9, "parentId": parent, "title": format!("Page {id}"),
        "isPrivate": false, "archivedAt": null, "createdAt": time(1), "updatedAt": time(2),
        "content": format!("Text of page {id}.")
    })
}

fn fixtures() -> Fake {
    let mut answers = BTreeMap::new();
    let mut put = |path: &str, value: Value| {
        answers.insert(format!("/api{path}"), value);
    };
    put(
        "/projects/DEMO",
        json!({
            "project": { "id": 9, "key": "DEMO", "name": "Demo garden", "description": "Invented" },
            "columns": [
                { "id": 12, "name": "Growing", "stateType": "started", "position": 1, "wipLimit": 4 },
                { "id": 11, "name": "Seeds", "stateType": "backlog", "position": 0, "wipLimit": null }
            ],
            "issueTypes": [{ "id": 21, "name": "Chore", "position": 0 }],
            "labels": [
                { "id": 31, "groupId": 41, "name": "shade", "color": "#112233" },
                { "id": 32, "groupId": null, "name": "Shade", "color": "green" }
            ],
            "labelGroups": [{ "id": 41, "name": "light" }],
            "assignees": [{ "userId": "u-ada", "name": "Ada Gardener", "kind": "member" }],
            "customFields": []
        }),
    );
    for (page, id, title) in [(1, 51, "Spring"), (2, 52, "Autumn")] {
        put(
            &format!("/projects/DEMO/initiatives#{page}"),
            json!({ "total": 2, "page": page, "pageSize": 1, "items": [{
                "id": id, "title": title, "description": "Plant things", "status": "proposed",
                "targetDate": "2030-05-01", "startDate": null, "priority": null,
                "ownerUserId": null, "createdAt": time(1), "updatedAt": time(2)
            }] }),
        );
    }
    let mut issues: Vec<Value> = (1..=ISSUES).map(issue).collect();
    let link = |id: i64, kind: &str, direction: &str, other: i64| json!({ "id": id, "kind": kind, "direction": direction, "issue": { "id": other } });
    issues[0]["description"] = json!("See ![a](/api/attachments/abc/raw).");
    issues[0]["assigneeUserId"] = json!("u-ada");
    issues[0]["labelIds"] = json!([31, 32]);
    issues[0]["initiative"] = json!({ "id": 51, "title": "Spring", "status": "planned" });
    issues[4]["links"] = json!([link(63, "duplicates", "outward", 1006)]);
    issues[0]["priority"] = json!("high");
    issues[0]["dueDate"] = json!("2030-02-02");
    issues[0]["links"] = json!([
        link(61, "blocks", "outward", 1002),
        link(62, "relates", "outward", 7777)
    ]);
    issues[1]["links"] = json!([link(61, "blocks", "inward", 1001)]);
    // An archived parent with a live child.
    issues[2]["archivedAt"] = json!(time(3));
    issues[3]["parentId"] = json!(1003);
    // Ten levels, two more than Aurora nests.
    for (index, row) in issues.iter_mut().enumerate().take(20).skip(11) {
        row["parentId"] = json!(1000 + index);
    }
    for row in &issues {
        let id = row["id"].as_i64().unwrap();
        put(&format!("/issues/{id}"), row.clone());
    }
    issues.sort_by(|a, b| b["updatedAt"].as_str().cmp(&a["updatedAt"].as_str()));
    put("/projects/DEMO/issues", Value::Array(issues));

    // The replies of a page's comments follow at the end of its list.
    put(
        "/issues/1001/feed#",
        json!({ "items": [
            comment(71, None, "Ada Gardener", "Water it."),
            comment(72, Some(71), "Bo Visitor", "Done."),
        ], "nextCursor": cursor() }),
    );
    let long = format!("{}{}", "x".repeat(LONG), "THE END");
    put(
        "/issues/1001/feed#next",
        json!({ "items": [
            comment(73, None, "Bo Visitor", &long),
            comment(74, None, "Bo Visitor", &format!("My key is {KEY}, oops.")),
        ], "nextCursor": null }),
    );
    put(
        "/issues/1001/attachments",
        json!([{ "id": "abc", "filename": "bed.png", "contentType": "image/png",
                 "sizeBytes": 10, "createdAt": time(1), "url": "/attachments/abc/raw" }]),
    );

    let mut rows: Vec<Value> = (81..=90)
        .map(|id| document(id, (id > 81).then(|| id - 1)))
        .collect();
    for row in &rows {
        let id = row["id"].as_i64().unwrap();
        put(&format!("/projects/DEMO/documents/{id}"), row.clone());
        put(&format!("/projects/DEMO/documents/{id}/issues"), json!([]));
        put(
            &format!("/projects/DEMO/documents/{id}/initiatives"),
            json!([]),
        );
    }
    put(
        "/projects/DEMO/documents/81/issues",
        json!([{ "issueId": 1001, "sequenceNumber": 1, "identifier": "DEMO-1" }]),
    );
    put(
        "/projects/DEMO/documents/81/initiatives",
        json!([{ "initiativeId": 52, "title": "Autumn" }]),
    );
    let mut private = document(91, None);
    private["isPrivate"] = json!(true);
    private["title"] = json!("Secret diary");
    rows.push(private);
    put("/projects/DEMO/documents", Value::Array(rows));
    let mut old = document(92, None);
    old["archivedAt"] = json!(time(5));
    put("/projects/DEMO/documents#archived", json!([old]));
    Fake {
        answers,
        ..Fake::default()
    }
}

struct World {
    dir: tempfile::TempDir,
    db: PathBuf,
    bundle: PathBuf,
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("aurora.db");
    Store::open(&db).unwrap().close().await;
    let bundle = dir.path().join("bundle.json");
    World { dir, db, bundle }
}

fn aurora(key: Option<&str>, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_aurora"));
    for (name, _) in std::env::vars() {
        if name.starts_with("AURORA_") {
            command.env_remove(name);
        }
    }
    command.env_remove(VARIABLE).env("RUST_LOG", "trace");
    if let Some(key) = key {
        command.env(VARIABLE, key);
    }
    command.args(args).output().unwrap()
}

fn export(key: Option<&str>, base: &str, out: &Path, more: &[&str]) -> Output {
    let out = out.to_str().unwrap();
    let mut args = vec![
        "import-plan",
        "--url",
        base,
        "--token-env",
        VARIABLE,
        "--project",
        "DEMO",
        "--out",
        out,
    ];
    args.extend(more);
    aurora(key, &args)
}

/// Both streams, after checking that the key is in neither.
fn text(output: &Output) -> String {
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!text.contains(KEY), "the key was printed:\n{text}");
    text
}

fn line(kind: &str, first: i64, second: i64) -> String {
    format!("{kind:14} {first:>8} {second:>8}")
}

#[tokio::test]
async fn export_import_verify_and_import_again() {
    let w = world().await;
    let fake = Arc::new(fixtures());
    fake.failures
        .lock()
        .unwrap()
        .push(("/api/projects/DEMO".into(), 429, Some(1)));
    let base = serve(Arc::clone(&fake));

    let started = Instant::now();
    let exported = export(Some(KEY), &base, &w.bundle, &[]);
    let report = text(&exported);
    assert!(exported.status.success(), "{report}");
    assert!(started.elapsed() >= Duration::from_secs(1));
    for expected in [
        "Waited for the rate limit 1 times.".to_string(),
        line("issue", ISSUES, ISSUES),
        line("comment", 4, 4),
        line("link", 3, 2),
        "link kinds Aurora lacks (made relates): 1".into(),
        line("document", 11, 10),
        line("document link", 2, 2),
        line("initiative", 2, 2),
        "archived documents: 1".into(),
        "private documents: 1".into(),
        "links to issues outside the project: 1".into(),
        "texts cut to Aurora's length limits: 1".into(),
        "comment 73 on issue 1: cut to".into(),
        "issues moved up to fit the nesting limit: 2".into(),
        "documents moved up to fit the nesting limit: 2".into(),
        "attachment files (only name, size and address): 1".into(),
        "column WIP limits: 1".into(),
        "label colours not written #rrggbb: 1".into(),
        "issue due dates: 1".into(),
        "texts that show files kept on the old server: 1".into(),
        "never read: document history".into(),
        "The key itself appeared".into(),
    ] {
        assert!(report.contains(&expected), "no {expected:?} in:\n{report}");
    }

    let written = std::fs::read_to_string(&w.bundle).unwrap();
    assert!(!written.contains(KEY));
    assert!(!written.contains("Secret diary"));
    assert!(written.contains("[cut by the importer]"));
    assert!(!written.contains("THE END"));
    assert!(written.contains("My key is [removed key], oops."));
    assert!(written.contains("Shade (2)"));
    let bundle = aurora_store::import::parse(&written).unwrap();
    assert_eq!(bundle.issues.len(), usize::try_from(ISSUES).unwrap());
    assert_eq!(bundle.issues[0].assignee.as_deref(), Some("Ada Gardener"));
    assert_eq!(bundle.issues[3].parent, Some(3));
    let seen = fake.seen.lock().unwrap().clone();
    assert!(seen.iter().all(|call| call.starts_with("GET ")));
    assert!(seen.iter().any(|call| call.contains("updatedTo=")));

    let path = w.bundle.to_str().unwrap();
    let db = w.db.to_str().unwrap();
    let imported = aurora(None, &["import", path, "--db", db]);
    let report = text(&imported);
    assert!(imported.status.success(), "{report}");
    assert!(!report.contains("comment:73: cut"), "{report}");
    let verified = aurora(None, &["import", "--verify", path, "--db", db]);
    let report = text(&verified);
    assert_eq!(verified.status.code(), Some(0), "{report}");
    assert!(report.contains("The counts match."), "{report}");

    // Read and import again in one step: nothing new.
    let again = export(
        Some(KEY),
        &base,
        &w.bundle,
        &["--import-now", "--db", db, "--no-backup"],
    );
    let report = text(&again);
    assert!(again.status.success(), "{report}");
    for kind in ["issue", "comment", "link", "document", "initiative"] {
        let none_new = format!("{kind:14} {:>8} {:>8}", 0, 0);
        assert!(report.contains(&none_new), "{kind}:\n{report}");
    }
    let (check, code) = aurora::check::execute(&w.db, false);
    assert_eq!(code, 0, "{check}");
}

#[tokio::test]
async fn refusals_name_the_call_and_write_nothing() {
    let w = world().await;
    std::fs::write(&w.bundle, "earlier").unwrap();
    let fake = Arc::new(fixtures());
    let base = serve(Arc::clone(&fake));
    let refused = |output: &Output, expected: &str| {
        let report = text(output);
        assert_eq!(output.status.code(), Some(1), "{report}");
        assert!(report.contains(expected), "no {expected:?} in:\n{report}");
        assert_eq!(std::fs::read_to_string(&w.bundle).unwrap(), "earlier");
    };

    let wrong = export(Some("some-other-key"), &base, &w.bundle, &[]);
    refused(
        &wrong,
        "GET /projects/DEMO answered HTTP 401 (unauthorized)",
    );

    for (path, status, wait, expected) in [
        (
            "/api/projects/DEMO/documents",
            403,
            None,
            "GET /projects/DEMO/documents answered HTTP 403 (forbidden)",
        ),
        (
            "/api/issues/1002/feed",
            500,
            None,
            "GET /issues/1002/feed?filter=comments&order=asc&limit=100 answered HTTP 500",
        ),
        (
            "/api/projects/DEMO",
            429,
            Some(3600),
            "asked to wait 3600 seconds",
        ),
    ] {
        fake.failures
            .lock()
            .unwrap()
            .push((path.into(), status, wait));
        refused(&export(Some(KEY), &base, &w.bundle, &[]), expected);
    }

    refused(
        &export(None, &base, &w.bundle, &[]),
        "PLAN_TEST_KEY is not set",
    );
    refused(
        &export(Some(KEY), "http://tracker.example.com", &w.bundle, &[]),
        "--allow-http",
    );
    refused(
        &export(Some(KEY), &base, &w.bundle, &["--dry-run"]),
        "only works with --import-now",
    );
    // The key typed where the variable's name belongs is not repeated.
    let path = w.dir.path().join("x.json");
    let mistyped = aurora(
        None,
        &[
            "import-plan",
            "--url",
            &base,
            "--token-env",
            "bad-key-value",
            "--project",
            "DEMO",
            "--out",
            path.to_str().unwrap(),
        ],
    );
    let report = text(&mistyped);
    assert!(report.contains("takes the name"), "{report}");
    assert!(!report.contains("bad-key-value"), "{report}");
    assert!(!path.exists());
}
