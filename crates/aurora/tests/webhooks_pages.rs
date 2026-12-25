//! The webhooks page: the list with its switch, the one-time secret, the
//! delivery log with every try and the Redeliver button, the forms and their
//! messages, who may use them, and that a form from another site is refused.

use std::net::SocketAddr;
use std::time::Duration;

use aurora_store::Store;
use aurora_store::webhooks::{self, Retry, Tried, TryOutcome};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const PASSWORD: &str = "Correct-Horse-Battery-9";
const ORIGIN: (&str, &str) = ("Origin", "http://localhost");
const MEMBER_KEY: &str = "aur_webhook_pages_member_not_a_secret";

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

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }

    /// What the sender does for one delivery, by hand: the page is what is
    /// under test, not the network. Returns the delivery's id.
    async fn settle(&self, delivery: i64, status: Option<u16>, outcome: TryOutcome, error: &str) {
        let tried = Tried {
            outcome,
            status,
            duration_ms: 12,
            response: if outcome == TryOutcome::Ok {
                String::new()
            } else {
                "<i>upstream said no</i>".into()
            },
            error: error.to_string(),
            permanent: outcome != TryOutcome::Ok,
        };
        self.store
            .write(move |tx| {
                webhooks::record_attempt(
                    tx,
                    aurora_store::now_millis(),
                    delivery,
                    &tried,
                    &Retry::default(),
                    0.0,
                )
            })
            .await
            .unwrap();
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
    let (status, _) = server
        .api(
            "POST",
            "/projects",
            json!({"key": "WEB", "name": "Website"}),
        )
        .await;
    assert_eq!(status, 201);
    server
}

fn location(resp: &Resp) -> &str {
    resp.header("location").unwrap_or("")
}

fn new_hook<'a>(name: &'a str, url: &'a str, id: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("name", name),
        ("url", url),
        ("kinds", "issue.moved\ncomment.*"),
        ("enabled", "yes"),
        ("request_id", id),
    ]
}

