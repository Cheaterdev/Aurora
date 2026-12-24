//! The extension as a real process against a real Aurora server: signatures,
//! comments, moves, refusals, duplicates across restarts, an absent Aurora and
//! a kill in the middle of a delivery. Only processes these tests started are
//! ever killed.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use aurora_git::signature::sign;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const SECRET: &str = "github-hook-secret-for-tests";
const READY: Duration = Duration::from_secs(60);

// ---- talking HTTP ----

struct Answer {
    status: u16,
    body: String,
}

impl Answer {
    fn json(&self) -> Value {
        serde_json::from_str(self.body.trim()).unwrap_or(Value::Null)
    }
}

fn exchange(addr: &str, request: &[u8]) -> std::io::Result<Answer> {
    let mut stream = TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    // A server may answer and hang up before a huge body is written.
    let _ = stream.write_all(request);
    let mut raw = Vec::new();
    let _ = stream.read_to_end(&mut raw);
    let raw = String::from_utf8_lossy(&raw).into_owned();
    let Some((head, text)) = raw.split_once("\r\n\r\n") else {
        return Err(std::io::Error::other("no response"));
    };
    let status = head
        .split(' ')
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| std::io::Error::other("bad status line"))?;
    let text = if head
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(text)
    } else {
        text.to_string()
    };
    Ok(Answer { status, body: text })
}

fn dechunk(mut text: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = text.split_once("\r\n") {
        let Ok(size) = usize::from_str_radix(size.trim(), 16) else {
            break;
        };
        if size == 0 || rest.len() < size {
            break;
        }
        out.push_str(&rest[..size]);
        text = rest[size..].strip_prefix("\r\n").unwrap_or(&rest[size..]);
    }
    out
}

fn aurora_call(
    addr: &str,
    key: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (u16, Value) {
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Authorization: Bearer {key}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let answer = exchange(addr, request.as_bytes()).expect("Aurora answered");
    (answer.status, answer.json())
}

fn deliver(
    addr: &str,
    event: &str,
    delivery: &str,
    body: &[u8],
    signature: Option<&str>,
) -> std::io::Result<Answer> {
    let signature = signature
        .map(|s| format!("X-Hub-Signature-256: {s}\r\n"))
        .unwrap_or_default();
    let mut request = format!(
        "POST / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         X-GitHub-Event: {event}\r\nX-GitHub-Delivery: {delivery}\r\n{signature}\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
        body.len()
    )
    .into_bytes();
    request.extend_from_slice(body);
    exchange(addr, &request)
}

/// A correctly signed delivery.
fn send(addr: &str, event: &str, delivery: &str, payload: &Value) -> Answer {
    let body = payload.to_string();
    deliver(
        addr,
        event,
        delivery,
        body.as_bytes(),
        Some(&sign(SECRET, body.as_bytes())),
    )
    .expect("the extension answered")
}

// ---- processes ----

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port()
}

/// The server binary sits next to this test's own folder; build it if the
/// test run did not.
fn server_binary() -> PathBuf {
    let dir = Path::new(env!("CARGO_BIN_EXE_aurora-git"))
        .parent()
        .expect("target folder");
    let path = dir.join(format!("aurora{}", std::env::consts::EXE_SUFFIX));
    if !path.exists() {
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
        let status = Command::new(cargo)
            .args(["build", "-p", "aurora"])
            .status()
            .expect("run cargo build -p aurora");
        assert!(status.success(), "cargo build -p aurora failed");
    }
    assert!(path.exists(), "no server binary at {}", path.display());
    path
}

struct Proc {
    child: Child,
    log: PathBuf,
}

