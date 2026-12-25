//! Webhooks: the routes and their permissions against the real binary, delivery
//! to a receiver started by the test (signature, retries, restart), a kill in
//! the middle of the consumer, and the HTTP client's address rules in-process.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use aurora::webhooks::send::{Client, Outgoing, Resolver};
use aurora::webhooks::signing::{self, Rejected};
use aurora_store::webhooks::{TryOutcome, UrlPolicy};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::common;
use common::harness::{Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);
const MEMBER_KEY: &str = "aur_webhook_member_not_a_secret";

// ---- a receiver the test controls ----

#[derive(Clone, Debug)]
struct Hit {
    headers: Vec<(String, String)>,
    body: String,
}

impl Hit {
    fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map_or("", |(_, v)| v.as_str())
    }
}

#[derive(Clone)]
struct Reply {
    status: u16,
    body: String,
    delay: Duration,
    location: Option<String>,
}

fn reply(status: u16) -> Reply {
    Reply {
        status,
        body: "ok".into(),
        delay: Duration::ZERO,
        location: None,
    }
}

struct Receiver {
    addr: SocketAddr,
    hits: Arc<Mutex<Vec<Hit>>>,
}

impl Receiver {
    /// Answers the scripted replies in order, then `200 ok` for ever.
    fn start(script: Vec<Reply>) -> Receiver {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let hits: Arc<Mutex<Vec<Hit>>> = Arc::default();
        let script = Arc::new(Mutex::new(VecDeque::from(script)));
        let h = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (h, s) = (h.clone(), script.clone());
                std::thread::spawn(move || serve(stream, &h, &s));
            }
        });
        Receiver { addr, hits }
    }

    fn url(&self) -> String {
        format!("http://{}/hook?token=sekrit", self.addr)
    }

    fn hits(&self) -> Vec<Hit> {
        self.hits.lock().expect("lock").clone()
    }

    fn wait_for(&self, n: usize) -> Vec<Hit> {
        let until = Instant::now() + Duration::from_secs(30);
        while Instant::now() < until {
            let hits = self.hits();
            if hits.len() >= n {
                return hits;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the receiver got {} requests, not {n}", self.hits().len());
    }
}

fn serve(mut stream: TcpStream, hits: &Mutex<Vec<Hit>>, script: &Mutex<VecDeque<Reply>>) {
    let mut raw = Vec::new();
    let mut chunk = [0_u8; 4096];
    let (head_end, length) = loop {
        let Ok(n) = stream.read(&mut chunk) else {
            return;
        };
        if n == 0 {
            return;
        }
        raw.extend_from_slice(&chunk[..n]);
        if let Some(at) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&raw[..at]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse::<usize>().ok())
                .unwrap_or(0);
            break (at + 4, length);
        }
    };
    while raw.len() < head_end + length {
        let Ok(n) = stream.read(&mut chunk) else {
            return;
        };
        if n == 0 {
            break;
        }
        raw.extend_from_slice(&chunk[..n]);
    }
    let head = String::from_utf8_lossy(&raw[..head_end]).into_owned();
    let headers = head
        .lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    let body = String::from_utf8_lossy(&raw[head_end..]).into_owned();
    hits.lock().expect("lock").push(Hit { headers, body });
    let reply = script
        .lock()
        .expect("lock")
        .pop_front()
        .unwrap_or_else(|| reply(200));
    std::thread::sleep(reply.delay);
    let location = reply
        .location
        .map(|l| format!("Location: {l}\r\n"))
        .unwrap_or_default();
    let text = format!(
        "HTTP/1.1 {} X\r\n{location}Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        reply.status,
        reply.body.len(),
        reply.body
    );
    let _ = stream.write_all(text.as_bytes());
}

// ---- helpers over the real server ----

fn start(db: &Path, failpoint: Option<&str>, env: &[(&str, &str)]) -> Server {
    let mut all = vec![
        ("AURORA_WEBHOOK_ALLOW_HOSTS", "127.0.0.1"),
        ("AURORA_WEBHOOK_RETRY_DELAYS_MS", "300"),
    ];
    all.extend_from_slice(env);
    let mut server = Server::spawn_with(db, failpoint, &all);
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

/// The data file with an owner and a member, each with a key.
fn bootstrap_with_member(db: &Path) -> (String, String) {
    let owner = bootstrap(db);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let store = aurora_store::Store::open(db).expect("open");
        store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO user (id, name, kind, role) VALUES (2, 'member', 'human', 'member')",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO api_key (user_id, name, prefix, key_hash, scope, created)
                     VALUES (2, 'tests', 'aur_webh', ?1, 'write', 1)",
                    [format!("{:x}", Sha256::digest(MEMBER_KEY.as_bytes()))],
                )?;
                Ok(())
            })
            .await
            .expect("insert member");
        store.close().await;
    });
    (owner, MEMBER_KEY.to_string())
}