#[tokio::test]
async fn the_page_creates_shows_the_secret_once_and_switches_webhooks() {
    let server = world().await;
    let empty = server.page("/p/WEB/settings/webhooks").await;
    assert_eq!(empty.status, 200);
    assert!(empty.body.contains("New webhook"));
    assert!(!empty.body.contains("data-webhook-id"));
    assert!(empty.body.contains("name=\"viewport\""));
    assert!(
        empty
            .body
            .contains("href=\"/p/WEB/settings/webhooks\" aria-current=\"page\"")
    );
    let new = server.page("/p/WEB/settings/webhooks/new").await;
    assert!(new.body.contains("name=\"url\""));
    assert!(empty.body.contains("href=\"/p/WEB/settings/contexts\""));
    assert!(
        !empty.body.contains("href=\"/p/WEB/webhooks\""),
        "no menu entry"
    );
    let old = server.page("/p/WEB/webhooks?hook=3&done=ping").await;
    assert_eq!(old.status, 303);
    assert_eq!(location(&old), "/p/WEB/settings/webhooks?hook=3&done=ping");
    assert!(
        empty
            .header("content-security-policy")
            .is_some_and(|csp| csp.contains("script-src 'self'")),
        "the page keeps the strict policy: no inline script or style"
    );
    assert!(!empty.body.contains("<script>"));
    assert!(!empty.body.contains("style="));
    assert_eq!(server.page("/p/NOPE/settings/webhooks").await.status, 404);

    // A refused form comes back with the reason and what was typed.
    let plain = server
        .post(
            "/p/WEB/settings/webhooks/new",
            &new_hook("deploys", "http://hooks.example.com/a", "form-create-0000"),
        )
        .await;
    assert_eq!(plain.status, 422);
    assert!(plain.body.contains("role=\"alert\""));
    assert!(plain.body.contains("http://hooks.example.com/a"));
    assert!(!plain.body.contains("whsec_"));
    let bad_kind = server
        .post(
            "/p/WEB/settings/webhooks/new",
            &[
                ("name", "deploys"),
                ("url", "https://hooks.example.com/a"),
                ("kinds", "nonsense"),
            ],
        )
        .await;
    assert_eq!(bad_kind.status, 422, "{}", bad_kind.body);
    assert_eq!(server.count("SELECT COUNT(*) FROM webhook").await, 0);

    // A good one: the answer shows the secret, once.
    let made = server
        .post(
            "/p/WEB/settings/webhooks/new",
            &new_hook(
                "deploys <b>now</b>",
                "https://hooks.example.com/a",
                "form-create-0001",
            ),
        )
        .await;
    assert_eq!(made.status, 200, "{}", made.body);
    assert_eq!(made.header("cache-control"), Some("no-store"));
    let secret = made
        .body
        .split("whsec_")
        .nth(1)
        .and_then(|rest| rest.split('<').next())
        .map(|rest| format!("whsec_{rest}"))
        .expect("the secret is on the page");
    assert!(secret.len() > 20, "{secret}");
    assert!(made.body.contains("It is shown only now"));
    assert!(made.body.contains("data-webhook-id"));
    assert!(made.body.contains("deploys &lt;b&gt;now&lt;/b&gt;"));
    assert!(!made.body.contains("<b>now</b>"), "names are escaped");

    // Sending the same form again changes nothing and shows no secret.
    let again = server
        .post(
            "/p/WEB/settings/webhooks/new",
            &new_hook(
                "deploys <b>now</b>",
                "https://hooks.example.com/a",
                "form-create-0001",
            ),
        )
        .await;
    assert_eq!(again.status, 303);
    assert_eq!(location(&again), "/p/WEB/settings/webhooks?done=repeated");
    assert!(!again.body.contains(&secret));
    assert_eq!(server.count("SELECT COUNT(*) FROM webhook").await, 1);
    let after = server.page(location(&again)).await;
    assert!(after.body.contains("shown only once"));
    assert!(!after.body.contains(&secret), "the list never shows it");
    assert!(after.body.contains("role=\"switch\" checked"));
    assert!(after.body.contains("data-enabled=\"true\""));
    assert!(after.body.contains("issue.moved"));
    assert!(after.body.contains("comment.*"));
    assert!(after.body.contains("https://hooks.example.com/a"));
    // Neither the event, the request log nor the log output holds the secret.
    let leaked = server
        .count("SELECT COUNT(*) FROM request_log WHERE response_body LIKE '%whsec_%'")
        .await
        + server
            .count("SELECT COUNT(*) FROM event WHERE payload_json LIKE '%whsec_%'")
            .await;
    assert_eq!(leaked, 0);
    let id = server.count("SELECT id FROM webhook LIMIT 1").await;

    // The switch is a form post of its own and is safe to repeat.
    let off = server
        .post(
            &format!("/p/WEB/settings/webhooks/{id}/toggle"),
            &[("enabled", "no"), ("request_id", "form-toggle-0001")],
        )
        .await;
    assert_eq!(off.status, 303);
    assert_eq!(location(&off), "/p/WEB/settings/webhooks?done=off");
    server
        .post(
            &format!("/p/WEB/settings/webhooks/{id}/toggle"),
            &[("enabled", "no"), ("request_id", "form-toggle-0001")],
        )
        .await;
    assert_eq!(
        server
            .count("SELECT COUNT(*) FROM event WHERE kind = 'webhook.disabled'")
            .await,
        1
    );
    let page = server.page("/p/WEB/settings/webhooks?done=off").await;
    assert!(page.body.contains("hook-switch-"));
    assert!(
        !page
            .body
            .contains("type=\"checkbox\" role=\"switch\" checked data-submit")
    );
    assert!(page.body.contains("data-enabled=\"false\""));
    let on = server
        .post(
            &format!("/p/WEB/settings/webhooks/{id}/toggle"),
            &[("enabled", "yes")],
        )
        .await;
    assert_eq!(location(&on), "/p/WEB/settings/webhooks?done=on");

    // Editing changes the fields; a refusal keeps what was typed.
    let saved = server
        .post(
            &format!("/p/WEB/settings/webhooks/{id}/save"),
            &[
                ("name", "releases"),
                ("url", "https://hooks.example.com/b"),
                ("kinds", "issue.*"),
                ("request_id", "form-save-0001"),
            ],
        )
        .await;
    assert_eq!(saved.status, 303);
    assert_eq!(
        location(&saved),
        format!("/p/WEB/settings/webhooks?hook={id}&done=saved")
    );
    let listed = server.page("/p/WEB/settings/webhooks").await;
    assert!(listed.body.contains("releases"));
    assert!(listed.body.contains("https://hooks.example.com/b"));
    let refused = server
        .post(
            &format!("/p/WEB/settings/webhooks/{id}/save"),
            &[
                ("name", "releases"),
                ("url", "ftp://nope.example.com/x"),
                ("kinds", "issue.*"),
            ],
        )
        .await;
    assert_eq!(refused.status, 422);
    assert!(refused.body.contains("ftp://nope.example.com/x"));
    assert!(refused.body.contains("role=\"alert\""));
    server.shutdown().await;
}