impl Proc {
    fn log_text(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn wait_for_addr(&self) -> String {
        let started = Instant::now();
        loop {
            if let Some(rest) = self.log_text().split("addr=").nth(1)
                && let Some(addr) = rest.split_whitespace().next()
                && TcpStream::connect(addr).is_ok()
            {
                return addr.to_string();
            }
            assert!(
                started.elapsed() < READY,
                "not listening in time:\n{}",
                self.log_text()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    fn wait_exit(&mut self, within: Duration) -> Option<std::process::ExitStatus> {
        let started = Instant::now();
        loop {
            if let Ok(Some(status)) = self.child.try_wait() {
                return Some(status);
            }
            if started.elapsed() > within {
                return None;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.kill();
    }
}

fn log_file(dir: &Path, stem: &str) -> (PathBuf, std::fs::File) {
    let mut n = 0;
    loop {
        let path = dir.join(format!("{stem}-{n}.log"));
        if !path.exists() {
            let file = std::fs::File::create(&path).expect("log file");
            return (path, file);
        }
        n += 1;
    }
}

struct World {
    db: PathBuf,
    port: u16,
    owner: String,
    server: Option<Proc>,
    ext_key: String,
    config: PathBuf,
    state: PathBuf,
    // Last, so the server is dead before its folder is removed.
    dir: tempfile::TempDir,
}

impl World {
    fn aurora_addr(&self) -> String {
        format!("127.0.0.1:{}", self.port)
    }

    fn start_server(&mut self) {
        let (log, file) = log_file(self.dir.path(), "server");
        let child = Command::new(server_binary())
            .arg("--db")
            .arg(&self.db)
            .args(["--port", &self.port.to_string()])
            .env("RUST_LOG", "info")
            .env("NO_COLOR", "1")
            .env_remove("AURORA_TEST_FAILPOINT")
            .stdin(Stdio::null())
            .stdout(file.try_clone().expect("clone"))
            .stderr(file)
            .spawn()
            .expect("spawn aurora");
        let server = Proc { child, log };
        server.wait_for_addr();
        self.server = Some(server);
    }

    fn stop_server(&mut self) {
        if let Some(mut server) = self.server.take() {
            server.kill();
        }
    }

    fn call(&self, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        aurora_call(&self.aurora_addr(), &self.owner, method, path, body)
    }

    fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, json) = self.call(method, path, body);
        assert!(
            (200..300).contains(&status),
            "{method} {path}: {status} {json}"
        );
        json
    }

    /// Starts the extension; returns it with the address it listens on.
    fn start_ext(&self, failpoint: Option<&str>, key: &str) -> (Proc, String) {
        let (log, file) = log_file(self.dir.path(), "ext");
        let mut command = Command::new(env!("CARGO_BIN_EXE_aurora-git"));
        command
            .arg("--config")
            .arg(&self.config)
            .env("AURORA_URL", format!("http://{}", self.aurora_addr()))
            .env("AURORA_EXTENSION_KEY", key)
            .env("AURORA_GIT_WEBHOOK_SECRET", SECRET)
            .env("AURORA_GIT_LISTEN", "127.0.0.1:0")
            .env("AURORA_GIT_STATE", &self.state)
            .env("RUST_LOG", "info")
            .env_remove("AURORA_GIT_FAILPOINT")
            .stdin(Stdio::null())
            .stdout(file.try_clone().expect("clone"))
            .stderr(file);
        if let Some(spec) = failpoint {
            command.env("AURORA_GIT_FAILPOINT", spec);
        }
        let proc = Proc {
            child: command.spawn().expect("spawn aurora-git"),
            log,
        };
        let addr = proc.wait_for_addr();
        (proc, addr)
    }

    fn comments(&self, number: i64) -> Vec<Value> {
        let all = self.ok(
            "GET",
            &format!("/api/v1/projects/TRK/issues/{number}/comments"),
            None,
        );
        all.as_array().cloned().unwrap_or_default()
    }

    /// Bodies of the comments written by the extension.
    fn git_comments(&self, number: i64) -> Vec<String> {
        self.comments(number)
            .iter()
            .filter(|c| {
                c["body"]
                    .as_str()
                    .is_some_and(|b| b.contains("aurora-git:"))
            })
            .filter_map(|c| c["body"].as_str().map(str::to_string))
            .collect()
    }

    fn column_of(&self, number: i64) -> String {
        let issue = self.ok(
            "GET",
            &format!("/api/v1/projects/TRK/issues/{number}"),
            None,
        );
        let id = issue["column_id"].clone();
        let columns = self.ok("GET", "/api/v1/projects/TRK/columns", None);
        columns
            .as_array()
            .expect("columns")
            .iter()
            .find(|c| c["id"] == id)
            .and_then(|c| c["state_type"].as_str())
            .expect("a column")
            .to_string()
    }
}

fn world(moves: Value, permissions: &[&str]) -> World {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    // The owner and the test key are inserted straight into the data file,
    // as the server's own tests do.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a runtime");
    let owner = runtime.block_on(async {
        let store = aurora_store::Store::open(&db).expect("open");
        let key = "aur_integration_tests_only_not_a_secret".to_string();
        let hash = format!("{:x}", Sha256::digest(key.as_bytes()));
        store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner')",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO api_key (user_id, name, prefix, key_hash, scope, created)
                     VALUES (1, 'tests', 'aur_inte', ?1, 'write', 1)",
                    [hash],
                )?;
                Ok(())
            })
            .await
            .expect("owner");
        store.close().await;
        key
    });
    let port = free_port();
    let config = dir.path().join("git.json");
    std::fs::write(
        &config,
        json!({"projects": ["TRK"], "moves": moves}).to_string(),
    )
    .expect("config");
    let state = dir.path().join("state.json");
    let mut w = World {
        dir,
        db,
        port,
        owner,
        server: None,
        ext_key: String::new(),
        config,
        state,
    };
    w.start_server();
    w.ok(
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "TRK", "name": "Tracker"})),
    );
    w.ok(
        "POST",
        "/api/v1/projects/TRK/issue-types",
        Some(json!({"name": "Task"})),
    );
    for n in 1..=4 {
        w.ok(
            "POST",
            "/api/v1/projects/TRK/issues",
            Some(json!({"title": format!("card {n}")})),
        );
    }
    let made = w.ok(
        "POST",
        "/api/v1/extensions",
        Some(json!({
            "name": "git", "version": "1.0.0", "api_version": 1,
            "description": "GitHub links", "permissions": permissions,
        })),
    );
    w.ext_key = made["key"].as_str().expect("key").to_string();
    w
}

