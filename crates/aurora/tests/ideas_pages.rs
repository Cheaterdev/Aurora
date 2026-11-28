//! The ideas pages: the list and one idea, their forms, what an assistant
//! added, escaping of typed text, and refusals.

use std::net::SocketAddr;
use std::time::Duration;

use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const PASSWORD: &str = "Correct-Horse-Battery-9";
const FORM: (&str, &str) = ("Content-Type", "application/x-www-form-urlencoded");
const HOSTILE: &str = "<script>alert(\"x\")</script>";
const ESCAPED: &str = "&lt;script&gt;alert(&quot;x&quot;)&lt;/script&gt;";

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
    /// A running server with its owner signed in and the project WEB.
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
            &[FORM],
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
        let server = Server {
            addr,
            store,
            cookie,
            stop: Some(stop),
            task: Some(task),
            _dir: dir,
        };
        server
            .api("/projects", json!({"key": "WEB", "name": "Website"}))
            .await;
        server
    }

    /// A successful POST to the API as the owner.
    async fn api(&self, path: &str, body: Value) -> Value {
        let resp = send(
            self.addr,
            "POST",
            &format!("/api/v1{path}"),
            &[
                ("Cookie", &self.cookie),
                ("X-Requested-With", "aurora"),
                ("Content-Type", "application/json"),
            ],
            &body.to_string(),
        )
        .await;
        assert!(matches!(resp.status, 200 | 201), "{}", resp.body);
        serde_json::from_str(&resp.body).unwrap()
    }

    async fn page(&self, path: &str) -> Resp {
        send(self.addr, "GET", path, &[("Cookie", &self.cookie)], "").await
    }

    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> Resp {
        let headers = [
            ("Cookie", self.cookie.as_str()),
            ("Origin", "http://localhost"),
            FORM,
        ];
        send(self.addr, "POST", path, &headers, &encode(fields)).await
    }

    /// A form that must be accepted; the answer leads back to a page.
    async fn done(&self, path: &str, fields: &[(&str, &str)]) -> String {
        let resp = self.post(path, fields).await;
        assert_eq!(resp.status, 303, "{path}: {}", resp.body);
        resp.header("location").unwrap().to_string()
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

/// Where `first` and `second` start in `page`, which must hold both.
fn order(page: &str, first: &str, second: &str) -> bool {
    page.find(first).expect(first) < page.find(second).expect(second)
}

#[tokio::test]
async fn ideas_are_created_and_listed_with_stage_next_actor_and_progress() {
    let server = Server::start().await;
    let empty = server.page("/p/WEB/ideas").await;
    assert_eq!(empty.status, 200);
    assert!(empty.body.contains("No ideas yet"));
    assert!(empty.body.contains("href=\"/p/WEB/ideas\""));
    assert!(empty.body.contains("name=\"viewport\""));
    assert_eq!(server.page("/p/NOPE/ideas").await.status, 404);
    assert_eq!(server.page("/p/WEB/ideas/1").await.status, 404);

    // Sending the same form twice makes one idea and leads to it both times.
    let new = [
        ("title", HOSTILE),
        ("body", HOSTILE),
        ("request_id", "form-new-1"),
    ];
    for _ in 0..2 {
        let to = server.done("/p/WEB/ideas", &new).await;
        assert_eq!(to, "/p/WEB/ideas/1?done=created");
    }
    assert_eq!(server.count("SELECT COUNT(*) FROM idea").await, 1);

    // A refused form keeps what was typed and says why.
    let blank = server
        .post("/p/WEB/ideas", &[("title", " "), ("body", "kept words")])
        .await;
    assert_eq!(blank.status, 422);
    assert!(blank.body.contains("idea title must be"));
    assert!(blank.body.contains("kept words"));

    for path in ["/p/WEB/ideas", "/p/WEB/ideas/1"] {
        let page = server.page(path).await;
        assert_eq!(page.status, 200);
        assert!(page.body.contains(ESCAPED), "{path}");
        assert!(!page.body.contains("<script>"), "{path}");
        assert!(page.body.contains("Draft"), "{path}");
        assert!(page.body.contains("keep shaping the idea"), "{path}");
        assert!(page.body.contains("Not planned yet"), "{path}");
    }

    // Another site cannot send the form.
    let foreign = send(
        server.addr,
        "POST",
        "/p/WEB/ideas",
        &[
            ("Cookie", &server.cookie),
            ("Origin", "http://elsewhere.example"),
            FORM,
        ],
        &encode(&new),
    )
    .await;
    assert_eq!(foreign.status, 403);
    let signed_out = send(server.addr, "GET", "/p/WEB/ideas", &[], "").await;
    assert_eq!(signed_out.status, 303);

    // Once planned, progress counts the covered requirements, not questions.
    for (text, kind, status) in [
        ("first", "must", "covered"),
        ("second", "should", "open"),
        ("third", "question", "open"),
    ] {
        server
            .api(
                "/projects/WEB/ideas/1/requirements",
                json!({"text": text, "kind": kind, "status": status}),
            )
            .await;
    }
    server
        .store
        .write(|tx| {
            tx.execute("UPDATE idea SET stage = 'in_delivery'", [])?;
            Ok(())
        })
        .await
        .unwrap();
    let list = server.page("/p/WEB/ideas").await.body;
    assert!(list.contains("1 of 2 requirements covered"), "{list}");
    assert!(list.contains("Open questions: 1"));
    assert!(list.contains("finish the tasks"));
    let idea = server.page("/p/WEB/ideas/1").await.body;
    assert_eq!(idea.matches("Covering tasks: none linked.").count(), 2);
    server.shutdown().await;
}

#[tokio::test]
async fn the_idea_page_edits_requirements_and_links() {
    let server = Server::start().await;
    for title in ["Offline mode", "Sync"] {
        server
            .done("/p/WEB/ideas", &[("title", title), ("body", "")])
            .await;
    }
    let at = "/p/WEB/ideas/1";
    let edit = [
        ("title", "Offline work"),
        ("body", "**On** a train\r\nand on"),
    ];
    server.done(&format!("{at}/save"), &edit).await;

    let add = format!("{at}/requirements");
    server
        .done(&add, &[("text", "Keeps changes"), ("kind", "must")])
        .await;
    server
        .done(&add, &[("text", "Which devices?"), ("kind", "question")])
        .await;
    let page = server.page(at).await.body;
    assert!(page.contains("Offline work"));
    assert!(page.contains("<strong>On</strong>"));
    assert!(page.contains("Open questions (1)"));
    assert!(order(&page, "id=\"req-1\"", "id=\"req-2\""));
    assert!(!page.contains("Covering tasks"));

    server
        .done(&format!("{add}/2/move"), &[("direction", "up")])
        .await;
    server
        .done(&format!("{add}/2/status"), &[("status", "answered")])
        .await;
    let changed = [("text", HOSTILE), ("kind", "should"), ("status", "open")];
    let to = server.done(&format!("{add}/1/save"), &changed).await;
    assert_eq!(to, "/p/WEB/ideas/1?done=requirement#req-1");
    let page = server.page(at).await.body;
    assert!(order(&page, "id=\"req-2\"", "id=\"req-1\""));
    assert!(page.contains("Open questions (0)"));
    assert!(page.contains("data-kind=\"should\""));
    assert!(page.contains(ESCAPED));
    assert!(!page.contains("<script>"));

    let blank = [("text", "  "), ("kind", "must")];
    let refused = server.post(&add, &blank).await;
    assert_eq!(refused.status, 422);
    assert!(refused.body.contains("requirement text must be"));
    server.done(&format!("{add}/1/remove"), &[]).await;
    assert_eq!(
        server.count("SELECT COUNT(*) FROM idea_requirement").await,
        1
    );

    let links = format!("{at}/links");
    let depends = [("kind", "depends_on"), ("to", "2")];
    server.done(&links, &depends).await;
    assert!(server.page(at).await.body.contains("Depends on"));
    let other = server.page("/p/WEB/ideas/2").await.body;
    assert!(other.contains("Is needed by"));
    assert!(other.contains("#1 Offline work"));
    let cycle = server
        .post(
            "/p/WEB/ideas/2/links",
            &[("kind", "depends_on"), ("to", "1")],
        )
        .await;
    assert_eq!(cycle.status, 409);
    assert!(cycle.body.contains("would close a cycle"));
    server.done(&format!("{links}/1/remove"), &[]).await;
    assert!(server.page(at).await.body.contains("No links yet"));
    server.shutdown().await;
}

#[tokio::test]
async fn an_assistants_additions_show_their_author() {
    let server = Server::start().await;
    server
        .done("/p/WEB/ideas", &[("title", "Search"), ("body", "")])
        .await;
    let user = server.api("/users", json!({"name": "helper-bot"})).await;
    let key = server
        .api(
            "/keys",
            json!({"name": "bot", "scope": "write", "user_id": user["id"]}),
        )
        .await;
    let bearer = format!("Bearer {}", key["key"].as_str().unwrap());
    let added = send(
        server.addr,
        "POST",
        "/api/v1/projects/WEB/ideas/1/requirements",
        &[
            ("Authorization", &bearer),
            ("Content-Type", "application/json"),
        ],
        &json!({"text": "Finds typos", "kind": "should"}).to_string(),
    )
    .await;
    assert_eq!(added.status, 201, "{}", added.body);
    let page = server.page("/p/WEB/ideas/1").await.body;
    assert!(page.contains("by helper-bot"), "{page}");
    assert_eq!(page.matches("chip-assistant").count(), 1);
    assert!(page.contains("by owner"));
    server.shutdown().await;
}
