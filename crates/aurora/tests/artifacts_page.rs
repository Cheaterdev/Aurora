//! The Artifacts tab of a task: list, history, the viewer for each kind of
//! file, the empty state, escaping of hostile names and text, and no inline
//! script or style.

use std::net::SocketAddr;

use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const PASSWORD: &str = "Correct-Horse-Battery-9";

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_str(self.body.trim()).unwrap_or(Value::Null)
    }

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
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let raw = String::from_utf8_lossy(&raw).to_string();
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

struct Server {
    addr: SocketAddr,
    cookie: String,
    owner: String,
    stop: Option<oneshot::Sender<()>>,
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl Server {
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(aurora::serve(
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
            .and_then(|v| v.split(';').next())
            .unwrap()
            .to_string();
        let mut server = Server {
            addr,
            cookie,
            owner: String::new(),
            stop: Some(stop),
            _dir: dir,
        };
        let resp = send(
            addr,
            "POST",
            "/api/v1/keys",
            &[
                ("Cookie", &server.cookie),
                ("X-Requested-With", "aurora"),
                ("Content-Type", "application/json"),
            ],
            &json!({"name": "owner key"}).to_string(),
        )
        .await;
        assert_eq!(resp.status, 201, "{}", resp.body);
        server.owner = resp.json()["key"].as_str().unwrap().to_string();
        server
    }

    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let auth = format!("Bearer {}", self.owner);
        let resp = send(
            self.addr,
            method,
            path,
            &[
                ("Authorization", &auth),
                ("Content-Type", "application/json"),
            ],
            &body.to_string(),
        )
        .await;
        assert!(
            (200..300).contains(&resp.status),
            "{method} {path}: {} {}",
            resp.status,
            resp.body
        );
        resp.json()
    }
}

impl Server {
    async fn upload(&self, path: &str, media: &str, body: &str) -> Value {
        let auth = format!("Bearer {}", self.owner);
        let resp = send(
            self.addr,
            "POST",
            path,
            &[("Authorization", &auth), ("Content-Type", media)],
            body,
        )
        .await;
        assert_eq!(resp.status, 201, "{path}: {}", resp.body);
        resp.json()
    }

    async fn page(&self, path: &str) -> String {
        let resp = send(self.addr, "GET", path, &[("Cookie", &self.cookie)], "").await;
        assert_eq!(resp.status, 200, "{path}: {}", resp.body);
        resp.body
    }
}

async fn world() -> Server {
    let server = Server::start().await;
    server
        .ok(
            "POST",
            "/api/v1/projects",
            json!({"key": "AA", "name": "Alpha"}),
        )
        .await;
    server
        .ok(
            "POST",
            "/api/v1/projects/AA/issue-types",
            json!({"name": "Task"}),
        )
        .await;
    server
        .ok(
            "POST",
            "/api/v1/projects/AA/issues",
            json!({"title": "One"}),
        )
        .await;
    server
}

const UP: &str = "/api/v1/projects/AA/issues/1/artifacts";

#[tokio::test]
async fn empty_state_and_count() {
    let s = world().await;
    let page = s.page("/p/AA/1/artifacts").await;
    assert!(page.contains("No artifacts yet"), "{page}");
    assert!(page.contains("Artifacts"));
    assert!(page.contains("(0)"));
    let task = s.page("/p/AA/1").await;
    assert!(task.contains("/p/AA/1/artifacts"), "{task}");
}

#[tokio::test]
async fn list_history_and_viewers() {
    let s = world().await;
    let note = s
        .upload(
            &format!("{UP}?name=notes.txt"),
            "text/plain",
            "line one
line two",
        )
        .await;
    let note_id = note["id"].as_i64().unwrap();
    s.upload(
        &format!("/api/v1/projects/AA/artifacts/{note_id}/revisions"),
        "text/plain",
        "second text",
    )
    .await;
    s.upload(
        &format!("{UP}?name=shot.png"),
        "image/png",
        "not really a png",
    )
    .await;
    s.upload(&format!("{UP}?name=build.zip"), "application/zip", "PKzip")
        .await;
    s.upload(
        &format!("{UP}?name=plan.md"),
        "text/markdown",
        "# Heading

**bold**",
    )
    .await;

    let list = s.page("/p/AA/1/artifacts").await;
    assert!(list.contains("(4)"), "{list}");
    for name in ["notes.txt", "shot.png", "build.zip", "plan.md"] {
        assert!(list.contains(name), "{name}");
    }
    assert!(list.contains("revision 2 of 2"), "{list}");

    // the first artifact: text, newest revision, history with both and downloads
    let text = s
        .page(&format!("/p/AA/1/artifacts?artifact={note_id}"))
        .await;
    assert!(text.contains("second text"), "{text}");
    assert!(text.contains("History of notes.txt"));
    assert!(text.contains(&format!(
        "/api/v1/projects/AA/artifacts/{note_id}/revisions/1/content"
    )));
    assert!(text.contains(&format!(
        "/api/v1/projects/AA/artifacts/{note_id}/revisions/2/content"
    )));
    let old = s
        .page(&format!("/p/AA/1/artifacts?artifact={note_id}&revision=1"))
        .await;
    assert!(
        old.contains("line one") && !old.contains("second text</pre>"),
        "{old}"
    );

    // image: loaded from the file route, fit and actual size
    let image_id = note_id + 1;
    let image = s
        .page(&format!("/p/AA/1/artifacts?artifact={image_id}"))
        .await;
    assert!(image.contains("artifact-image"), "{image}");
    assert!(image.contains(&format!(
        "<img src=\"/api/v1/projects/AA/artifacts/{image_id}/revisions/1/content\""
    )));
    assert!(image.contains("data-size=\"fit\""));
    let actual = s
        .page(&format!(
            "/p/AA/1/artifacts?artifact={image_id}&size=actual"
        ))
        .await;
    assert!(actual.contains("data-size=\"actual\""));

    // other file: facts and download, no viewer
    let other = s
        .page(&format!("/p/AA/1/artifacts?artifact={}", image_id + 1))
        .await;
    assert!(
        other.contains("SHA-256") && other.contains("application/zip"),
        "{other}"
    );
    assert!(!other.contains("artifact-image") && !other.contains("artifact-text"));
    assert!(other.contains("Download"));

    // markdown through the safe renderer
    let md = s
        .page(&format!("/p/AA/1/artifacts?artifact={}", image_id + 2))
        .await;
    assert!(md.contains("<strong>bold</strong>"), "{md}");
}

#[tokio::test]
async fn hostile_names_and_text_are_escaped_and_nothing_is_inline() {
    let s = world().await;
    let name = "%3Cscript%3Ealert(1)%3C%2Fscript%3E.txt";
    s.upload(
        &format!("{UP}?name={name}"),
        "text/plain",
        "<script>alert(2)</script><img src=x onerror=alert(3)>",
    )
    .await;
    let md = s
        .upload(
            &format!("{UP}?name=r.md"),
            "text/markdown",
            "<script>alert(4)</script>",
        )
        .await;
    for path in [
        "/p/AA/1/artifacts".to_string(),
        format!("/p/AA/1/artifacts?artifact={}", md["id"]),
    ] {
        let page = s.page(&path).await;
        assert!(!page.contains("<script>alert"), "{page}");
        assert!(!page.contains("<img src=x"), "{page}");
        assert!(
            page.contains("&lt;script&gt;") || path.contains("artifact="),
            "{page}"
        );
        assert!(!page.contains(" style=\""), "inline style: {page}");
        for tag in page.split("<script").skip(1) {
            assert!(tag.trim_start().starts_with("src="), "inline script: {tag}");
        }
    }
}