#[tokio::test]
async fn the_log_shows_every_try_and_a_finished_delivery_can_be_sent_again() {
    let server = world().await;
    let made = server
        .post(
            "/p/WEB/settings/webhooks/new",
            &new_hook("log", "https://hooks.example.com/a", "form-create-0002"),
        )
        .await;
    assert_eq!(made.status, 200);
    let id = server.count("SELECT id FROM webhook LIMIT 1").await;
    let empty = server
        .page(&format!("/p/WEB/settings/webhooks?hook={id}"))
        .await;
    assert!(empty.body.contains("Deliveries"));
    assert!(empty.body.contains("Nothing has been sent yet."));

    // Ping queues a delivery, which waits until it is tried.
    let ping = server
        .post(
            &format!("/p/WEB/settings/webhooks/{id}/ping"),
            &[("request_id", "form-ping-0001")],
        )
        .await;
    assert_eq!(ping.status, 303);
    assert_eq!(
        location(&ping),
        format!("/p/WEB/settings/webhooks?hook={id}&done=ping")
    );
    server
        .post(
            &format!("/p/WEB/settings/webhooks/{id}/ping"),
            &[("request_id", "form-ping-0001")],
        )
        .await;
    assert_eq!(
        server.count("SELECT COUNT(*) FROM webhook_delivery").await,
        1
    );
    let waiting = server.page(location(&ping)).await;
    assert!(waiting.body.contains("A test delivery was queued."));
    assert!(waiting.body.contains("webhook.ping"));
    assert!(waiting.body.contains("data-state=\"pending\""));
    assert!(waiting.body.contains("Not tried yet."));
    assert!(waiting.body.contains("data-refresh=\"2000\""));
    assert!(
        !waiting.body.contains("Redeliver"),
        "a delivery that is still waiting is not sent again by hand"
    );

    // A failed try shows its status, the start of the answer and the error.
    let delivery = server
        .count("SELECT id FROM webhook_delivery LIMIT 1")
        .await;
    server
        .settle(
            delivery,
            Some(500),
            TryOutcome::Failed,
            "the receiver answered 500",
        )
        .await;
    let failed = server
        .page(&format!("/p/WEB/settings/webhooks?hook={id}"))
        .await;
    assert!(failed.body.contains("data-state=\"failed\""));
    assert!(failed.body.contains("data-outcome=\"failed\""));
    assert!(failed.body.contains("HTTP 500"));
    assert!(
        failed
            .body
            .contains("Last try failed: the receiver answered 500")
    );
    assert!(!failed.body.contains("<table"), "a table scrolls sideways");
    assert!(!failed.body.contains("data-refresh"), "nothing is waiting");
    assert!(failed.body.contains("12 ms"));
    assert!(failed.body.contains("the receiver answered 500"));
    assert!(
        failed.body.contains("&lt;i&gt;upstream said no&lt;/i&gt;"),
        "an answer is only ever text"
    );
    assert!(!failed.body.contains("<i>upstream"));
    assert!(failed.body.contains("Redeliver"));
    assert!(failed.body.contains(&format!(
        "action=\"/p/WEB/settings/webhooks/{id}/deliveries/{delivery}/redeliver\""
    )));

    // Redeliver: the same delivery waits again; a repeat of the form changes nothing.
    let path = format!("/p/WEB/settings/webhooks/{id}/deliveries/{delivery}/redeliver");
    let again = server
        .post(&path, &[("request_id", "form-redeliver-0001")])
        .await;
    assert_eq!(again.status, 303);
    assert_eq!(
        location(&again),
        format!("/p/WEB/settings/webhooks?hook={id}&done=redelivery")
    );
    let repeat = server
        .post(&path, &[("request_id", "form-redeliver-0001")])
        .await;
    assert_eq!(repeat.status, 303);
    assert_eq!(
        server
            .count("SELECT COUNT(*) FROM webhook_delivery WHERE state = 'pending'")
            .await,
        1
    );
    // Sent again while it waits: refused with the reason, the page stays.
    let busy = server
        .post(&path, &[("request_id", "form-redeliver-0002")])
        .await;
    assert_eq!(busy.status, 409, "{}", busy.body);
    assert!(busy.body.contains("still waiting"));

    // The second try succeeds: two tries in the log, delivered.
    server.settle(delivery, Some(200), TryOutcome::Ok, "").await;
    let done = server
        .page(&format!("/p/WEB/settings/webhooks?hook={id}"))
        .await;
    assert!(done.body.contains("data-state=\"delivered\""));
    assert!(done.body.contains("2 tries"));
    assert!(done.body.contains("HTTP 200"));
    assert!(done.body.contains("HTTP 500"));

    // A try the policy refused says so, with the reason outside the fold.
    server
        .post(
            &format!("/p/WEB/settings/webhooks/{id}/ping"),
            &[("request_id", "form-ping-0002")],
        )
        .await;
    let second = server.count("SELECT MAX(id) FROM webhook_delivery").await;
    server
        .settle(
            second,
            None,
            TryOutcome::Refused,
            "127.0.0.1 is a loopback address",
        )
        .await;
    let refused = server
        .page(&format!("/p/WEB/settings/webhooks?hook={id}"))
        .await;
    assert!(
        refused
            .body
            .contains("data-variant=\"destructive\">refused<")
    );
    assert!(
        refused
            .body
            .contains("Refused, nothing was sent: 127.0.0.1 is a loopback address")
    );

    // A local address is refused when saved, with the reason.
    let local = server
        .post(
            &format!("/p/WEB/settings/webhooks/{id}/save"),
            &[
                ("name", "log"),
                ("url", "http://localhost:9999/x"),
                ("kinds", "issue.*"),
            ],
        )
        .await;
    assert_eq!(local.status, 422);
    assert!(local.body.contains("can never be delivered to"));
    assert!(local.body.contains("id=\"hook-url-error\""));

    // A webhook the server switched off says why.
    server
        .store
        .write(move |tx| {
            Ok(tx.execute(
                "UPDATE webhook SET enabled = 0, disabled_reason = 'too many failed deliveries' WHERE id = ?1",
                [id],
            )?)
        })
        .await
        .unwrap();
    let off = server.page("/p/WEB/settings/webhooks").await;
    assert!(off.body.contains("Switched off by the server"));
    assert!(off.body.contains("too many failed deliveries"));
    assert!(
        server
            .page(&format!("/p/WEB/settings/webhooks?hook={}", id + 99))
            .await
            .status
            == 404
    );
    server.shutdown().await;
}