const FULL: &[&str] = &[
    "issues.read",
    "issues.write",
    "comments.read",
    "comments.write",
];

fn moves() -> Value {
    json!({"TRK": {"pr_opened": "started", "pr_merged": "completed"}})
}

fn fixture(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).expect("fixture")).expect("fixture JSON")
}

fn merged(mut payload: Value) -> Value {
    payload["action"] = json!("closed");
    payload["pull_request"]["state"] = json!("closed");
    payload["pull_request"]["merged"] = json!(true);
    payload
}

// ---- the tests ----

#[test]
fn deliveries_need_the_right_signature_and_a_sane_body() {
    let w = world(json!({}), FULL);
    let (_ext, addr) = w.start_ext(None, &w.ext_key);
    let body = fixture("push.json").to_string();

    let wrong = sign("another-secret", body.as_bytes());
    for (label, signature) in [
        ("none", None),
        ("wrong", Some(wrong.as_str())),
        ("junk", Some("sha256=zz")),
    ] {
        let answer = deliver(&addr, "push", "d-1", body.as_bytes(), signature).expect("answered");
        assert_eq!(answer.status, 401, "{label}");
    }
    assert!(w.git_comments(1).is_empty(), "nothing was attached");

    // A signed body that is not JSON.
    let junk = b"{not json";
    let answer = deliver(&addr, "push", "d-2", junk, Some(&sign(SECRET, junk))).expect("answered");
    assert_eq!(answer.status, 400);

    // Over the cap.
    let big = vec![b' '; 5 * 1024 * 1024 + 1];
    let answer = deliver(&addr, "push", "d-3", &big, Some(&sign(SECRET, &big))).expect("answered");
    assert_eq!(answer.status, 413);

    // A ping, and an event it does not use.
    assert_eq!(send(&addr, "ping", "d-4", &json!({"zen": "x"})).status, 200);
    assert_eq!(
        send(&addr, "issues", "d-5", &json!({"action": "opened"})).status,
        200
    );
    // A payload of the right kind but the wrong shape is ignored, not a crash.
    assert_eq!(
        send(&addr, "push", "d-6", &json!({"commits": 5})).status,
        200
    );
    assert_eq!(
        send(&addr, "pull_request", "d-7", &json!([1, 2])).status,
        200
    );
    assert!(w.git_comments(1).is_empty());
}