/// A project TRK with one issue in a started column; returns (started, done).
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

fn create_hook(addr: &str, owner: &str, url: &str, kinds: &[&str]) -> Value {
    ok(
        addr,
        owner,
        "POST",
        "/api/v1/projects/TRK/webhooks",
        Some(json!({"name": "hook", "url": url, "kinds": kinds})),
    )
}

fn move_issue(addr: &str, owner: &str, column: i64) {
    ok(
        addr,
        owner,
        "POST",
        "/api/v1/projects/TRK/issues/1/move",
        Some(json!({"column_id": column})),
    );
}

fn deliveries(addr: &str, key: &str, id: i64) -> Vec<Value> {
    ok(
        addr,
        key,
        "GET",
        &format!("/api/v1/projects/TRK/webhooks/{id}/deliveries"),
        None,
    )
    .as_array()
    .cloned()
    .expect("a list")
}

fn wait_state(addr: &str, key: &str, id: i64, delivery: i64, state: &str) -> Value {
    let until = Instant::now() + Duration::from_secs(30);
    loop {
        let detail = ok(
            addr,
            key,
            "GET",
            &format!("/api/v1/projects/TRK/webhooks/{id}/deliveries/{delivery}"),
            None,
        );
        if detail["state"] == state {
            return detail;
        }
        assert!(Instant::now() < until, "never {state}: {detail}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn now_secs() -> i64 {
    i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("time")
            .as_secs(),
    )
    .expect("fits")
}

// ---- end to end ----

#[test]
fn a_move_is_delivered_signed_and_logged_and_the_secret_is_shown_once() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let (owner, member) = bootstrap_with_member(&db);
    let receiver = Receiver::start(vec![]);
    let server = start(&db, None, &[]);
    let addr = server.addr.clone();
    let (_, done) = board(&addr, &owner);

    let body = json!({"name": "hook", "url": receiver.url(), "kinds": ["issue.moved"]});
    let first = request(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/TRK/webhooks",
        Some(&body),
        Some("make-hook"),
    )
    .expect("answered");
    assert_eq!(first.status, 201, "{}", first.body);
    assert!(first.headers.contains("cache-control: no-store"));
    let made = first.json();
    let secret = made["secret"].as_str().expect("a secret").to_string();
    let id = made["id"].as_i64().expect("id");
    assert!(secret.starts_with("whsec_"));
    let again = request(
        &addr,
        &owner,
        "POST",
        "/api/v1/projects/TRK/webhooks",
        Some(&body),
        Some("make-hook"),
    )
    .expect("answered");
    assert!(again.replayed());
    assert_eq!(again.json()["secret"], Value::Null, "shown once");
    assert_eq!(again.json()["id"], id);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM webhook"), 1);

    move_issue(&addr, &owner, done);
    let hits = receiver.wait_for(1);
    let hit = &hits[0];
    let envelope: Value = serde_json::from_str(&hit.body).expect("json body");
    assert_eq!(envelope["kind"], "issue.moved");
    assert_eq!(envelope["api_version"], 1);
    assert_eq!(envelope["project"], "TRK");
    assert_eq!(hit.header("x-aurora-event"), "issue.moved");
    assert_eq!(hit.header("content-type"), "application/json");
    assert!(hit.header("user-agent").starts_with("Aurora-Webhooks/"));
    let delivery: i64 = hit.header("x-aurora-delivery").parse().expect("an id");

    // The documented check accepts it, and refuses it once it is old.
    let (timestamp, signature) = (
        hit.header("x-aurora-timestamp"),
        hit.header("x-aurora-signature"),
    );
    let now = now_secs();
    assert_eq!(
        signing::verify(&secret, timestamp, signature, hit.body.as_bytes(), now, 300),
        Ok(())
    );
    assert_eq!(
        signing::verify(
            &secret,
            timestamp,
            signature,
            hit.body.as_bytes(),
            now + 3600,
            300
        ),
        Err(Rejected::Timestamp)
    );
    assert_eq!(
        signing::verify(
            "whsec_wrong",
            timestamp,
            signature,
            hit.body.as_bytes(),
            now,
            300
        ),
        Err(Rejected::Signature)
    );

    let detail = wait_state(&addr, &owner, id, delivery, "delivered");
    let attempts = detail["attempt_log"].as_array().expect("tries");
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0]["outcome"], "ok");
    assert_eq!(attempts[0]["status"], 200);
    assert_eq!(attempts[0]["response"], "ok");
    assert_eq!(detail["event_id"], envelope["id"]);

    // A member reads the log and the webhook, but changes nothing.
    assert_eq!(deliveries(&addr, &member, id).len(), 1);
    ok(
        &addr,
        &member,
        "GET",
        &format!("/api/v1/projects/TRK/webhooks/{id}"),
        None,
    );
    for (method, path, body) in [
        (
            "POST",
            "/api/v1/projects/TRK/webhooks".to_string(),
            Some(body.clone()),
        ),
        (
            "PATCH",
            format!("/api/v1/projects/TRK/webhooks/{id}"),
            Some(json!({"name": "x"})),
        ),
        (
            "DELETE",
            format!("/api/v1/projects/TRK/webhooks/{id}"),
            None,
        ),
        (
            "POST",
            format!("/api/v1/projects/TRK/webhooks/{id}/disable"),
            None,
        ),
        (
            "POST",
            format!("/api/v1/projects/TRK/webhooks/{id}/rotate-secret"),
            None,
        ),
        (
            "POST",
            format!("/api/v1/projects/TRK/webhooks/{id}/ping"),
            None,
        ),
        (
            "POST",
            format!("/api/v1/projects/TRK/webhooks/{id}/deliveries/{delivery}/redeliver"),
            None,
        ),
    ] {
        let (status, _) = call(&addr, &member, method, &path, body);
        assert_eq!(status, 403, "{method} {path}");
    }

    // An agent cannot use webhooks at all.
    let made = ok(
        &addr,
        &owner,
        "POST",
        "/api/v1/agents",
        Some(json!({"name": "bot", "command": "echo", "projects": ["TRK"], "create_key": true})),
    );
    let bot = made["key"].as_str().expect("key").to_string();
    for path in [
        "/api/v1/projects/TRK/webhooks".to_string(),
        format!("/api/v1/projects/TRK/webhooks/{id}/deliveries"),
    ] {
        assert_eq!(call(&addr, &bot, "GET", &path, None).0, 403, "{path}");
    }

    // The secret is in the data file's secret table and nowhere else.
    assert_eq!(count(&db, "SELECT COUNT(*) FROM webhook_secret"), 1);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE payload_json LIKE '%whsec_%'"
        ),
        0
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE payload_json LIKE '%sekrit%'"
        ),
        0,
        "the query string of the URL stays out of the log"
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM request_log WHERE response_body LIKE '%whsec_%'"
        ),
        0
    );
    let reads = [
        ok(&addr, &owner, "GET", "/api/v1/projects/TRK/webhooks", None),
        ok(
            &addr,
            &owner,
            "GET",
            &format!("/api/v1/projects/TRK/webhooks/{id}"),
            None,
        ),
        ok(
            &addr,
            &owner,
            "GET",
            "/api/v1/events?after=0&limit=500",
            None,
        ),
    ];
    for read in reads {
        assert!(!read.to_string().contains(&secret), "never in a read");
    }
    let log = server.log_text();
    assert!(!log.contains(&secret), "never in the server log");
    assert!(!log.contains("sekrit"), "nor the URL's query");
    drop(server);
    assert_checks_green(&db, "after delivery");
}