#[tokio::test]
async fn a_new_secret_is_shown_once_and_a_used_webhook_says_which_workflows_use_it() {
    let server = world().await;
    let made = server
        .post(
            "/p/WEB/settings/webhooks/new",
            &new_hook("ci", "https://hooks.example.com/a", "form-create-0009"),
        )
        .await;
    assert_eq!(made.status, 200);
    let id = server.count("SELECT id FROM webhook LIMIT 1").await;
    let rotate = format!("/p/WEB/settings/webhooks/{id}/rotate");
    let first = server
        .post(&rotate, &[("request_id", "form-rotate-0001")])
        .await;
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(first.header("cache-control"), Some("no-store"));
    assert!(first.body.contains("has a new signing secret"));
    assert!(first.body.contains("whsec_"));
    let again = server
        .post(&rotate, &[("request_id", "form-rotate-0001")])
        .await;
    let one = format!("/p/WEB/settings/webhooks?hook={id}");
    assert_eq!(location(&again), format!("{one}&done=repeated"));
    assert_eq!(
        server
            .count("SELECT COUNT(*) FROM event WHERE kind = 'webhook.secret_rotated'")
            .await,
        1
    );

    let unused = server.page(&one).await;
    assert!(unused.body.contains("No workflow sends to it."));
    assert!(!unused.body.contains("These workflows send to it"));
    let (status, saved) = server
        .api(
            "POST",
            "/projects/WEB/workflows",
            json!({"definition": {"name": "tell them", "nodes": [], "links": [{
                "key": "tell", "on": "issue.created",
                "action": {"kind": "send_webhook", "webhook": "CI"},
            }]}}),
        )
        .await;
    assert_eq!(status, 201, "{saved}");
    let used = server.page(&one).await;
    assert!(used.body.contains("href=\"/p/WEB/workflows/tell%20them\""));
    // The question before deleting names the workflow.
    assert!(
        used.body
            .contains("These workflows send to it and will fail to: tell them")
    );

    // Deleting it unasked is refused and names the workflow.
    let path = format!("/projects/WEB/webhooks/{id}");
    let (status, refused) = server.api("DELETE", &path, Value::Null).await;
    assert_eq!(status, 409, "{refused}");
    assert!(refused.to_string().contains("tell them"), "{refused}");
    assert_eq!(server.count("SELECT COUNT(*) FROM webhook").await, 1);
    let (status, _) = server
        .api("DELETE", &format!("{path}?force=true"), Value::Null)
        .await;
    assert_eq!(status, 204);
    assert_eq!(server.count("SELECT COUNT(*) FROM webhook").await, 0);
    server.shutdown().await;
}

