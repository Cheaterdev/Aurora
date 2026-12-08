//! The automations page: the rules with their switch and last firing, the
//! firing log, the JSON forms with their messages, who may use them, and that
//! a form from another site is refused.

use std::net::SocketAddr;
use std::time::Duration;

use aurora_store::Store;
use aurora_store::automations::{self, Limits};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const PASSWORD: &str = "Correct-Horse-Battery-9";
const ORIGIN: (&str, &str) = ("Origin", "http://localhost");

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

async fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Resp {
    let mut text = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (k, v) in headers {
        text.push_str(&format!("{k}: {v}\r\n"));
    }
    text.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(text.as_bytes()).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Resp {
        status,
        headers,
        body: body.to_string(),
    }
}

fn enc(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn encode(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

struct Server {
    addr: SocketAddr,
    store: Store,
    cookie: String,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<anyhow::Result<()>>>,
    _dir: tempfile::TempDir,
}

impl Server {
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(aurora::serve(
            listener,
            store.clone(),
            async {
                let _ = stopped.await;
            },
            aurora::ShutdownHooks::new(),
        ));
        let resp = send(
            addr,
            "POST",
            "/setup",
            &[("Content-Type", "application/x-www-form-urlencoded")],
            &format!("name=owner&password={PASSWORD}"),
        )
        .await;
        assert_eq!(resp.status, 303, "{}", resp.body);
        let cookie = resp
            .header("set-cookie")
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_string();
        Server {
            addr,
            store,
            cookie,
            stop: Some(stop),
            task: Some(task),
            _dir: dir,
        }
    }

    async fn api(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let text = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let resp = send(
            self.addr,
            method,
            &format!("/api/v1{path}"),
            &[
                ("Cookie", &self.cookie),
                ("X-Requested-With", "aurora"),
                ("Content-Type", "application/json"),
            ],
            &text,
        )
        .await;
        (
            resp.status,
            serde_json::from_str(&resp.body).unwrap_or(Value::Null),
        )
    }

    async fn page(&self, path: &str) -> Resp {
        send(self.addr, "GET", path, &[("Cookie", &self.cookie)], "").await
    }

    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> Resp {
        send(
            self.addr,
            "POST",
            path,
            &[
                ("Cookie", &self.cookie),
                ORIGIN,
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            &encode(fields),
        )
        .await
    }

    /// The consumer, which only the binary's start-up runs, driven by hand.
    async fn fire_pending(&self) {
        loop {
            let more = self
                .store
                .write(|tx| automations::step(tx, aurora_store::now_millis(), Limits::default()))
                .await
                .unwrap();
            if !more {
                return;
            }
        }
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }

    async fn shutdown(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(task) = self.task.take() {
            tokio::time::timeout(Duration::from_secs(5), task)
                .await
                .expect("server stops")
                .unwrap()
                .unwrap();
        }
    }
}

async fn world() -> Server {
    let server = Server::start().await;
    // The binary's start-up does this; the consumer then sees what follows.
    server
        .store
        .write(|tx| automations::register_consumer(tx, aurora_store::now_millis()))
        .await
        .unwrap();
    let (status, _) = server
        .api(
            "POST",
            "/projects",
            json!({"key": "WEB", "name": "Website"}),
        )
        .await;
    assert_eq!(status, 201);
    server
        .api("POST", "/projects/WEB/issue-types", json!({"name": "Task"}))
        .await;
    server
}

fn rule_text(name: &str) -> String {
    json!({
        "name": name,
        "trigger": "issue.created",
        "condition": {},
        "actions": [{"kind": "comment", "text": "hello {issue}"}],
    })
    .to_string()
}

fn location(resp: &Resp) -> &str {
    resp.header("location").unwrap_or("")
}

#[tokio::test]
async fn the_page_creates_edits_and_switches_rules_and_shows_the_log() {
    let server = world().await;
    let empty = server.page("/p/WEB/automations").await;
    assert_eq!(empty.status, 200);
    assert!(empty.body.contains("New rule"));
    assert!(!empty.body.contains("data-rule-id"));
    assert!(empty.body.contains("name=\"json\""));
    assert!(empty.body.contains("name=\"viewport\""));
    assert!(empty.body.contains("href=\"/p/WEB/automations\""));
    assert!(
        empty
            .header("content-security-policy")
            .is_some_and(|csp| csp.contains("script-src 'self'")),
        "the page keeps the strict policy: no inline script or style"
    );
    assert!(!empty.body.contains("<script>"));
    assert_eq!(server.page("/p/NOPE/automations").await.status, 404);

    // Text that is not a rule comes back with the reason and what was typed.
    let broken = server
        .post("/p/WEB/automations/new", &[("json", "{\"name\": ")])
        .await;
    assert_eq!(broken.status, 422);
    assert!(broken.body.contains("is not a valid rule"));
    assert!(broken.body.contains("{&quot;name&quot;: "));
    // A rule that parses but is refused gives the store's reason.
    let bad_text = json!({"name": "bad", "trigger": "issue.created",
        "actions": [{"kind": "move", "column_id": 99999}]})
    .to_string();
    let bad = server
        .post("/p/WEB/automations/new", &[("json", &bad_text)])
        .await;
    assert_eq!(bad.status, 422);
    assert!(
        bad.body.contains("not a column of project WEB"),
        "{}",
        bad.body
    );
    assert!(bad.body.contains("role=\"alert\""));
    assert_eq!(server.count("SELECT COUNT(*) FROM automation").await, 0);

    // A good one: redirect, then the list shows it on, never fired.
    let made = server
        .post(
            "/p/WEB/automations/new",
            &[
                ("json", &rule_text("greet <b>new</b> issues")),
                ("request_id", "form-create-0001"),
            ],
        )
        .await;
    assert_eq!(made.status, 303);
    assert_eq!(location(&made), "/p/WEB/automations?done=created");
    // Sending the same form again changes nothing.
    let again = server
        .post(
            "/p/WEB/automations/new",
            &[
                ("json", &rule_text("greet <b>new</b> issues")),
                ("request_id", "form-create-0001"),
            ],
        )
        .await;
    assert_eq!(again.status, 303);
    assert_eq!(server.count("SELECT COUNT(*) FROM automation").await, 1);
    let listed = server.page(location(&made)).await;
    assert_eq!(listed.status, 200);
    assert!(listed.body.contains("The rule was created."));
    assert!(listed.body.contains("greet &lt;b&gt;new&lt;/b&gt; issues"));
    assert!(!listed.body.contains("<b>new</b>"), "names are escaped");
    assert!(listed.body.contains("role=\"switch\" checked"));
    assert!(listed.body.contains("data-enabled=\"true\""));
    assert!(listed.body.contains("never fired"));
    assert!(listed.body.contains("Nothing has fired yet."));
    let id = server
        .count("SELECT id FROM automation ORDER BY id LIMIT 1")
        .await;

    // The switch is a form post of its own.
    let off = server
        .post(
            &format!("/p/WEB/automations/{id}/toggle"),
            &[("enabled", "no"), ("request_id", "form-toggle-0001")],
        )
        .await;
    assert_eq!(off.status, 303);
    assert_eq!(location(&off), "/p/WEB/automations?done=off");
    server
        .post(
            &format!("/p/WEB/automations/{id}/toggle"),
            &[("enabled", "no"), ("request_id", "form-toggle-0001")],
        )
        .await;
    assert_eq!(
        server
            .count("SELECT COUNT(*) FROM event WHERE kind = 'automation.disabled'")
            .await,
        1
    );
    let page = server.page("/p/WEB/automations?done=off").await;
    assert!(page.body.contains("role=\"switch\""));
    assert!(!page.body.contains("role=\"switch\" checked"));
    assert!(page.body.contains("data-enabled=\"false\""));
    let on = server
        .post(
            &format!("/p/WEB/automations/{id}/toggle"),
            &[("enabled", "yes")],
        )
        .await;
    assert_eq!(location(&on), "/p/WEB/automations?done=on");

    // Edit through the JSON box: only the fields present change.
    let edited = server
        .post(
            &format!("/p/WEB/automations/{id}/save"),
            &[("json", "{\"name\": \"hello\"}")],
        )
        .await;
    assert_eq!(edited.status, 303);
    assert_eq!(location(&edited), "/p/WEB/automations?done=saved");
    let refused = server
        .post(
            &format!("/p/WEB/automations/{id}/save"),
            &[("json", "{\"trigger\": \"nope\"}")],
        )
        .await;
    assert_eq!(refused.status, 422);
    assert!(refused.body.contains("cannot trigger on"));
    assert!(
        refused
            .body
            .contains("{&quot;trigger&quot;: &quot;nope&quot;}")
    );
    let unknown = server
        .post(
            &format!("/p/WEB/automations/{id}/save"),
            &[("json", "{\"colour\": \"red\"}")],
        )
        .await;
    assert_eq!(unknown.status, 422);
    assert!(unknown.body.contains("unknown field"));

    // A firing shows in the log and as the rule's last firing.
    let (status, _) = server
        .api("POST", "/projects/WEB/issues", json!({"title": "one"}))
        .await;
    assert_eq!(status, 201);
    server.fire_pending().await;
    let page = server.page("/p/WEB/automations").await;
    assert!(
        page.body.contains("data-outcome=\"fired\""),
        "{}",
        page.body
    );
    assert!(page.body.contains("hello"));
    assert!(page.body.contains("Firing log"));
    assert!(!page.body.contains("Nothing has fired yet."));
    let (status, comments) = server
        .api("GET", "/projects/WEB/issues/1/comments", Value::Null)
        .await;
    assert_eq!(status, 200);
    assert_eq!(comments[0]["body"], "hello WEB-1");
    server.shutdown().await;
}

#[tokio::test]
async fn a_form_from_another_site_or_an_agent_key_is_refused() {
    let server = world().await;
    // No Origin header, or another site's: refused, nothing changes.
    let bare = send(
        server.addr,
        "POST",
        "/p/WEB/automations/new",
        &[
            ("Cookie", &server.cookie),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        &encode(&[("json", &rule_text("x"))]),
    )
    .await;
    assert_eq!(bare.status, 403);
    let foreign = send(
        server.addr,
        "POST",
        "/p/WEB/automations/new",
        &[
            ("Cookie", &server.cookie),
            ("Origin", "http://evil.example"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        &encode(&[("json", &rule_text("x"))]),
    )
    .await;
    assert_eq!(foreign.status, 403);
    assert_eq!(server.count("SELECT COUNT(*) FROM automation").await, 0);
    // Not signed in: the page sends you to sign in.
    let anonymous = send(server.addr, "GET", "/p/WEB/automations", &[], "").await;
    assert!(
        anonymous.status == 303 || anonymous.status == 401,
        "{}",
        anonymous.status
    );
    // A registered agent's key is not for the pages, even with the flag.
    let (status, made) = server
        .api(
            "POST",
            "/agents",
            json!({"name": "bot", "command": "x", "projects": ["WEB"],
                   "manage_automations": true, "create_key": true}),
        )
        .await;
    assert_eq!(status, 201, "{made}");
    assert_eq!(made["agent"]["manage_automations"], true);
    let key = made["key"].as_str().unwrap();
    let bearer = format!("Bearer {key}");
    let agent_page = send(
        server.addr,
        "GET",
        "/p/WEB/automations",
        &[("Authorization", &bearer)],
        "",
    )
    .await;
    assert_eq!(agent_page.status, 403);
    server.shutdown().await;
}