#[test]
fn an_extension_needs_the_webhooks_permission_and_the_403_names_it() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let server = start(&db, None, &[]);
    let addr = server.addr.clone();
    board(&addr, &owner);
    let ext = |name: &str, permissions: &[&str]| -> String {
        let made = ok(
            &addr,
            &owner,
            "POST",
            "/api/v1/extensions",
            Some(json!({"name": name, "version": "1.0.0", "api_version": 1,
                        "permissions": permissions})),
        );
        made["key"].as_str().expect("key").to_string()
    };
    let without = ext("no-hooks", &["issues.read"]);
    let (status, body) = call(
        &addr,
        &without,
        "GET",
        "/api/v1/projects/TRK/webhooks",
        None,
    );
    assert_eq!(status, 403);
    assert!(body.to_string().contains("webhooks.manage"), "{body}");
    let with = ext("hooks", &["webhooks.manage"]);
    let made = ok(
        &addr,
        &with,
        "POST",
        "/api/v1/projects/TRK/webhooks",
        Some(json!({"name": "by-ext", "url": "https://example.com/x", "kinds": ["issue.*"]})),
    );
    assert!(made["secret"].is_string());
    assert_eq!(
        ok(&addr, &with, "GET", "/api/v1/projects/TRK/webhooks", None)
            .as_array()
            .expect("list")
            .len(),
        1
    );
}