#[tokio::test]
async fn members_read_and_agents_and_other_sites_are_refused() {
    let server = world().await;
    let made = server
        .post(
            "/p/WEB/settings/webhooks/new",
            &new_hook("guarded", "https://hooks.example.com/a", "form-create-0003"),
        )
        .await;
    assert_eq!(made.status, 200);
    let id = server.count("SELECT id FROM webhook LIMIT 1").await;
    let hash = format!("{:x}", Sha256::digest(MEMBER_KEY.as_bytes()));
    server
        .store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (7, 'member', 'human', 'member')",
                [],
            )?;
            tx.execute(
                "INSERT INTO api_key (user_id, name, prefix, key_hash, scope, created)
                 VALUES (7, 'tests', 'aur_webh', ?1, 'write', 1)",
                [hash],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // No Origin header, or another site's: refused, nothing changes.
    let fields = new_hook("x", "https://hooks.example.com/x", "form-create-0004");
    let bare = send(
        server.addr,
        "POST",
        "/p/WEB/settings/webhooks/new",
        &[
            ("Cookie", &server.cookie),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        &encode(&fields),
    )
    .await;
    assert_eq!(bare.status, 403);
    let foreign = send(
        server.addr,
        "POST",
        &format!("/p/WEB/settings/webhooks/{id}/toggle"),
        &[
            ("Cookie", &server.cookie),
            ("Origin", "http://evil.example"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        &encode(&[("enabled", "no")]),
    )
    .await;
    assert_eq!(foreign.status, 403);
    assert_eq!(server.count("SELECT COUNT(*) FROM webhook").await, 1);
    assert_eq!(
        server
            .count("SELECT COUNT(*) FROM webhook WHERE enabled = 1")
            .await,
        1
    );
    // Not signed in: the page sends you to sign in.
    let anonymous = send(server.addr, "GET", "/p/WEB/settings/webhooks", &[], "").await;
    assert!(
        anonymous.status == 303 || anonymous.status == 401,
        "{}",
        anonymous.status
    );

    // A member sees the page and the log, without the forms and buttons.
    let bearer = format!("Bearer {MEMBER_KEY}");
    let member = send(
        server.addr,
        "GET",
        &format!("/p/WEB/settings/webhooks?hook={id}"),
        &[("Authorization", &bearer)],
        "",
    )
    .await;
    assert_eq!(member.status, 200, "{}", member.body);
    assert!(member.body.contains("guarded"));
    assert!(
        member
            .body
            .contains("Only the owner can create or change webhooks.")
    );
    assert!(!member.body.contains("name=\"url\""));
    assert!(!member.body.contains("/toggle"));
    assert!(!member.body.contains("/ping"));
    let changed = send(
        server.addr,
        "POST",
        &format!("/p/WEB/settings/webhooks/{id}/toggle"),
        &[
            ("Authorization", &bearer),
            ORIGIN,
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        &encode(&[("enabled", "no")]),
    )
    .await;
    assert!(
        changed.status == 403 || changed.status == 401,
        "{}",
        changed.status
    );
    assert_eq!(
        server
            .count("SELECT COUNT(*) FROM webhook WHERE enabled = 1")
            .await,
        1
    );

    // A registered agent's key is not for the pages.
    let (status, agent) = server
        .api(
            "POST",
            "/agents",
            json!({"name": "bot", "command": "x", "projects": ["WEB"], "create_key": true}),
        )
        .await;
    assert_eq!(status, 201, "{agent}");
    let key = agent["key"].as_str().unwrap();
    let bearer = format!("Bearer {key}");
    let agent_page = send(
        server.addr,
        "GET",
        "/p/WEB/settings/webhooks",
        &[("Authorization", &bearer)],
        "",
    )
    .await;
    assert_eq!(agent_page.status, 403);
    let agent_form = send(
        server.addr,
        "POST",
        &format!("/p/WEB/settings/webhooks/{id}/ping"),
        &[
            ("Authorization", &bearer),
            ORIGIN,
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        "",
    )
    .await;
    assert!(
        agent_form.status == 403 || agent_form.status == 401,
        "{}",
        agent_form.status
    );
    assert_eq!(
        server.count("SELECT COUNT(*) FROM webhook_delivery").await,
        0
    );
    server.shutdown().await;
}