#[test]
fn a_push_attaches_each_commit_once_to_the_cards_it_names() {
    let w = world(json!({}), FULL);
    let (_ext, addr) = w.start_ext(None, &w.ext_key);
    let mut push = fixture("push.json");

    let first = send(&addr, "push", "d-1", &push);
    assert_eq!(first.status, 200, "{}", first.body);
    let comments = w.git_comments(1);
    assert_eq!(comments.len(), 1, "{comments:?}");
    let text = &comments[0];
    assert!(text.contains("aurora-git:acme/widgets@abc1234000000000000000000000000000000001"));
    assert!(text.contains("Commit abc1234 in acme/widgets: Add parser (TRK-1)"));
    assert!(text.contains("Author: octocat"));
    assert!(text.contains("https://github.com/acme/widgets/commit/abc1234"));
    // XTRK-2 is inside a longer word, OPS is not a configured project, and the
    // branch `main` names no card.
    assert!(w.git_comments(2).is_empty());

    // The same delivery again, and the same commit in a new delivery.
    assert!(send(&addr, "push", "d-1", &push).body.contains("duplicate"));
    assert_eq!(send(&addr, "push", "d-2", &push).status, 200);
    assert_eq!(
        w.git_comments(1).len(),
        1,
        "never posted twice for one commit"
    );

    // The branch name speaks for the newest commit only.
    push["ref"] = json!("refs/heads/trk-2-feature");
    assert_eq!(send(&addr, "push", "d-3", &push).status, 200);
    let two = w.git_comments(2);
    assert_eq!(two.len(), 1, "{two:?}");
    assert!(two[0].contains("c0ffee0000000000000000000000000000000002"));

    // A deleted branch and a tag are ignored.
    push["deleted"] = json!(true);
    assert_eq!(send(&addr, "push", "d-4", &push).status, 200);
    push["deleted"] = json!(false);
    push["ref"] = json!("refs/tags/TRK-3");
    assert_eq!(send(&addr, "push", "d-5", &push).status, 200);
    assert!(w.git_comments(3).is_empty());

    // Text from GitHub cannot mention anyone.
    assert!(!text.contains("@someone"));
    assert_eq!(w.column_of(1), "backlog", "no moves are configured");
}

#[test]
fn a_pull_request_keeps_one_comment_and_a_merge_moves_the_card() {
    let w = world(moves(), FULL);
    let (_ext, addr) = w.start_ext(None, &w.ext_key);
    let opened = fixture("pull_request_opened.json");

    assert_eq!(send(&addr, "pull_request", "d-1", &opened).status, 200);
    for number in [1, 3] {
        let comments = w.git_comments(number);
        assert_eq!(comments.len(), 1, "card {number}: {comments:?}");
        assert!(comments[0].contains("Pull request acme/widgets#7 (open): Parser for TRK-1"));
        assert_eq!(w.column_of(number), "started", "opening moves the card");
    }
    assert!(w.git_comments(2).is_empty());

    // The same pull request edited: still one comment, with the new title.
    let mut edited = opened.clone();
    edited["action"] = json!("edited");
    edited["pull_request"]["title"] = json!("Parser for TRK-1, renamed");
    assert_eq!(send(&addr, "pull_request", "d-2", &edited).status, 200);
    let comments = w.git_comments(1);
    assert_eq!(comments.len(), 1);
    assert!(comments[0].contains("renamed"));

    // Merged into the default branch: the comment changes state, the card moves.
    assert_eq!(
        send(&addr, "pull_request", "d-3", &merged(opened.clone())).status,
        200
    );
    let comments = w.git_comments(1);
    assert_eq!(comments.len(), 1, "edited, not added: {comments:?}");
    assert!(comments[0].contains("(merged)"));
    assert_eq!(w.column_of(1), "completed");
    assert_eq!(w.column_of(3), "completed");

    // Reopening does not pull finished work back.
    assert_eq!(send(&addr, "pull_request", "d-4", &opened).status, 200);
    assert_eq!(w.column_of(1), "completed");
    assert_eq!(w.git_comments(1).len(), 1);
}