#[test]
fn failures_retry_with_the_same_delivery_id_and_a_new_timestamp() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let receiver = Receiver::start(vec![reply(500), reply(503)]);
    let server = start(&db, None, &[("AURORA_WEBHOOK_RETRY_DELAYS_MS", "1200")]);
    let addr = server.addr.clone();
    let (_, done) = board(&addr, &owner);
    let hook = create_hook(&addr, &owner, &receiver.url(), &["issue.moved"]);
    let id = hook["id"].as_i64().expect("id");
    move_issue(&addr, &owner, done);

    let hits = receiver.wait_for(3);
    let ids: Vec<&str> = hits.iter().map(|h| h.header("x-aurora-delivery")).collect();
    assert!(ids.iter().all(|i| *i == ids[0]), "{ids:?}");
    let stamps: Vec<i64> = hits
        .iter()
        .map(|h| h.header("x-aurora-timestamp").parse().expect("seconds"))
        .collect();
    assert!(stamps[2] > stamps[0], "refreshed on each try: {stamps:?}");
    assert!(hits.iter().all(|h| h.body == hits[0].body));
    let delivery: i64 = ids[0].parse().expect("id");
    let detail = wait_state(&addr, &owner, id, delivery, "delivered");
    let log = detail["attempt_log"].as_array().expect("tries");
    let summary: Vec<(i64, &str, i64)> = log
        .iter()
        .map(|a| {
            (
                a["attempt"].as_i64().expect("n"),
                a["outcome"].as_str().expect("outcome"),
                a["status"].as_i64().expect("status"),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [(1, "failed", 500), (2, "failed", 503), (3, "ok", 200)]
    );
    assert!(
        log[0]["error"].as_str().expect("error").contains("500"),
        "{log:?}"
    );
    let hook = ok(
        &addr,
        &owner,
        "GET",
        &format!("/api/v1/projects/TRK/webhooks/{id}"),
        None,
    );
    assert_eq!(
        hook["consecutive_failures"], 0,
        "a success clears the count"
    );
    drop(server);
    assert_checks_green(&db, "after retries");
}

#[test]
fn gone_stops_the_delivery_at_once_and_a_failed_one_can_be_redelivered_and_pinged() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let receiver = Receiver::start(vec![reply(410)]);
    let server = start(&db, None, &[]);
    let addr = server.addr.clone();
    let (_, done) = board(&addr, &owner);
    let hook = create_hook(&addr, &owner, &receiver.url(), &["issue.moved"]);
    let id = hook["id"].as_i64().expect("id");
    move_issue(&addr, &owner, done);
    receiver.wait_for(1);
    let delivery = deliveries(&addr, &owner, id)[0]["id"].as_i64().expect("id");
    let detail = wait_state(&addr, &owner, id, delivery, "failed");
    assert_eq!(detail["attempts"], 1, "410 is not retried");
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(receiver.hits().len(), 1);
    let hook = ok(
        &addr,
        &owner,
        "GET",
        &format!("/api/v1/projects/TRK/webhooks/{id}"),
        None,
    );
    assert_eq!(hook["enabled"], true, "410 disables nothing");

    let path = format!("/api/v1/projects/TRK/webhooks/{id}/deliveries/{delivery}/redeliver");
    let sent = ok(&addr, &owner, "POST", &path, None);
    assert_eq!(sent["id"], delivery, "the same delivery");
    let detail = wait_state(&addr, &owner, id, delivery, "delivered");
    assert_eq!(detail["attempts"], 2);
    let hits = receiver.wait_for(2);
    assert_eq!(
        hits[1].header("x-aurora-delivery"),
        hits[0].header("x-aurora-delivery")
    );
    // A delivery that has settled may be sent again, as often as a person asks.
    let (status, _) = call(&addr, &owner, "POST", &path, None);
    assert_eq!(status, 202);
    receiver.wait_for(3);
}

#[test]
fn a_ping_reaches_the_receiver_even_when_the_webhook_is_off() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let receiver = Receiver::start(vec![]);
    let server = start(&db, None, &[]);
    let addr = server.addr.clone();
    board(&addr, &owner);
    let hook = create_hook(&addr, &owner, &receiver.url(), &["issue.moved"]);
    let id = hook["id"].as_i64().expect("id");
    ok(
        &addr,
        &owner,
        "POST",
        &format!("/api/v1/projects/TRK/webhooks/{id}/disable"),
        None,
    );
    let sent = ok(
        &addr,
        &owner,
        "POST",
        &format!("/api/v1/projects/TRK/webhooks/{id}/ping"),
        None,
    );
    assert_eq!(sent["kind"], "webhook.ping");
    let hits = receiver.wait_for(1);
    assert_eq!(hits[0].header("x-aurora-event"), "webhook.ping");
    let envelope: Value = serde_json::from_str(&hits[0].body).expect("json");
    assert_eq!(envelope["kind"], "webhook.ping");
    assert_eq!(envelope["subject"]["kind"], "webhook");
    wait_state(
        &addr,
        &owner,
        id,
        sent["id"].as_i64().expect("id"),
        "delivered",
    );
}

