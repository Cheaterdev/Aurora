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
    store: Store,
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.store.close_blocking();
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
            store,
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
    assert!(page.contains(r#"data-variant="secondary">0</span>"#));
    let task = s.page("/p/AA/1").await;
    assert!(task.contains("/p/AA/1/artifacts"), "{task}");
}

/// The three addresses are one page with one tab selected; the script's
/// request gets only what that tab holds.
#[tokio::test]
async fn one_card_page_and_the_fragments_of_its_tabs() {
    let s = world().await;
    let tabs = [
        ("/p/AA/1", "task"),
        ("/p/AA/1/changes", "changes"),
        ("/p/AA/1/artifacts", "artifacts"),
    ];
    for (path, selected) in tabs {
        let page = s.page(path).await;
        assert!(
            page.contains(
                r#"<h1><span class="ident">AA-1</span> <span id="card-title">One</span></h1>"#
            ),
            "{page}"
        );
        assert!(!page.contains("Breadcrumb"), "{path}");
        assert!(page.contains(r#"data-variant="line" aria-label="Card sections""#));
        for (_, tab) in tabs {
            let on = tab == selected;
            let link = page
                .split(&format!(r#"id="card-tab-{tab}""#))
                .nth(1)
                .and_then(|rest| rest.split('>').next())
                .unwrap_or_else(|| panic!("no {tab} tab on {path}"));
            assert!(
                link.contains(&format!(r#"aria-selected="{on}""#)),
                "{path}: {link}"
            );
            let panel = page
                .split(&format!(r#"id="card-view-{tab}""#))
                .nth(1)
                .and_then(|rest| rest.split('>').next())
                .unwrap_or_else(|| panic!("no {tab} panel on {path}"));
            assert_eq!(!panel.contains("hidden"), on, "{path}: {panel}");
        }
    }

    for (path, heading) in [
        ("/p/AA/1/changes", "No change yet"),
        ("/p/AA/1/artifacts", "No artifacts yet"),
    ] {
        let resp = send(
            s.addr,
            "GET",
            path,
            &[("Cookie", &s.cookie), ("X-Requested-With", "aurora")],
            "",
        )
        .await;
        assert_eq!(resp.status, 200, "{}", resp.body);
        assert!(
            resp.body.starts_with("<div class=\"window-section"),
            "{}",
            resp.body
        );
        assert!(resp.body.contains("data-part") && resp.body.contains(heading));
        assert!(!resp.body.contains("<html") && !resp.body.contains("card-tab-"));
    }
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
    assert!(
        list.contains(r#"data-variant="secondary">4</span>"#),
        "{list}"
    );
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

/// The header of a GIF of that size, which is all the page reads.
fn gif(width: u8, height: u8) -> String {
    format!("GIF89a{}\0{}\0", width as char, height as char)
}

#[tokio::test]
async fn comparison_and_icon_viewers_only_where_they_fit() {
    let s = world().await;
    let made = s
        .upload(
            &format!("{UP}?name=icon.gif"),
            "image/gif",
            &gif(b' ', b' '),
        )
        .await;
    let id = made["id"].as_i64().unwrap();
    let tab = format!("/p/AA/1/artifacts?artifact={id}");
    let more = format!("/api/v1/projects/AA/artifacts/{id}/revisions");

    // One square revision: icons, nothing to compare.
    let page = s.page(&tab).await;
    assert!(page.contains("Icon sizes"), "{page}");
    assert!(!page.contains("Compare revisions"), "{page}");
    assert!(!page.contains("artifacts.js"), "{page}");
    let asked = s.page(&format!("{tab}&view=compare")).await;
    assert!(!asked.contains("artifact-compare"), "{asked}");
    assert!(asked.contains("Actual size"), "{asked}");

    let icons = s.page(&format!("{tab}&view=icons")).await;
    for size in [16, 24, 32, 48, 64, 128] {
        let wanted = format!("width=\"{size}\" height=\"{size}\"");
        assert_eq!(icons.matches(&wanted).count(), 2, "{size}: {icons}");
    }
    assert!(icons.contains("data-tone=\"light\""));
    assert!(icons.contains("data-tone=\"dark\""));

    // Two more revisions, the newest not square.
    s.upload(&more, "image/gif", &gif(b'0', b'0')).await;
    s.upload(&more, "image/gif", &gif(b'0', b' ')).await;
    let page = s.page(&tab).await;
    assert!(page.contains("Compare revisions"), "{page}");
    assert!(!page.contains("Icon sizes"), "{page}");
    let asked = s.page(&format!("{tab}&view=icons")).await;
    assert!(!asked.contains("artifact-icons"), "{asked}");

    // Newest against previous by default, any two when picked.
    let content = |n: i64| format!("<img src=\"{more}/{n}/content\"");
    let latest = s.page(&format!("{tab}&view=compare")).await;
    assert!(latest.contains(&content(2)) && latest.contains(&content(3)));
    assert!(!latest.contains(&content(1)), "{latest}");
    assert!(latest.contains("type=\"range\""));
    assert!(latest.contains("value=\"difference\""));
    let picked = s.page(&format!("{tab}&view=compare&from=1&to=2")).await;
    assert!(picked.contains(&content(1)) && picked.contains(&content(2)));
    assert!(!picked.contains(&content(3)), "{picked}");

    // No inline script or style, and the script is a file of this origin
    // under the same policy as the page.
    assert!(!latest.contains(" style=\""), "{latest}");
    for tag in latest.split("<script").skip(1) {
        assert!(tag.trim_start().starts_with("src="), "inline script: {tag}");
    }
    let start = latest.find("/assets/artifacts.js?v=").expect("the script");
    let url = latest[start..].split('"').next().unwrap().to_string();
    let script = send(s.addr, "GET", &url, &[], "").await;
    assert_eq!(script.status, 200);
    assert!(
        script
            .header("content-type")
            .is_some_and(|v| v.starts_with("text/javascript"))
    );
    let shown = send(s.addr, "GET", &tab, &[("Cookie", &s.cookie)], "").await;
    let compared = send(
        s.addr,
        "GET",
        &format!("{tab}&view=compare"),
        &[("Cookie", &s.cookie)],
        "",
    )
    .await;
    let policy = shown.header("content-security-policy");
    assert!(policy.is_some_and(|p| p.contains("script-src 'self';")));
    assert_eq!(compared.header("content-security-policy"), policy);

    // Other kinds of file keep their own viewer.
    let text = s
        .upload(&format!("{UP}?name=a.txt"), "text/plain", "words")
        .await;
    let other = s
        .page(&format!(
            "/p/AA/1/artifacts?artifact={}&view=compare",
            text["id"]
        ))
        .await;
    assert!(!other.contains("Image viewer") && !other.contains("artifact-compare"));
    assert!(other.contains("artifact-text"), "{other}");
}

fn field_of(page: &str, name: &str) -> String {
    let marker = format!("name=\"{name}\" value=\"");
    let start = page.find(&marker).expect("a hidden field") + marker.len();
    page[start..].split('"').next().unwrap().to_string()
}

impl Server {
    async fn post_form(&self, path: &str, form: &str) -> Resp {
        send(
            self.addr,
            "POST",
            path,
            &[
                ("Cookie", &self.cookie),
                ("Origin", "http://localhost"),
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            form,
        )
        .await
    }
}

#[tokio::test]
async fn approve_reject_and_comment_from_the_tab() {
    let s = world().await;
    let made = s
        .upload(&format!("{UP}?name=shot.png"), "image/png", "png one")
        .await;
    let id = made["id"].as_i64().unwrap();

    let tab = s.page("/p/AA/1/artifacts").await;
    assert!(tab.contains("Waiting for review"), "{tab}");
    assert!(tab.contains("/p/AA/1/artifacts/decide"));
    assert!(tab.contains("value=\"approve\""));
    assert!(tab.contains("value=\"reject\""));

    let form = format!(
        "request_id={}&artifact={id}&revision=1&decision=approve&reason=%3Cb%3Efine%3C%2Fb%3E",
        field_of(&tab, "request_id")
    );
    let first = s.post_form("/p/AA/1/artifacts/decide", &form).await;
    assert_eq!(first.status, 303, "{}", first.body);
    // Pressing twice records one decision.
    let again = s.post_form("/p/AA/1/artifacts/decide", &form).await;
    assert_eq!(again.status, 303, "{}", again.body);

    let shown = s.page("/p/AA/1/artifacts").await;
    assert!(shown.contains("Approved"), "{shown}");
    assert!(shown.contains("&lt;b&gt;fine&lt;/b&gt;"), "{shown}");
    assert!(!shown.contains("<b>fine</b>"));
    let review = s
        .ok(
            "GET",
            &format!("/api/v1/projects/AA/artifacts/{id}/revisions/1/review"),
            json!({}),
        )
        .await;
    assert_eq!(review["decisions"].as_array().unwrap().len(), 1);

    // A comment shows on the revision, escaped.
    let comment = format!(
        "request_id={}&artifact={id}&revision=1&body=%3Cscript%3Ex%3C%2Fscript%3E+corner",
        field_of(&shown, "request_id")
    );
    let posted = s.post_form("/p/AA/1/artifacts/comments", &comment).await;
    assert_eq!(posted.status, 303, "{}", posted.body);
    let with = s.page("/p/AA/1/artifacts").await;
    assert!(with.contains("corner"), "{with}");
    assert!(!with.contains("<script>x"), "{with}");

    // A new revision is pending again and shows the earlier decision in
    // history; the old revision offers no buttons.
    s.upload(
        &format!("/api/v1/projects/AA/artifacts/{id}/revisions"),
        "image/png",
        "png two",
    )
    .await;
    let next = s.page("/p/AA/1/artifacts").await;
    assert!(next.contains("Waiting for review"), "{next}");
    let old = s
        .page(&format!("/p/AA/1/artifacts?artifact={id}&revision=1"))
        .await;
    assert!(
        old.contains("Only the newest revision takes a decision."),
        "{old}"
    );
    let stale = s
        .post_form(
            "/p/AA/1/artifacts/decide",
            &format!("request_id=stale-decision-000001&artifact={id}&revision=1&decision=reject"),
        )
        .await;
    assert_eq!(stale.status, 409, "{}", stale.body);
    assert!(stale.body.contains("Not recorded:"));
}