#[test]
fn closing_without_merging_or_merging_elsewhere_moves_nothing() {
    let w = world(moves(), FULL);
    let (_ext, addr) = w.start_ext(None, &w.ext_key);
    let mut opened = fixture("pull_request_opened.json");
    opened["pull_request"]["title"] = json!("Work on TRK-2");
    opened["pull_request"]["body"] = json!("");

    let mut closed = opened.clone();
    closed["action"] = json!("closed");
    closed["pull_request"]["state"] = json!("closed");
    assert_eq!(send(&addr, "pull_request", "d-1", &closed).status, 200);
    assert_eq!(w.column_of(2), "backlog");
    let comments = w.git_comments(2);
    assert_eq!(comments.len(), 1);
    assert!(comments[0].contains("(closed)"));

    let mut elsewhere = merged(opened.clone());
    elsewhere["pull_request"]["base"]["ref"] = json!("release");
    assert_eq!(send(&addr, "pull_request", "d-2", &elsewhere).status, 200);
    assert_eq!(
        w.column_of(2),
        "backlog",
        "only the default branch moves cards"
    );
    assert!(w.git_comments(2)[0].contains("(merged)"));
}

#[test]
fn a_refused_move_is_explained_once_and_not_retried() {
    let w = world(moves(), FULL);
    let (_ext, addr) = w.start_ext(None, &w.ext_key);
    // Card 2 is blocked by card 4, which is not done, and the project asks for
    // blockers done before an agent may complete a card.
    w.ok(
        "POST",
        "/api/v1/projects/TRK/issues/2/links",
        Some(json!({"kind": "blocks", "to": 4, "direction": "blocked_by"})),
    );
    w.ok(
        "PATCH",
        "/api/v1/projects/TRK/completion-policy",
        Some(json!({"require_blockers_done": true})),
    );
    let mut opened = fixture("pull_request_opened.json");
    opened["pull_request"]["title"] = json!("Finish TRK-2");
    opened["pull_request"]["body"] = json!("");

    assert_eq!(send(&addr, "pull_request", "d-1", &opened).status, 200);
    let answer = send(&addr, "pull_request", "d-2", &merged(opened.clone()));
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_ne!(w.column_of(2), "completed", "the policy held");

    let ours = w.git_comments(2);
    assert_eq!(ours.len(), 1, "{ours:?}");
    assert!(
        ours[0].contains("Aurora did not move this card"),
        "{}",
        ours[0]
    );
    let refusals = w
        .comments(2)
        .iter()
        .filter(|c| {
            c["body"]
                .as_str()
                .is_some_and(|b| b.starts_with("[Aurora]"))
        })
        .count();
    assert!(refusals <= 1, "Aurora's own refusal is written once");

    // The same delivery again changes nothing.
    assert!(
        send(&addr, "pull_request", "d-2", &merged(opened))
            .body
            .contains("duplicate")
    );
    assert_eq!(w.git_comments(2).len(), 1);
}

#[test]
fn a_handled_delivery_stays_handled_across_a_restart_of_the_extension() {
    let w = world(json!({}), FULL);
    let (mut ext, addr) = w.start_ext(None, &w.ext_key);
    let opened = fixture("pull_request_opened.json");
    assert_eq!(send(&addr, "pull_request", "d-1", &opened).status, 200);
    ext.kill();

    let (_ext, addr) = w.start_ext(None, &w.ext_key);
    let mut changed = opened.clone();
    changed["pull_request"]["title"] = json!("Parser for TRK-1, changed");
    let answer = send(&addr, "pull_request", "d-1", &changed);
    assert!(answer.body.contains("duplicate"), "{}", answer.body);
    assert!(
        !w.git_comments(1)[0].contains("changed"),
        "the repeat did nothing"
    );
}