#[test]
fn many_failures_in_a_row_switch_the_webhook_off_and_the_reason_shows() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let receiver = Receiver::start(std::iter::repeat_with(|| reply(500)).take(20).collect());
    let server = start(
        &db,
        None,
        &[
            ("AURORA_WEBHOOK_DISABLE_AFTER", "3"),
            ("AURORA_WEBHOOK_MAX_ATTEMPTS", "10"),
            ("AURORA_WEBHOOK_RETRY_DELAYS_MS", "200"),
        ],
    );
    let addr = server.addr.clone();
    let (_, done) = board(&addr, &owner);
    let hook = create_hook(&addr, &owner, &receiver.url(), &["issue.moved"]);
    let id = hook["id"].as_i64().expect("id");
    move_issue(&addr, &owner, done);
    let until = Instant::now() + Duration::from_secs(30);
    let off = loop {
        let hook = ok(
            &addr,
            &owner,
            "GET",
            &format!("/api/v1/projects/TRK/webhooks/{id}"),
            None,
        );
        if hook["enabled"] == false {
            break hook;
        }
        assert!(Instant::now() < until, "never switched off: {hook}");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert!(
        off["disabled_reason"]
            .as_str()
            .expect("reason")
            .contains("3 failed tries in a row"),
        "{off}"
    );
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'webhook.auto_disabled'"
        ),
        1
    );
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(receiver.hits().len(), 3, "nothing is sent while it is off");
    drop(server);
    assert_checks_green(&db, "after auto-disable");
}

#[test]
fn an_address_that_is_not_allowed_is_refused_and_nothing_is_sent() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let receiver = Receiver::start(vec![]);
    // Saved while the host is allowed, then the server starts without the
    // allow list: the loopback receiver is a private target again.
    let allowing = start(&db, None, &[]);
    let (_, done) = board(&allowing.addr, &owner);
    let hook = create_hook(&allowing.addr, &owner, &receiver.url(), &["issue.moved"]);
    let id = hook["id"].as_i64().expect("id");
    drop(allowing);
    let mut server = Server::spawn_with(&db, None, &[("AURORA_WEBHOOK_RETRY_DELAYS_MS", "300")]);
    server.wait_ready(READY).expect("ready");
    let addr = server.addr.clone();
    move_issue(&addr, &owner, done);
    let until = Instant::now() + Duration::from_secs(30);
    let first = loop {
        let list = deliveries(&addr, &owner, id);
        if let Some(d) = list.first()
            && d["last"].is_object()
        {
            break d["id"].as_i64().expect("id");
        }
        assert!(Instant::now() < until, "never tried");
        std::thread::sleep(Duration::from_millis(100));
    };
    let detail = ok(
        &addr,
        &owner,
        "GET",
        &format!("/api/v1/projects/TRK/webhooks/{id}/deliveries/{first}"),
        None,
    );
    let attempt = &detail["attempt_log"][0];
    assert_eq!(attempt["outcome"], "refused", "{detail}");
    assert!(
        attempt["error"]
            .as_str()
            .expect("error")
            .contains("loopback"),
        "{attempt}"
    );
    assert!(receiver.hits().is_empty(), "nothing reached the receiver");
    // A URL with credentials, a plain-http public host or a local address is
    // refused up front.
    for url in [
        "http://localhost:9999/x",
        "https://user:pw@example.com/",
        "http://example.com/",
        "ftp://x/",
    ] {
        let (status, _) = call(
            &addr,
            &owner,
            "POST",
            "/api/v1/projects/TRK/webhooks",
            Some(json!({"name": "bad", "url": url, "kinds": ["issue.*"]})),
        );
        assert_eq!(status, 422, "{url}");
    }
}

// ---- crashes and restarts ----

#[test]
fn killing_the_server_between_the_rows_and_the_cursor_delivers_each_event_once_after_the_restart() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let receiver = Receiver::start(vec![]);
    let mut server = start(&db, Some("webhook_mid_step"), &[]);
    let addr = server.addr.clone();
    let (_, done) = board(&addr, &owner);
    create_hook(&addr, &owner, &receiver.url(), &["issue.moved"]);
    move_issue(&addr, &owner, done);
    assert!(
        server.wait_exit(Duration::from_secs(30)).is_some(),
        "the server is gone"
    );
    assert_eq!(
        count(&db, "SELECT COUNT(*) FROM webhook_delivery"),
        0,
        "rolled back"
    );
    assert!(receiver.hits().is_empty());
    assert_checks_green(&db, "after the kill");

    let again = start(&db, None, &[]);
    receiver.wait_for(1);
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(count(&db, "SELECT COUNT(*) FROM webhook_delivery"), 1);
    assert_eq!(
        receiver.hits().len(),
        1,
        "exactly one delivery of the one event"
    );
    drop(again);
    assert_checks_green(&db, "after the restart");
}

