//! The workflow pages: checking and saving a definition from its text and from
//! its fields, the messages of a broken one, the switch, the pause, the import
//! of a template, escaping, and that a form from another site is refused.

use std::net::SocketAddr;

use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const PASSWORD: &str = "Correct-Horse-Battery-9";

struct Resp {
    status: u16,
    head: String,
    body: String,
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
    let status = head.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap();
    Resp {
        status,
        head: head.to_string(),
        body: body.to_string(),
    }
}

fn encode(fields: &[(&str, &str)]) -> String {
    let enc = |text: &str| -> String {
        text.bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' {
                    char::from(b).to_string()
                } else {
                    format!("%{b:02X}")
                }
            })
            .collect()
    };
    fields
        .iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

struct Server {
    addr: SocketAddr,
    cookie: String,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<anyhow::Result<()>>>,
    _dir: tempfile::TempDir,
}

impl Server {
    /// A signed-in owner, the projects WEB and OTH and an agent in both.
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(aurora::serve(
            listener,
            store,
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
            .head
            .lines()
            .find_map(|l| l.strip_prefix("set-cookie: "))
            .and_then(|c| c.split(';').next())
            .unwrap()
            .to_string();
        let server = Server {
            addr,
            cookie,
            stop: Some(stop),
            task: Some(task),
            _dir: dir,
        };
        for key in ["WEB", "OTH"] {
            server
                .api("POST", "/projects", json!({"key": key, "name": key}))
                .await;
        }
        let agent = json!({"name": "bot", "command": "x", "projects": ["WEB", "OTH"],
                           "on_assign": false, "on_mention": false});
        let (status, body) = server.api("POST", "/agents", agent).await;
        assert_eq!(status, 201, "{body}");
        server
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

    async fn post_from(&self, origin: &str, path: &str, fields: &[(&str, &str)]) -> Resp {
        send(
            self.addr,
            "POST",
            path,
            &[
                ("Cookie", &self.cookie),
                ("Origin", origin),
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            &encode(fields),
        )
        .await
    }

    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> Resp {
        self.post_from("http://localhost", path, fields).await
    }

    async fn shutdown(mut self) {
        let _ = self.stop.take().unwrap().send(());
        self.task.take().unwrap().await.unwrap().unwrap();
    }
}

fn definition(agent: &str) -> Value {
    json!({
        "name": "build",
        "budget": { "max_runs_per_day": 5 },
        "nodes": [{ "key": "a", "role": "Builder", "agent": agent }],
        "links": [{ "key": "start", "on": "issue.created",
                    "action": { "kind": "start_node" }, "to": "a" }]
    })
}

#[tokio::test]
async fn a_definition_is_checked_and_saved_from_its_text_and_its_fields() {
    let server = Server::start().await;
    let list = server.page("/p/WEB/workflows").await;
    assert_eq!(list.status, 200);
    assert!(list.body.contains("No workflows yet."));

    // A broken definition: every problem at once, and nothing is saved.
    let mut broken = definition("nobody");
    broken["links"][0]["on"] = json!("issue.exploded");
    let text = broken.to_string();
    let refused = server
        .post("/p/WEB/workflow-new", &[("text", &text), ("op", "save")])
        .await;
    assert_eq!(refused.status, 422);
    for path in ["nodes[0].agent", "links[0].on"] {
        assert!(refused.body.contains(path), "{path}: {}", refused.body);
    }
    let (_, none) = server
        .api("GET", "/projects/WEB/workflows", Value::Null)
        .await;
    assert_eq!(none, json!([]));

    let garbled = server
        .post("/p/WEB/workflow-new", &[("text", "{ not"), ("op", "save")])
        .await;
    assert_eq!(garbled.status, 422);
    assert!(garbled.body.contains("The text is not a definition"));
    assert!(garbled.body.contains("{ not"));

    let text = definition("bot").to_string();
    // Checking saves nothing.
    let checked = server
        .post("/p/WEB/workflow-new", &[("text", &text), ("op", "check")])
        .await;
    assert_eq!(checked.status, 200);
    assert!(checked.body.contains("The definition is valid."));
    let (_, none) = server
        .api("GET", "/projects/WEB/workflows", Value::Null)
        .await;
    assert_eq!(none, json!([]));

    let fields = [
        ("text", text.as_str()),
        ("op", "save"),
        ("request_id", "form-create"),
    ];
    for _ in 0..2 {
        let saved = server.post("/p/WEB/workflow-new", &fields).await;
        assert_eq!(saved.status, 303, "{}", saved.body);
    }

    // A changed field is written into the definition.
    let edit = [
        ("base", text.as_str()),
        ("text", text.as_str()),
        ("version", "1"),
        ("nodes.0.rights", "read, comment"),
        ("links.0.settle_seconds", "0"),
        ("op", "save"),
    ];
    let saved = server.post("/p/WEB/workflows/build", &edit).await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let (_, now) = server
        .api("GET", "/projects/WEB/workflows/build", Value::Null)
        .await;
    assert_eq!(now["version"], 2);
    assert_eq!(
        now["definition"]["nodes"][0]["rights"],
        json!(["read", "comment"])
    );
    assert_eq!(now["definition"]["links"][0]["settle_seconds"], 0);

    // The same edit again started from an old version.
    let stale = server.post("/p/WEB/workflows/build", &edit[..4]).await;
    assert_eq!(stale.status, 200, "only a check");
    let mut stale = edit.to_vec();
    stale[3] = ("nodes.0.role", "Other");
    let stale = server.post("/p/WEB/workflows/build", &stale).await;
    assert_eq!(stale.status, 409, "{}", stale.body);

    // Both views changed: neither is dropped silently.
    let other = definition("bot").to_string().replace("Builder", "Maker");
    let both = server
        .post(
            "/p/WEB/workflows/build",
            &[
                ("base", &text),
                ("text", &other),
                ("nodes.0.role", "Third"),
                ("op", "save"),
            ],
        )
        .await;
    assert_eq!(both.status, 422);
    assert!(both.body.contains("Both the text and the fields"));

    let editor = server.page("/p/WEB/workflows/build").await;
    for part in [
        "<svg",
        "name=\"nodes.0.agent\"",
        "name=\"links.0.condition\"",
        "/api/v1/projects/WEB/workflows/build/template",
        "role=\"switch\"",
    ] {
        assert!(editor.body.contains(part), "{part}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn the_switch_the_pause_and_the_import_work_from_the_pages() {
    let server = Server::start().await;
    let (status, body) = server
        .api(
            "POST",
            "/projects/WEB/workflows",
            json!({"definition": definition("bot")}),
        )
        .await;
    assert_eq!(status, 201, "{body}");

    let toggle = "/p/WEB/workflows/build/toggle";
    let foreign = server
        .post_from("http://elsewhere.example", toggle, &[("enabled", "yes")])
        .await;
    assert_eq!(foreign.status, 403);
    let on = server.post(toggle, &[("enabled", "yes")]).await;
    assert_eq!(on.status, 303, "{}", on.body);
    let (status, _) = server
        .api(
            "POST",
            "/projects/WEB/workflows/build/pause",
            json!({"reason": "<b>hold on</b>"}),
        )
        .await;
    assert_eq!(status, 200);
    let page = server.page("/p/WEB/workflows/build").await;
    assert!(page.body.contains("aria-checked=\"true\""));
    assert!(page.body.contains("Paused"));
    assert!(page.body.contains("&lt;b&gt;hold on&lt;/b&gt;"));
    assert!(!page.body.contains("<b>hold on</b>"));

    let mut hostile = definition("bot");
    hostile["nodes"][0]["message"] = json!("</textarea><script>alert(1)</script>");
    hostile["nodes"][0]["key"] = json!("<img src=x>");
    let text = hostile.to_string();
    let checked = server
        .post("/p/WEB/workflow-new", &[("text", &text), ("op", "check")])
        .await;
    assert!(!checked.body.contains("<script>alert"), "{}", checked.body);
    assert!(!checked.body.contains("<img src=x>"));

    let import = "/p/OTH/workflow-import";
    let (_, template) = server
        .api("GET", "/projects/WEB/workflows/build/template", Value::Null)
        .await;
    let template = template.to_string();
    // The export link of the page: a plain download with the session.
    let download = server
        .page("/api/v1/projects/WEB/workflows/build/template")
        .await;
    assert_eq!(download.status, 200, "{}", download.body);
    let unmapped = server.post(import, &[("template", &template)]).await;
    assert_eq!(unmapped.status, 422, "{}", unmapped.body);
    assert!(unmapped.body.contains("Builder"));
    let done = server
        .post(
            import,
            &[("template", &template), ("roles", "Builder = bot\r\n")],
        )
        .await;
    assert_eq!(done.status, 303, "{}", done.body);
    let (_, copy) = server
        .api("GET", "/projects/OTH/workflows/build", Value::Null)
        .await;
    assert_eq!(copy["enabled"], false);

    let roles = [
        "Planner",
        "Splitter",
        "Dispatcher",
        "Builder",
        "Validator",
        "Tester",
    ]
    .map(|role| format!("{role} = bot"))
    .join("\n");
    let starter = server
        .post(import, &[("template", "starter"), ("roles", &roles)])
        .await;
    assert_eq!(starter.status, 303, "{}", starter.body);
    server.shutdown().await;
}