#[test]
fn an_unavailable_aurora_answers_503_and_a_redelivery_applies_once_it_is_back() {
    let mut w = world(json!({}), FULL);
    let (ext, addr) = w.start_ext(None, &w.ext_key);
    let push = fixture("push.json");
    w.stop_server();

    let answer = send(&addr, "push", "d-1", &push);
    assert_eq!(answer.status, 503, "{}", answer.body);

    w.start_server();
    assert_eq!(
        send(&addr, "push", "d-1", &push).status,
        200,
        "not marked as handled"
    );
    assert_eq!(w.git_comments(1).len(), 1);
    assert!(ext.log_text().contains("redelivery"));
}

#[test]
fn killing_the_extension_mid_delivery_applies_the_redelivery_once() {
    let w = world(moves(), FULL);
    let (mut ext, addr) = w.start_ext(Some("before_mark"), &w.ext_key);
    let opened = fixture("pull_request_opened.json");

    // The process ends after Aurora was changed and before the delivery was
    // recorded, so the sender sees the connection die.
    let body = opened.to_string();
    let result = deliver(
        &addr,
        "pull_request",
        "d-1",
        body.as_bytes(),
        Some(&sign(SECRET, body.as_bytes())),
    );
    assert!(result.is_err() || result.is_ok_and(|a| a.status != 200));
    assert!(
        ext.wait_exit(Duration::from_secs(10)).is_some(),
        "the process ended"
    );
    assert_eq!(w.git_comments(1).len(), 1, "the work was already applied");

    let (_ext, addr) = w.start_ext(None, &w.ext_key);
    assert_eq!(send(&addr, "pull_request", "d-1", &opened).status, 200);
    assert_eq!(w.git_comments(1).len(), 1, "applied once");
    assert_eq!(w.column_of(1), "started");
    assert!(
        send(&addr, "pull_request", "d-1", &opened)
            .body
            .contains("duplicate")
    );
}

#[test]
fn start_up_names_missing_permissions_and_no_secret_reaches_a_log() {
    let w = world(moves(), &["issues.read", "comments.read"]);
    let (log, file) = log_file(w.dir.path(), "ext-denied");
    let mut child = Command::new(env!("CARGO_BIN_EXE_aurora-git"))
        .arg("--config")
        .arg(&w.config)
        .env("AURORA_URL", format!("http://{}", w.aurora_addr()))
        .env("AURORA_EXTENSION_KEY", &w.ext_key)
        .env("AURORA_GIT_WEBHOOK_SECRET", SECRET)
        .env("AURORA_GIT_LISTEN", "127.0.0.1:0")
        .env("AURORA_GIT_STATE", &w.state)
        .env("RUST_LOG", "debug")
        .stdin(Stdio::null())
        .stdout(file.try_clone().expect("clone"))
        .stderr(file)
        .spawn()
        .expect("spawn");
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().expect("wait") {
            break status;
        }
        assert!(started.elapsed() < READY, "it should have stopped");
        std::thread::sleep(Duration::from_millis(20));
    };
    assert!(!status.success());
    let text = std::fs::read_to_string(&log).expect("log");
    assert!(
        text.contains("comments.write") && text.contains("issues.write"),
        "{text}"
    );
    assert!(!text.contains(&w.ext_key) && !text.contains(SECRET));
}

#[test]
fn a_working_extension_never_logs_the_key_or_the_secret() {
    let w = world(moves(), FULL);
    let (ext, addr) = w.start_ext(None, &w.ext_key);
    let opened = fixture("pull_request_opened.json");
    assert_eq!(send(&addr, "pull_request", "d-1", &opened).status, 200);
    let body = opened.to_string();
    let _ = deliver(
        &addr,
        "pull_request",
        "d-2",
        body.as_bytes(),
        Some("sha256=00"),
    );
    let text = ext.log_text();
    assert!(text.contains("d-1"), "deliveries are logged: {text}");
    assert!(!text.contains(&w.ext_key) && !text.contains(SECRET));
    assert!(!text.contains(&sign(SECRET, body.as_bytes())));
}