#[test]
fn a_pending_retry_survives_a_restart_and_is_sent_after_it() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let receiver = Receiver::start(vec![reply(500)]);
    let mut server = start(&db, None, &[("AURORA_WEBHOOK_RETRY_DELAYS_MS", "3000")]);
    let addr = server.addr.clone();
    let (_, done) = board(&addr, &owner);
    let hook = create_hook(&addr, &owner, &receiver.url(), &["issue.moved"]);
    let id = hook["id"].as_i64().expect("id");
    move_issue(&addr, &owner, done);
    receiver.wait_for(1);
    let until = Instant::now() + Duration::from_secs(30);
    while count(&db, "SELECT COUNT(*) FROM webhook_attempt") < 1 {
        assert!(Instant::now() < until, "the failed try was never recorded");
        std::thread::sleep(Duration::from_millis(50));
    }
    server.kill();
    drop(server);
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM webhook_delivery WHERE state = 'pending'"
        ),
        1
    );

    let again = start(&db, None, &[("AURORA_WEBHOOK_RETRY_DELAYS_MS", "3000")]);
    let addr = again.addr.clone();
    let hits = receiver.wait_for(2);
    assert_eq!(
        hits[1].header("x-aurora-delivery"),
        hits[0].header("x-aurora-delivery")
    );
    let delivery = deliveries(&addr, &owner, id)[0]["id"].as_i64().expect("id");
    let detail = wait_state(&addr, &owner, id, delivery, "delivered");
    assert_eq!(detail["attempts"], 2);
    drop(again);
    assert_checks_green(&db, "after the restart");
}

#[test]
fn a_workflow_block_sends_retries_and_survives_restarts() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let receiver = Receiver::start(vec![reply(500)]);
    let env = [
        ("AURORA_WORKFLOW_ENGINE", "1"),
        ("AURORA_WEBHOOK_RETRY_DELAYS_MS", "3000"),
    ];
    let mut server = start(&db, None, &env);
    let addr = server.addr.clone();
    let (_, done) = board(&addr, &owner);
    let hook = create_hook(&addr, &owner, &receiver.url(), &[]);
    let id = hook["id"].as_i64().expect("id");
    let definition = json!({"name": "notify", "links": [
        {"key": "tell", "on": "issue.moved", "settle_seconds": 3,
         "action": {"kind": "send_webhook", "webhook": "hook"}}
    ]});
    let made = json!({"definition": definition});
    let path = "/api/v1/projects/TRK/workflows";
    ok(&addr, &owner, "POST", path, Some(made));
    let enable = "/api/v1/projects/TRK/workflows/notify/enable";
    ok(&addr, &owner, "POST", enable, None);

    // Killed between the event and the send.
    move_issue(&addr, &owner, done);
    server.kill();
    drop(server);
    assert_eq!(count(&db, "SELECT COUNT(*) FROM webhook_delivery"), 0);
    assert!(receiver.hits().is_empty());

    // Killed again with the first try failed and the second still to come.
    let mut server = start(&db, None, &env);
    receiver.wait_for(1);
    let until = Instant::now() + Duration::from_secs(30);
    while count(&db, "SELECT COUNT(*) FROM webhook_attempt") < 1 {
        assert!(Instant::now() < until, "the failed try was never recorded");
        std::thread::sleep(Duration::from_millis(50));
    }
    server.kill();
    drop(server);

    let again = start(&db, None, &env);
    let addr = again.addr.clone();
    let hits = receiver.wait_for(2);
    assert_eq!(hits[1].header("x-aurora-event"), "workflow.webhook_sent");
    assert_eq!(
        hits[1].header("x-aurora-delivery"),
        hits[0].header("x-aurora-delivery")
    );
    assert!(hits[1].header("x-aurora-signature").starts_with("sha256="));
    let body: Value = serde_json::from_str(&hits[1].body).expect("json");
    assert_eq!(body["payload"]["issue"]["key"], "TRK-1");
    let delivery = deliveries(&addr, &owner, id)[0]["id"].as_i64().expect("id");
    wait_state(&addr, &owner, id, delivery, "delivered");
    assert_eq!(deliveries(&addr, &owner, id).len(), 1);
    drop(again);
    assert_checks_green(&db, "after a workflow's webhook");
}

// ---- the HTTP client, in-process ----

fn client(policy: UrlPolicy, timeout: Duration, resolver: Resolver) -> Client {
    Client {
        policy,
        timeout,
        resolver,
    }
}

fn allow_loopback() -> UrlPolicy {
    UrlPolicy {
        allow_insecure: false,
        allow_hosts: vec!["127.0.0.1".into(), "hook.test".into()],
    }
}

fn outgoing<'a>(url: &'a str, body: &'a str) -> Outgoing<'a> {
    Outgoing {
        url,
        event_kind: "issue.moved",
        delivery_id: 7,
        secret: "whsec_x",
        body,
        timestamp: 1_700_000_000,
    }
}

fn system() -> Resolver {
    aurora::webhooks::send::system_resolver()
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let target = Receiver::start(vec![]);
    let mut moved = reply(302);
    moved.location = Some(format!("http://{}/elsewhere", target.addr));
    let first = Receiver::start(vec![moved]);
    let url = format!("http://{}/hook", first.addr);
    let tried = client(allow_loopback(), Duration::from_secs(5), system())
        .send(&outgoing(&url, "{}"))
        .await;
    assert_eq!(tried.outcome, TryOutcome::Failed);
    assert_eq!(tried.status, Some(302));
    assert!(target.hits().is_empty(), "the redirect target saw nothing");
    assert_eq!(first.hits().len(), 1);
}

#[tokio::test]
async fn a_long_answer_is_cut_at_four_kibibytes() {
    let mut long = reply(200);
    long.body = "x".repeat(20_000);
    let receiver = Receiver::start(vec![long]);
    let url = format!("http://{}/", receiver.addr);
    let tried = client(allow_loopback(), Duration::from_secs(5), system())
        .send(&outgoing(&url, "{}"))
        .await;
    assert_eq!(tried.outcome, TryOutcome::Ok);
    assert_eq!(tried.response.len(), 4096);
}

#[tokio::test]
async fn a_slow_receiver_times_out_and_a_closed_port_is_a_failed_try() {
    let mut slow = reply(200);
    slow.delay = Duration::from_secs(3);
    let receiver = Receiver::start(vec![slow]);
    let url = format!("http://{}/", receiver.addr);
    let started = Instant::now();
    let tried = client(allow_loopback(), Duration::from_secs(1), system())
        .send(&outgoing(&url, "{}"))
        .await;
    assert!(started.elapsed() < Duration::from_millis(2500));
    assert_eq!(tried.outcome, TryOutcome::Failed);
    assert_eq!(tried.status, None);
    assert!(tried.error.contains("no answer within"), "{}", tried.error);

    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("addr")
    };
    let url = format!("http://{closed}/");
    let tried = client(allow_loopback(), Duration::from_secs(5), system())
        .send(&outgoing(&url, "{}"))
        .await;
    assert_eq!(tried.outcome, TryOutcome::Failed);
    assert!(tried.error.contains("could not connect"), "{}", tried.error);
}

#[tokio::test]
async fn private_loopback_link_local_and_metadata_targets_are_refused_before_connecting() {
    let strict = client(UrlPolicy::default(), Duration::from_secs(2), system());
    for url in [
        "http://127.0.0.1:9/",
        "http://localhost:9/",
        "http://[::1]:9/",
        "http://169.254.169.254/latest/meta-data/",
        "http://10.1.2.3/",
        "http://192.168.0.9/",
        "http://172.16.5.5/",
        "http://[fd00:ec2::254]/",
        "http://[::ffff:127.0.0.1]:9/",
    ] {
        let tried = strict.send(&outgoing(url, "{}")).await;
        assert_eq!(tried.outcome, TryOutcome::Refused, "{url}: {tried:?}");
        assert!(
            tried.error.contains("webhook-allow-host"),
            "{url}: {}",
            tried.error
        );
    }
    // With the owner's switch, the same targets are allowed to be tried.
    let open = client(
        UrlPolicy {
            allow_insecure: true,
            allow_hosts: vec![],
        },
        Duration::from_secs(2),
        system(),
    );
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        listener.local_addr().expect("addr")
    };
    let tried = open
        .send(&outgoing(&format!("http://{closed}/"), "{}"))
        .await;
    assert_eq!(
        tried.outcome,
        TryOutcome::Failed,
        "tried, and the port was closed"
    );
}

#[tokio::test]
async fn the_host_is_resolved_once_and_the_checked_address_is_the_one_connected_to() {
    let receiver = Receiver::start(vec![]);
    let calls = Arc::new(AtomicUsize::new(0));
    // First answer: the receiver (allowed by name). A rebinding attacker would
    // answer something else the second time; there is no second lookup.
    let resolver: Resolver = {
        let calls = calls.clone();
        let target = receiver.addr.ip();
        Arc::new(move |_host, _port| {
            let n = calls.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                if n == 0 {
                    Ok(vec![target])
                } else {
                    Ok(vec!["169.254.169.254".parse::<IpAddr>().expect("ip")])
                }
            })
        })
    };
    let url = format!("http://hook.test:{}/", receiver.addr.port());
    let c = client(allow_loopback(), Duration::from_secs(5), resolver);
    let tried = c.send(&outgoing(&url, "{}")).await;
    assert_eq!(tried.outcome, TryOutcome::Ok, "{tried:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "one lookup per try");
    assert_eq!(receiver.hits().len(), 1);
    assert_eq!(
        receiver.hits()[0].header("host"),
        format!("hook.test:{}", receiver.addr.port())
    );

    // The same name, not allowed, that answers with a private address: refused.
    let resolver: Resolver = Arc::new(|_h, _p| {
        Box::pin(async {
            Ok(vec![
                "93.184.216.34".parse::<IpAddr>().expect("ip"),
                "10.0.0.1".parse().expect("ip"),
            ])
        })
    });
    let c = client(UrlPolicy::default(), Duration::from_secs(5), resolver);
    let tried = c.send(&outgoing("https://rebind.example/hook", "{}")).await;
    assert_eq!(tried.outcome, TryOutcome::Refused, "{tried:?}");
    assert!(tried.error.contains("10.0.0.1"), "{}", tried.error);
}

#[tokio::test]
async fn an_unresolvable_host_is_a_failed_try() {
    let resolver: Resolver =
        Arc::new(|_h, _p| Box::pin(async { Err(std::io::Error::other("no such host")) }));
    let tried = client(UrlPolicy::default(), Duration::from_secs(2), resolver)
        .send(&outgoing("https://nowhere.example/hook", "{}"))
        .await;
    assert_eq!(tried.outcome, TryOutcome::Failed);
    assert!(tried.error.contains("could not resolve"), "{}", tried.error);
}

// ---- retention ----

#[tokio::test]
async fn the_delivery_log_is_trimmed_only_when_the_limit_is_set() {
    use aurora::retention::{Policy, run_pass};
    use aurora_store::auth::{Principal, Role, Scope};
    use aurora_store::webhooks::{NewWebhook, Retry, Tried, record_attempt};

    let dir = tempfile::tempdir().expect("a folder");
    let store = aurora_store::Store::open(dir.path().join("test.db")).expect("open");
    store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner');",
            )?;
            Ok(())
        })
        .await
        .expect("setup");
    let owner = Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    };
    store
        .write(move |tx| {
            aurora_store::projects::create_project(tx, 1, &owner, "TRK", "Tracker", None)
        })
        .await
        .expect("project");
    let hook = store
        .write(move |tx| {
            aurora_store::webhooks::create(
                tx,
                10,
                &owner,
                "TRK",
                NewWebhook {
                    name: "h".into(),
                    url: "https://example.com/".into(),
                    kinds: vec!["issue.*".into()],
                    enabled: None,
                },
                &UrlPolicy::default(),
            )
        })
        .await
        .expect("hook");
    let id = hook.webhook.id;
    // Two settled deliveries a year old and one pending, written directly.
    let year_ago = aurora_store::now_millis() - 365 * 24 * 3_600_000;
    store
        .write(move |tx| {
            for event in 1..=3_i64 {
                tx.execute(
                    "INSERT INTO webhook_delivery (webhook_id, event_id, kind, state, round_started, next_attempt, created)
                     VALUES (?1, ?2, 'issue.created', 'pending', ?3, ?3, ?3)",
                    aurora_store::rusqlite::params![id, event, year_ago],
                )?;
            }
            Ok(())
        })
        .await
        .expect("rows");
    for delivery in 1..=2_i64 {
        store
            .write(move |tx| {
                record_attempt(
                    tx,
                    year_ago,
                    delivery,
                    &Tried {
                        outcome: TryOutcome::Ok,
                        status: Some(200),
                        duration_ms: 1,
                        response: String::new(),
                        error: String::new(),
                        permanent: false,
                    },
                    &Retry::default(),
                    0.0,
                )
            })
            .await
            .expect("settled");
    }
    let count = |sql: &'static str| {
        let store = store.clone();
        async move {
            store
                .read(move |c| Ok(c.query_row(sql, [], |r| r.get::<_, i64>(0))?))
                .await
                .expect("count")
        }
    };
    let off = run_pass(&store, &Policy::default(), false)
        .await
        .expect("pass");
    assert_eq!(off.webhook_deliveries_removed, 0);
    assert_eq!(count("SELECT COUNT(*) FROM webhook_delivery").await, 3);

    let on = Policy {
        webhook_log_max_age: Some(Duration::from_secs(30 * 24 * 3600)),
        ..Policy::default()
    };
    assert!(!on.is_off());
    let done = run_pass(&store, &on, false).await.expect("pass");
    assert_eq!(done.webhook_deliveries_removed, 2);
    assert_eq!(
        count("SELECT COUNT(*) FROM webhook_delivery").await,
        1,
        "the pending one stays"
    );
    assert_eq!(count("SELECT COUNT(*) FROM webhook_attempt").await, 0);
    store.close().await;
}
