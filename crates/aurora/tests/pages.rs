//! The server-rendered pages, the assets and the live event stream, over the real router.

use std::net::SocketAddr;
use std::time::Duration;

use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

const PASSWORD: &str = "Correct-Horse-Battery-9";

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

fn parse_head(head: &str) -> (u16, Vec<(String, String)>) {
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
    (status, headers)
}

fn request_text(method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> String {
    let mut text = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (k, v) in headers {
        text.push_str(&format!("{k}: {v}\r\n"));
    }
    text.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    text
}

async fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Resp {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(request_text(method, path, headers, body).as_bytes())
        .await
        .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let (status, headers) = parse_head(head);
    Resp {
        status,
        headers,
        body: body.to_string(),
    }
}

async fn get(addr: SocketAddr, path: &str, cookie: Option<&str>) -> Resp {
    match cookie {
        Some(cookie) => send(addr, "GET", path, &[("Cookie", cookie)], "").await,
        None => send(addr, "GET", path, &[], "").await,
    }
}

async fn form(addr: SocketAddr, path: &str, body: &str) -> Resp {
    send(
        addr,
        "POST",
        path,
        &[("Content-Type", "application/x-www-form-urlencoded")],
        body,
    )
    .await
}

fn session_cookie(resp: &Resp) -> String {
    let set = resp
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| panic!("no Set-Cookie in {} {}", resp.status, resp.body));
    set.split(';').next().unwrap().to_string()
}

struct Server {
    addr: SocketAddr,
    store: Store,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<anyhow::Result<()>>>,
    _dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.store.close_blocking();
    }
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
        Server {
            addr,
            store,
            stop: Some(stop),
            task: Some(task),
            _dir: dir,
        }
    }

    /// Runs first-run setup through the form and returns the session cookie.
    async fn owner_cookie(&self) -> String {
        let resp = form(
            self.addr,
            "/setup",
            &format!("name=owner&password={PASSWORD}"),
        )
        .await;
        assert_eq!(resp.status, 303, "{}", resp.body);
        assert_eq!(resp.header("location"), Some("/"));
        session_cookie(&resp)
    }

    async fn api(&self, cookie: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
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
                ("Cookie", cookie),
                ("X-Requested-With", "aurora"),
                ("Content-Type", "application/json"),
            ],
            &text,
        )
        .await;
        let value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
        (resp.status, value)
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

/// A project WEB with a Task type and three issues in Backlog.
async fn seed(server: &Server, cookie: &str) -> Vec<i64> {
    let (status, _) = server
        .api(
            cookie,
            "POST",
            "/projects",
            json!({"key": "WEB", "name": "Website"}),
        )
        .await;
    assert_eq!(status, 201);
    let (status, _) = server
        .api(
            cookie,
            "POST",
            "/projects/WEB/issue-types",
            json!({"name": "Task"}),
        )
        .await;
    assert_eq!(status, 201);
    let mut numbers = Vec::new();
    for title in ["First", "Second", "Third"] {
        let (status, issue) = server
            .api(
                cookie,
                "POST",
                "/projects/WEB/issues",
                json!({"title": title}),
            )
            .await;
        assert_eq!(status, 201, "{issue}");
        numbers.push(issue["number"].as_i64().unwrap());
    }
    numbers
}

fn index_of(haystack: &str, needle: &str) -> usize {
    haystack
        .find(needle)
        .unwrap_or_else(|| panic!("{needle:?} not found in:\n{haystack}"))
}

#[tokio::test]
async fn pages_need_a_session_and_setup_comes_first() {
    let server = Server::start().await;

    // No owner yet: every page leads to setup.
    let resp = get(server.addr, "/", None).await;
    assert_eq!(resp.status, 303);
    assert_eq!(resp.header("location"), Some("/setup"));
    let resp = get(server.addr, "/p/WEB", None).await;
    assert_eq!(resp.header("location"), Some("/setup"));
    let resp = get(server.addr, "/setup", None).await;
    assert_eq!(resp.status, 200);
    assert!(resp.body.contains("Create owner"));

    let cookie = server.owner_cookie().await;
    assert!(cookie.starts_with("aurora_session="));

    // Owner exists: setup is closed, pages need the cookie.
    let resp = get(server.addr, "/setup", None).await;
    assert_eq!(resp.header("location"), Some("/sign-in"));
    let resp = get(server.addr, "/p/WEB/12?x=1", None).await;
    assert_eq!(resp.status, 303);
    assert_eq!(
        resp.header("location"),
        Some("/sign-in?next=%2Fp%2FWEB%2F12%3Fx%3D1")
    );
    // A fetch from the script gets a 401, not a redirect.
    let resp = send(
        server.addr,
        "GET",
        "/p/WEB/board",
        &[("X-Requested-With", "aurora")],
        "",
    )
    .await;
    assert_eq!(resp.status, 401);
    // The stream is API-style: 401 JSON.
    let resp = get(server.addr, "/events/stream", None).await;
    assert_eq!(resp.status, 401);

    server.shutdown().await;
}

#[tokio::test]
async fn sign_in_form_sets_the_cookie_and_only_follows_local_next() {
    let server = Server::start().await;
    server.owner_cookie().await;

    let resp = get(server.addr, "/sign-in?next=%2Fp%2FWEB", None).await;
    assert_eq!(resp.status, 200);
    assert!(
        resp.body.contains(r#"name="next" value="/p/WEB""#),
        "{}",
        resp.body
    );
    assert!(resp.body.contains(r#"type="password""#));
    assert!(resp.body.contains(r#"<label class="label" for="name">"#));

    let resp = form(
        server.addr,
        "/sign-in",
        &format!("name=owner&password={PASSWORD}&next=%2Fp%2FWEB"),
    )
    .await;
    assert_eq!(resp.status, 303);
    assert_eq!(resp.header("location"), Some("/p/WEB"));
    let cookie = session_cookie(&resp);
    assert!(
        resp.headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("set-cookie")
                && v.contains("HttpOnly")
                && v.contains("SameSite=Lax"))
    );

    // The cookie works for the API and the pages.
    let (status, me) = server.api(&cookie, "GET", "/auth/me", Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(me["user"]["name"], "owner");

    for evil in [
        "https%3A%2F%2Fevil.example%2F",
        "%2F%2Fevil.example",
        "%2F%5Cevil.example",
        "evil",
    ] {
        let resp = form(
            server.addr,
            "/sign-in",
            &format!("name=owner&password={PASSWORD}&next={evil}"),
        )
        .await;
        assert_eq!(resp.status, 303);
        assert_eq!(resp.header("location"), Some("/"), "next={evil}");
    }

    let resp = form(
        server.addr,
        "/sign-in",
        "name=owner&password=wrong-password-here",
    )
    .await;
    assert_eq!(resp.status, 401);
    assert!(resp.body.contains("form-error"));
    assert!(resp.header("set-cookie").is_none());

    // A post from another site is refused.
    let resp = send(
        server.addr,
        "POST",
        "/sign-in",
        &[
            ("Content-Type", "application/x-www-form-urlencoded"),
            ("Origin", "https://evil.example"),
        ],
        &format!("name=owner&password={PASSWORD}"),
    )
    .await;
    assert_eq!(resp.status, 403);

    // Signed in already: the sign-in page goes on to the target.
    let resp = get(server.addr, "/sign-in?next=%2Fp%2FWEB", Some(&cookie)).await;
    assert_eq!(resp.header("location"), Some("/p/WEB"));

    server.shutdown().await;
}

#[tokio::test]
async fn board_shows_columns_and_issues_in_order() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    let numbers = seed(&server, &cookie).await;

    // Move the third issue before the first: Third, First, Second.
    let (status, _) = server
        .api(
            &cookie,
            "POST",
            &format!("/projects/WEB/issues/{}/move", numbers[2]),
            json!({"column_id": 1, "before": numbers[0]}),
        )
        .await;
    assert_eq!(status, 200);
    // And the second into "Done".
    let (_, columns) = server
        .api(&cookie, "GET", "/projects/WEB/columns", Value::Null)
        .await;
    let done = columns
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "Done")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let (status, _) = server
        .api(
            &cookie,
            "POST",
            &format!("/projects/WEB/issues/{}/move", numbers[1]),
            json!({"column_id": done}),
        )
        .await;
    assert_eq!(status, 200);

    // One project: the home page goes straight to it; ?list=1 shows the list and the form.
    let resp = get(server.addr, "/", Some(&cookie)).await;
    assert_eq!(resp.status, 303);
    assert_eq!(resp.header("location"), Some("/p/WEB"));
    let resp = get(server.addr, "/?list=1", Some(&cookie)).await;
    assert_eq!(resp.status, 200);
    assert!(resp.body.contains(r#"href="/p/WEB""#));
    assert!(resp.body.contains(r#"data-form="new-project""#));
    // The card counts the issues by their column's state: two waiting, one done.
    assert!(resp.body.contains("<b>2</b> to do"), "{}", resp.body);
    assert!(resp.body.contains("<b>0</b> in progress"));
    assert!(resp.body.contains("<b>1</b> done"));
    assert!(resp.body.contains("1 of 3"));
    assert!(resp.body.contains(r#"data-value="33""#));
    assert!(resp.body.contains("No agent working"));
    assert!(resp.body.contains("Updated "));

    let resp = get(server.addr, "/p/WEB", Some(&cookie)).await;
    assert_eq!(resp.status, 200);
    assert_eq!(
        resp.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    let body = &resp.body;

    let names = ["Backlog", "Todo", "In Progress", "Done", "Canceled"];
    let positions: Vec<usize> = names
        .iter()
        .map(|n| index_of(body, &format!(">{n}</h2>")))
        .collect();
    assert!(
        positions.windows(2).all(|w| w[0] < w[1]),
        "columns out of order"
    );
    assert!(body.contains(r#"data-state="started""#));

    let third = index_of(body, ">Third<");
    let first = index_of(body, ">First<");
    let done_column = index_of(body, ">Done</h2>");
    let second = index_of(body, ">Second<");
    assert!(third < first, "Third was moved before First");
    assert!(
        first < done_column && done_column < second,
        "Second is in Done"
    );
    assert!(body.contains(r#"<span class="ident">WEB-1</span>"#));
    assert!(body.contains(r#"href="/p/WEB/1""#));
    // Cards move by dragging; there is no list of columns on them.
    assert!(!body.contains("move-select"));
    assert!(body.contains(r#"draggable="true""#));
    assert!(body.contains(r#"<meta name="viewport""#));
    assert!(body.contains("data-last-event="));

    // The live-refresh fragment is the board alone.
    let resp = get(server.addr, "/p/WEB/board", Some(&cookie)).await;
    assert_eq!(resp.status, 200);
    assert!(
        resp.body.starts_with(r#"<div class="board" id="board""#),
        "{}",
        resp.body
    );
    assert!(!resp.body.contains("<html"));

    // Unknown project and issue: 404 pages.
    assert_eq!(get(server.addr, "/p/NOPE", Some(&cookie)).await.status, 404);
    assert_eq!(
        get(server.addr, "/p/WEB/99", Some(&cookie)).await.status,
        404
    );

    server.shutdown().await;
}

#[tokio::test]
async fn user_content_is_escaped_and_pages_have_no_inline_script_or_style() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    let (_, _) = server
        .api(
            &cookie,
            "POST",
            "/projects",
            json!({"key": "XSS", "name": "<b>bold</b> project"}),
        )
        .await;
    server
        .api(
            &cookie,
            "POST",
            "/projects/XSS/issue-types",
            json!({"name": "T<i>"}),
        )
        .await;
    let (status, label) = server
        .api(
            &cookie,
            "POST",
            "/projects/XSS/labels",
            json!({"name": "\"><img src=x onerror=alert(1)>"}),
        )
        .await;
    assert_eq!(status, 201);
    let (status, issue) = server
        .api(
            &cookie,
            "POST",
            "/projects/XSS/issues",
            json!({
                "title": "<script>alert(1)</script>",
                "description": "</textarea><script>alert(2)</script>\nline two",
                "labels": [label["id"]],
            }),
        )
        .await;
    assert_eq!(status, 201, "{issue}");

    for path in [
        "/p/XSS",
        "/p/XSS/1",
        "/p/XSS/board",
        "/p/XSS/1/activity",
        "/?list=1",
    ] {
        let resp = get(server.addr, path, Some(&cookie)).await;
        assert_eq!(resp.status, 200, "{path}");
        let body = &resp.body;
        assert!(
            !body.contains("<script>alert"),
            "{path}: raw script\n{body}"
        );
        assert!(!body.contains("<img"), "{path}: raw img\n{body}");
        assert!(!body.contains("<b>bold"), "{path}: raw b\n{body}");
        assert!(!body.contains("<i>"), "{path}: raw i\n{body}");
        for (i, _) in body.match_indices("<script") {
            assert!(
                ["app.js", "basecoat.js", "chat.js", "message-scroller.js"]
                    .iter()
                    .any(|n| body[i..].starts_with(&format!("<script src=\"/assets/{n}?v="))),
                "{path}: inline script"
            );
        }
        assert!(!body.contains(" style="), "{path}: inline style");
        assert!(!body.contains("<style"), "{path}: style element");
        assert!(!body.contains(" onclick="), "{path}: inline handler");
    }
    let board = get(server.addr, "/p/XSS", Some(&cookie)).await;
    assert!(board.body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(board.body.contains("&lt;b&gt;bold&lt;/b&gt; project"));
    assert!(
        board
            .body
            .contains("&quot;&gt;&lt;img src=x onerror=alert(1)&gt;")
    );
    let page = get(server.addr, "/p/XSS/1", Some(&cookie)).await;
    assert!(
        page.body
            .contains("&lt;/textarea&gt;&lt;script&gt;alert(2)&lt;/script&gt;")
    );
    assert_eq!(page.body.matches("<script").count(), 4);

    server.shutdown().await;
}

#[tokio::test]
async fn security_headers_are_on_pages_and_assets() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;

    for (path, cookie) in [
        ("/sign-in", None),
        ("/p/WEB", Some(cookie.as_str())),
        ("/assets/app.js", None),
    ] {
        let resp = get(server.addr, path, cookie).await;
        let csp = resp
            .header("content-security-policy")
            .unwrap_or_else(|| panic!("{path}: no CSP"));
        assert!(csp.contains("default-src 'self'"), "{csp}");
        assert!(csp.contains("script-src 'self'"));
        assert!(csp.contains("style-src 'self'"));
        assert!(csp.contains("frame-ancestors 'none'"));
        assert!(!csp.contains("unsafe-inline"));
        assert_eq!(
            resp.header("x-content-type-options"),
            Some("nosniff"),
            "{path}"
        );
        assert_eq!(
            resp.header("referrer-policy"),
            Some("same-origin"),
            "{path}"
        );
    }
    let page = get(server.addr, "/p/WEB", Some(&cookie)).await;
    assert_eq!(page.header("cache-control"), Some("no-store"));

    server.shutdown().await;
}

#[tokio::test]
async fn assets_have_content_types_and_cache_rules() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;

    let page = get(server.addr, "/p/WEB", Some(&cookie)).await;
    let find = |attr: &str| -> String {
        let at = index_of(&page.body, attr) + attr.len();
        page.body[at..].split('"').next().unwrap().to_string()
    };
    let css = format!(
        "/assets/app.css{}",
        find(r#"rel="stylesheet" href="/assets/app.css"#)
    );
    let js = format!("/assets/app.js{}", find(r#"<script src="/assets/app.js"#));
    assert!(css.starts_with("/assets/app.css?v="));
    assert!(js.starts_with("/assets/app.js?v="));
    // The site's stylesheet comes before the library's: its first line sets
    // the order of the layers the library's rules fall into.
    assert!(
        index_of(&page.body, r#"href="/assets/app.css"#)
            < index_of(&page.body, r#"href="/assets/basecoat.css"#)
    );

    let resp = get(server.addr, &css, None).await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("content-type"), Some("text/css; charset=utf-8"));
    assert_eq!(
        resp.header("cache-control"),
        Some("public, max-age=31536000, immutable")
    );
    assert!(resp.body.contains("--accent"));
    let etag = resp.header("etag").unwrap().to_string();

    let resp = get(server.addr, &js, None).await;
    assert_eq!(
        resp.header("content-type"),
        Some("text/javascript; charset=utf-8")
    );
    assert!(resp.body.contains("EventSource"));

    // Without the current hash a request must revalidate; the etag answers 304.
    let resp = get(server.addr, "/assets/app.css", None).await;
    assert_eq!(resp.header("cache-control"), Some("no-cache"));
    let resp = send(
        server.addr,
        "GET",
        "/assets/app.css",
        &[("If-None-Match", &etag)],
        "",
    )
    .await;
    assert_eq!(resp.status, 304);

    let resp = get(server.addr, "/assets/icon.svg", None).await;
    assert_eq!(resp.header("content-type"), Some("image/svg+xml"));
    assert_eq!(get(server.addr, "/assets/nope.js", None).await.status, 404);

    server.shutdown().await;
}

#[tokio::test]
async fn issue_page_shows_fields_children_and_activity() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;
    let (_, label) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/labels",
            json!({"name": "urgent-ish", "color": "#aa0000"}),
        )
        .await;
    let (_, child) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/issues",
            json!({"title": "Child work", "parent": 1}),
        )
        .await;
    assert_eq!(child["number"], 4);
    let (status, _) = server
        .api(
            &cookie,
            "PATCH",
            "/projects/WEB/issues/1",
            json!({"title": "First, renamed", "priority": "high", "labels": [label["id"]], "description": "Some text\nwith a break"}),
        )
        .await;
    assert_eq!(status, 200);
    let (status, _) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/issues/1/move",
            json!({"column_id": 3}),
        )
        .await;
    assert_eq!(status, 200);

    let resp = get(server.addr, "/p/WEB/1", Some(&cookie)).await;
    assert_eq!(resp.status, 200);
    let body = &resp.body;
    assert!(body.contains(r#"value="First, renamed""#));
    assert!(body.contains("Some text\nwith a break</textarea>"));
    assert!(body.contains(r#"data-field="priority""#));
    assert!(
        body.contains(r#"<option value="high" selected>High</option>"#),
        "{body}"
    );
    assert!(body.contains(r#"<option value="3" selected>In Progress (started)</option>"#));
    assert!(body.contains(r#"data-field="assignee_id""#));
    assert!(body.contains(r#"data-field="labels""#));
    assert!(body.contains("urgent-ish"));
    assert!(body.contains("Child work"));
    assert!(body.contains(r#"href="/p/WEB/4""#));
    assert!(body.contains(r#"data-action="archive""#));
    assert!(body.contains(r#"data-issue-id=""#));
    assert!(body.contains(r#"data-issue-number="1""#));

    // Activity: created, updated (changed fields), moved; actor and time.
    assert!(body.contains("created the card"));
    assert!(body.contains("updated the card"));
    assert!(
        body.contains("title: First \u{2192} First, renamed"),
        "{body}"
    );
    assert!(body.contains("priority: none \u{2192} high"));
    assert!(body.contains("labels: none \u{2192} urgent-ish"));
    assert!(body.contains("description edited"));
    assert!(body.contains("moved the card from Backlog to In Progress"));
    assert!(body.contains("<strong>owner</strong>"));
    assert!(body.contains(r#"<time class="when" datetime=""#));
    assert!(
        body.contains(" UTC\" data-ts="),
        "the exact time is in the title"
    );
    assert!(
        body.find("moved the card").unwrap() < body.find("created the card").unwrap(),
        "newest first"
    );

    // The child links back to its parent; archived issues offer "Restore".
    let resp = get(server.addr, "/p/WEB/4", Some(&cookie)).await;
    assert!(resp.body.contains("Parent: "));
    assert!(resp.body.contains(r#"href="/p/WEB/1""#));
    server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/issues/4/archive",
            Value::Null,
        )
        .await;
    let resp = get(server.addr, "/p/WEB/4", Some(&cookie)).await;
    assert!(resp.body.contains(r#"data-action="unarchive""#));
    assert!(resp.body.contains("archived the card"));

    let resp = get(server.addr, "/p/WEB/1/activity", Some(&cookie)).await;
    assert!(
        resp.body
            .starts_with(r#"<section class="activity" id="activity""#)
    );

    server.shutdown().await;
}

// ---- the event stream ----

struct Sse {
    stream: TcpStream,
    seen: String,
}

impl Sse {
    async fn open(addr: SocketAddr, path: &str, cookie: &str, last_event_id: Option<i64>) -> Sse {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let mut request = format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nCookie: {cookie}\r\nAccept: text/event-stream\r\n"
        );
        if let Some(id) = last_event_id {
            request.push_str(&format!("Last-Event-ID: {id}\r\n"));
        }
        request.push_str("\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut sse = Sse {
            stream,
            seen: String::new(),
        };
        sse.read_until("\r\n\r\n").await;
        assert!(sse.seen.starts_with("HTTP/1.1 200"), "{}", sse.seen);
        assert!(
            sse.seen
                .to_ascii_lowercase()
                .contains("content-type: text/event-stream")
        );
        // Keep what arrived with the headers: replayed events can be in the same read.
        let body_at = index_of(&sse.seen, "\r\n\r\n") + 4;
        sse.seen = sse.seen[body_at..].to_string();
        sse
    }

    /// Reads until `needle` shows up in what has arrived; panics after 5 s.
    async fn read_until(&mut self, needle: &str) {
        let wait = async {
            while !self.seen.contains(needle) {
                let mut buf = [0_u8; 4096];
                let n = self.stream.read(&mut buf).await.unwrap();
                assert!(
                    n > 0,
                    "stream closed while waiting for {needle:?}; got {:?}",
                    self.seen
                );
                self.seen.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
        };
        tokio::time::timeout(Duration::from_secs(5), wait)
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {needle:?}; got {:?}", self.seen));
    }

    fn events(&self) -> Vec<Value> {
        self.seen
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str(d).ok())
            .collect()
    }
}

#[tokio::test]
async fn stream_delivers_new_events_and_resumes_after_last_event_id() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    let numbers = seed(&server, &cookie).await;
    let (_, latest) = server
        .api(&cookie, "GET", "/events?limit=500", Value::Null)
        .await;
    let before = latest["events"].as_array().unwrap().last().unwrap()["id"]
        .as_i64()
        .unwrap();

    // Opened with no id: starts after the newest event, so only new ones arrive.
    let mut sse = Sse::open(server.addr, "/events/stream?project=WEB", &cookie, None).await;
    let (status, _) = server
        .api(
            &cookie,
            "POST",
            &format!("/projects/WEB/issues/{}/move", numbers[0]),
            json!({"column_id": 3}),
        )
        .await;
    assert_eq!(status, 200);
    sse.read_until("issue.moved").await;
    let events = sse.events();
    assert_eq!(events.len(), 1, "{:?}", sse.seen);
    assert_eq!(events[0]["kind"], "issue.moved");
    assert_eq!(events[0]["project"], "WEB");
    assert_eq!(events[0]["entity_kind"], "issue");
    let moved_id = events[0]["id"].as_i64().unwrap();
    assert!(moved_id > before);
    assert!(sse.seen.contains(&format!("id: {moved_id}")));
    drop(sse);

    // Events from other projects are filtered out; the next WEB event still arrives.
    server
        .api(
            &cookie,
            "POST",
            "/projects",
            json!({"key": "OTH", "name": "Other"}),
        )
        .await;
    let (status, _) = server
        .api(
            &cookie,
            "PATCH",
            "/projects/WEB/issues/2",
            json!({"title": "Second, renamed"}),
        )
        .await;
    assert_eq!(status, 200);

    // Reconnect with Last-Event-ID: everything after it is replayed, in order, once.
    let mut sse = Sse::open(
        server.addr,
        "/events/stream?project=WEB",
        &cookie,
        Some(before),
    )
    .await;
    sse.read_until("issue.updated").await;
    let kinds: Vec<String> = sse
        .events()
        .iter()
        .map(|e| e["kind"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(kinds, ["issue.moved", "issue.updated"]);
    let ids: Vec<i64> = sse
        .events()
        .iter()
        .map(|e| e["id"].as_i64().unwrap())
        .collect();
    assert!(ids[0] < ids[1]);

    // The header wins over ?after=, and ?after= alone works for the first connect.
    let mut sse = Sse::open(
        server.addr,
        &format!("/events/stream?project=WEB&after={}", ids[0]),
        &cookie,
        None,
    )
    .await;
    sse.read_until("issue.updated").await;
    assert_eq!(sse.events().len(), 1);

    assert_eq!(
        send(
            server.addr,
            "GET",
            "/events/stream?project=NOPE",
            &[("Cookie", &cookie)],
            ""
        )
        .await
        .status,
        404
    );
    server.shutdown().await;
}

/// The board markup of the card with this identifier.
fn card_of<'a>(board: &'a str, ident: &str) -> &'a str {
    board
        .split("<li class=\"card")
        .find(|chunk| chunk.contains(&format!(">{ident}</span>")))
        .unwrap_or_else(|| panic!("no card for {ident}"))
}

#[tokio::test]
async fn board_marks_blocked_cards_until_their_blockers_are_done() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await; // WEB-1, WEB-2, WEB-3 in Backlog
    let (_, columns) = server
        .api(&cookie, "GET", "/projects/WEB/columns", Value::Null)
        .await;
    let done = columns[3]["id"].as_i64().unwrap();
    let (status, _) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/issues/1/links",
            json!({"kind": "blocks", "to": 2}),
        )
        .await;
    assert_eq!(status, 201);

    for path in ["/p/WEB", "/p/WEB/board"] {
        let body = get(server.addr, path, Some(&cookie)).await.body;
        let blocked = card_of(&body, "WEB-2");
        assert!(blocked.contains("chip-blocked"), "{path}: {blocked}");
        assert!(blocked.starts_with(" blocked\""), "{blocked}");
        assert!(blocked.contains(r#"title="Blocked by WEB-1""#), "{blocked}");
        assert!(blocked.contains(">Blocked<span class=\"sr-only\"> by WEB-1</span>"));
        // The blocker and the unrelated issue are not marked.
        for free in ["WEB-1", "WEB-3"] {
            let card = card_of(&body, free);
            assert!(!card.contains("chip-blocked"), "{path} {free}: {card}");
            assert!(!card.starts_with(" blocked"), "{free}");
        }
    }

    // The blocker reaches a completed column: nothing is blocked any more.
    let (status, _) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/issues/1/move",
            json!({"column_id": done}),
        )
        .await;
    assert_eq!(status, 200);
    let body = get(server.addr, "/p/WEB/board", Some(&cookie)).await.body;
    assert!(!body.contains("chip-blocked"), "{body}");

    // A link event is an event of the project, so the board's stream sees it.
    let mut sse = Sse::open(server.addr, "/events/stream?project=WEB", &cookie, None).await;
    let (status, _) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/issues/3/links",
            json!({"kind": "blocks", "to": 2}),
        )
        .await;
    assert_eq!(status, 201);
    sse.read_until("link.added").await;
    let events = sse.events();
    assert_eq!(events[0]["kind"], "link.added");
    assert_eq!(events[0]["project"], "WEB");
    drop(sse);

    server.shutdown().await;
}

#[tokio::test]
async fn issue_page_lists_links_with_a_form_and_escapes_titles() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;
    let (status, nasty) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/issues",
            json!({"title": "<b>bold</b> & \"quoted\""}),
        )
        .await;
    assert_eq!(status, 201);
    assert_eq!(nasty["number"], 4);
    for (from, to, kind) in [(1, 2, "blocks"), (4, 2, "blocks"), (2, 3, "relates")] {
        let (status, body) = server
            .api(
                &cookie,
                "POST",
                &format!("/projects/WEB/issues/{from}/links"),
                json!({"kind": kind, "to": to}),
            )
            .await;
        assert_eq!(status, 201, "{body}");
    }

    let page = get(server.addr, "/p/WEB/2", Some(&cookie)).await;
    assert_eq!(page.status, 200);
    let body = &page.body;
    assert!(
        body.contains(r#"<h2 id="links-heading">Links</h2>"#),
        "{body}"
    );
    assert!(body.contains("<h3>Blocked by</h3>"));
    assert!(body.contains("<h3>Related</h3>"));
    assert!(!body.contains("<h3>Blocks</h3>"), "WEB-2 blocks nothing");
    assert!(body.contains(r#"href="/p/WEB/1""#));
    assert!(body.contains(r#"href="/p/WEB/3""#));
    assert!(body.contains(r#"data-form="add-link""#));
    assert!(body.contains(r#"<option value="blocked_by">Is blocked by</option>"#));
    assert!(body.contains(r#"name="to" type="number""#));
    assert_eq!(body.matches(r#"data-action="remove-link""#).count(), 3);
    assert!(body.contains("data-link-id="));
    assert!(
        body.contains(r#"<span class="badge" data-variant="destructive">Blocked</span>"#),
        "header marker"
    );
    assert!(body.contains("Blocked</strong> until its blockers are done"));
    // Titles are escaped in the links, in the form of the blocker's own page and in activity.
    assert!(body.contains("&lt;b&gt;bold&lt;/b&gt; &amp; &quot;quoted&quot;"));
    assert!(!body.contains("<b>bold"));
    assert_eq!(
        body.matches("<script").count(),
        body.matches("<script src=\"/assets/").count(),
        "only the asset scripts"
    );
    assert_eq!(
        body.matches("<script").count(),
        4,
        "component, scroller, chat and app script"
    );
    assert!(!body.contains(" style="));

    // An unblocked, unlinked issue shows the empty state and still has the form.
    let (_, _) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/issues",
            json!({"title": "lonely"}),
        )
        .await;
    let lonely = get(server.addr, "/p/WEB/5", Some(&cookie)).await.body;
    assert!(lonely.contains("No parent or child cards, links, paths or documents."));
    assert!(lonely.contains(r#"data-form="add-link""#));
    assert!(!lonely.contains("chip-blocked"));

    // The blocker's page says what it blocks, and its activity tells about the link.
    let one = get(server.addr, "/p/WEB/1", Some(&cookie)).await.body;
    assert!(one.contains("<h3>Blocks</h3>"));
    assert!(one.contains("added the link WEB-1 blocks WEB-2"), "{one}");
    assert!(!one.contains("chip-blocked"));
    let activity = get(server.addr, "/p/WEB/1/activity", Some(&cookie))
        .await
        .body;
    assert!(activity.contains("added the link WEB-1 blocks WEB-2"));
    // A link made from another card is in this card's activity too.
    let target = get(server.addr, "/p/WEB/3/activity", Some(&cookie))
        .await
        .body;
    assert!(
        target.contains("added the link WEB-2 relates to WEB-3"),
        "{target}"
    );

    // The script posts to the API and reports errors inline.
    let js = get(server.addr, "/assets/app.js", None).await.body;
    assert!(js.contains("'add-link'") && js.contains("remove-link"));

    server.shutdown().await;
}

/// Posts a comment as the owner (cookie) and returns its id.
#[tokio::test]
async fn card_page_reads_first_and_keeps_empty_sections_small() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;
    let (status, made) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/issues",
            json!({"title": "Read <me>", "description": "Some **bold** <script>x()</script>"}),
        )
        .await;
    assert_eq!(status, 201, "{made}");
    let page = get(
        server.addr,
        &format!("/p/WEB/{}", made["number"]),
        Some(&cookie),
    )
    .await
    .body;

    // Text first; the form is there but hidden until Edit.
    assert!(page.contains(r#"<span id="card-title">Read &lt;me&gt;</span></h1>"#));
    assert!(page.contains("<strong>bold</strong>"), "{page}");
    assert!(!page.contains("<script>x()"));
    assert!(page.contains(r#"data-action="edit-card""#));
    assert!(page.contains(r#"<div class="card-edit surface-card" id="card-edit" hidden>"#));
    assert!(index_of(&page, r#"id="card-text""#) < index_of(&page, r#"id="f-title""#));
    assert!(index_of(&page, r#"id="card-edit""#) < index_of(&page, r#"id="f-description""#));

    // Nothing linked, no children, no runs: one line for all of it, forms
    // folded away in its head.
    assert!(page.contains(r#"<section class="related relations" id="relations""#));
    for id in ["links", "documents"] {
        assert!(!page.contains(&format!(r#"id="{id}""#)), "{id}: {page}");
    }
    assert!(page.contains(r#"<details class="collapsed" id="areas">"#));
    assert!(page.contains(r#"<section class="runs empty-section" id="runs""#));
    assert!(page.contains(r#"data-size="sm">"#) && page.contains("Add a link</summary>"));
    assert!(page.contains("Declare paths</summary>"));
    assert!(!page.contains("No description."));

    let js = get(server.addr, "/assets/app.js", None).await.body;
    assert!(js.contains("'edit-card'") && js.contains("refreshCardParts"));
}

#[tokio::test]
async fn unreadable_addresses_show_not_found_in_the_shell() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;

    for path in [
        "/p/WEB/abc",
        "/p/WEB/initiatives/abc",
        "/agents/abc",
        "/p/WEB/documents?parent=abc",
        "/nowhere",
        "/p/WEB/1/nothing/here",
    ] {
        let resp = get(server.addr, path, Some(&cookie)).await;
        assert_eq!(resp.status, 404, "{path}: {}", resp.body);
        assert!(
            resp.body.contains("There is nothing at this address."),
            "{path}"
        );
        assert!(
            resp.body.contains(r#"href="/settings/appearance""#),
            "{path}: no shell"
        );
    }

    let out = get(server.addr, "/nowhere", None).await;
    assert_eq!(out.status, 404);
    assert!(out.body.contains("There is nothing at this address."));
    assert!(!out.body.contains(r#"href="/settings/appearance""#));

    // Programs keep the bare answer.
    for path in ["/api/v1/nowhere", "/mcp/nowhere"] {
        let resp = get(server.addr, path, Some(&cookie)).await;
        assert!(!resp.body.contains("<html"), "{path}: {}", resp.body);
    }
}

async fn comment(server: &Server, cookie: &str, body: &str, parent: Option<i64>) -> i64 {
    let (status, made) = server
        .api(
            cookie,
            "POST",
            "/projects/WEB/issues/1/comments",
            json!({"body": body, "parent": parent}),
        )
        .await;
    assert_eq!(status, 201, "{made}");
    made["id"].as_i64().unwrap()
}

#[tokio::test]
async fn issue_page_shows_threaded_comments_with_mentions_and_forms() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;
    let (status, agent) = server
        .api(&cookie, "POST", "/users", json!({"name": "robot"}))
        .await;
    assert_eq!(status, 201);
    // An agent whose name is markup: it must be shown as text.
    let (status, odd) = server
        .api(&cookie, "POST", "/users", json!({"name": "<i>odd</i>"}))
        .await;
    assert_eq!(status, 201);
    let (_, key) = server
        .api(
            &cookie,
            "POST",
            "/keys",
            json!({"name": "k", "user_id": odd["id"]}),
        )
        .await;
    let bearer = format!("Bearer {}", key["key"].as_str().unwrap());

    let empty = get(server.addr, "/p/WEB/1", Some(&cookie)).await.body;
    assert!(empty.contains(r#"id="comments""#) && empty.contains("No comments yet."));
    assert!(empty.contains(r#"data-form="add-comment""#));
    assert!(!empty.contains(r#"data-form="add-reply""#));

    let top = comment(
        &server,
        &cookie,
        "Hi @robot, <script>alert(1)</script>\nsecond line @nobody",
        None,
    )
    .await;
    let reply = comment(&server, &cookie, "me too @ROBOT", Some(top)).await;
    let resp = send(
        server.addr,
        "POST",
        "/api/v1/projects/WEB/issues/1/comments",
        &[
            ("Authorization", bearer.as_str()),
            ("Content-Type", "application/json"),
        ],
        &json!({"body": "from the odd one", "parent": top}).to_string(),
    )
    .await;
    assert_eq!(resp.status, 201, "{}", resp.body);
    let gone = comment(&server, &cookie, "to be removed", None).await;
    let (status, _) = server
        .api(
            &cookie,
            "DELETE",
            &format!("/projects/WEB/comments/{gone}"),
            Value::Null,
        )
        .await;
    assert_eq!(status, 204);
    let (status, _) = server
        .api(
            &cookie,
            "PATCH",
            &format!("/projects/WEB/comments/{reply}"),
            json!({"body": "me too @ROBOT!"}),
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(agent["name"], "robot");

    let page = get(server.addr, "/p/WEB/1", Some(&cookie)).await;
    assert_eq!(page.status, 200);
    let body = &page.body;
    // Escaped body and author names; mentions wrapped; nothing raw.
    assert!(
        body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"),
        "{body}"
    );
    assert!(!body.contains("<script>alert(1)"));
    assert!(body.contains("&lt;i&gt;odd&lt;/i&gt;") && !body.contains("<i>odd</i>"));
    assert!(body.contains(r#"<span class="mention">@robot</span>"#));
    assert!(body.contains(r#"<span class="mention">@ROBOT</span>"#));
    assert!(!body.contains(r#"<span class="mention">@nobody"#));
    assert!(body.contains("second line @nobody"));
    assert!(body.contains("Hi <span"), "{body}");
    assert!(body.contains(r#"class="comment-text""#));
    assert!(body.contains(r#"class="badge" data-variant="outline">agent"#));

    // Threaded: the top comment, then its replies inside the reply list, in order;
    // the placeholder shows for no one else and the lone deleted comment is gone.
    let at = |needle: &str| index_of(body, needle);
    assert!(at(r#"id="comments""#) < at("Hi <span"));
    assert!(at("Hi <span") < at(r#"class="reply-list""#));
    assert!(at(r#"class="reply-list""#) < at("me too "));
    assert!(at("me too ") < at("from the odd one"));
    assert!(!body.contains("to be removed"));
    assert!(!body.contains("This comment was deleted."));
    assert!(
        body.contains(r#"class="comment-edited""#),
        "the edited reply is marked"
    );
    assert_eq!(
        body.matches(r#"data-action="show-reply""#).count(),
        1,
        "top level only"
    );

    // Forms: add, reply (per top-level comment), edit; delete and edit buttons for the owner.
    assert!(body.contains(r#"data-form="add-comment""#));
    assert!(body.contains(&format!(r#"data-form="add-reply" data-parent-id="{top}""#)));
    assert!(body.contains(&format!(
        r#"data-form="edit-comment" data-comment-id="{reply}""#
    )));
    assert!(body.contains(r#"data-action="delete-comment""#));
    assert!(body.matches("data-action=\"show-edit\"").count() >= 3);
    assert!(body.contains(r#"<time class="when""#) && body.contains("data-ts="));
    assert!(body.contains("maxlength=\"20000\""));

    // The edit form carries the stored text (escaped), so editing starts from it.
    assert!(body.contains("me too @ROBOT!</textarea>"));

    // A deleted top-level comment with replies stays as a placeholder.
    let (status, _) = server
        .api(
            &cookie,
            "DELETE",
            &format!("/projects/WEB/comments/{top}"),
            Value::Null,
        )
        .await;
    assert_eq!(status, 204);
    let page = get(server.addr, "/p/WEB/1", Some(&cookie)).await.body;
    assert!(page.contains("This comment was deleted."));
    assert!(!page.contains("alert(1)"));
    assert!(page.contains("from the odd one"));

    // Activity says what happened and hides the mentions.
    assert!(page.contains("commented"));
    assert!(page.contains("replied to a comment"));
    assert!(page.contains("edited a comment"));
    assert!(page.contains("deleted a comment"));
    assert!(
        !page.contains("mention.created"),
        "mentions are not activity"
    );

    server.shutdown().await;
}

#[tokio::test]
async fn board_panel_and_two_column_card_page() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;

    // The window is empty, closed, and outside the board that live updates
    // replace; the card's link still leads to the full page.
    let board = get(server.addr, "/p/WEB", Some(&cookie)).await.body;
    let at = |body: &str, needle: &str| index_of(body, needle);
    let frame = r#"<dialog class="window" id="card-panel" data-sections data-size="large" aria-label="Card">"#;
    assert!(
        at(&board, r#"id="board""#) < at(&board, frame),
        "the window follows the board"
    );
    assert!(board.contains(r#"data-action="close-window""#));

    // The script asks for the card's page and gets the inside of the window.
    let inside = send(
        server.addr,
        "GET",
        "/p/WEB/1",
        &[("Cookie", &cookie), ("X-Requested-With", "aurora")],
        "",
    )
    .await
    .body;
    assert!(inside.starts_with("<div class=\"window-box\""), "{inside}");
    assert!(inside.contains(r#"data-issue-number="1""#));
    for section in [
        "task",
        "comments",
        "activity",
        "changes",
        "artifacts",
        "runs",
        "links",
    ] {
        assert!(
            inside.contains(&format!("data-show=\"{section}\""))
                && inside.contains(&format!("data-section=\"{section}\"")),
            "{section}: {inside}"
        );
    }
    assert!(inside.contains(r#"href="/p/WEB/1" data-leave"#), "{inside}");
    assert!(board.contains(r#"class="card-link" href="/p/WEB/1""#));
    let fragment = get(server.addr, "/p/WEB/board", Some(&cookie)).await.body;
    assert!(!fragment.contains("card-panel"), "{fragment}");

    // What the script reads from the card page: one article and the card's ids.
    let page = get(server.addr, "/p/WEB/1", Some(&cookie)).await.body;
    assert_eq!(page.matches(r#"<article class="issue">"#).count(), 1);
    assert!(page.contains(r#"data-issue-number="1""#));
    assert!(page.contains("data-issue-id="));
    assert!(!page.contains("card-panel"));

    // Content first, then the properties; what a person picks leads them.
    let head = at(&page, r#"class="issue-head""#);
    assert!(head < at(&page, r#"class="state-icon""#));
    assert!(at(&page, r#"class="state-icon""#) < at(&page, r#"class="issue-main""#));
    assert!(at(&page, r#"class="issue-main""#) < at(&page, r#"id="comments""#));
    assert!(at(&page, r#"id="activity""#) < at(&page, r#"class="issue-side surface-card""#));
    assert!(at(&page, r#"class="issue-side surface-card""#) < at(&page, r#"id="f-column""#));
    assert!(at(&page, r#"id="f-column""#) < at(&page, r#"id="touches""#));
    // Nobody but a person has acted on the card.
    assert!(
        !page.contains(r#"data-variant="outline">agent</span>"#),
        "{page}"
    );

    // An agent's comment and its activity line carry the badge and the mark.
    let (status, agent) = server
        .api(
            &cookie,
            "POST",
            "/agents",
            json!({"name": "robot", "command": "true", "projects": ["WEB"], "create_key": true}),
        )
        .await;
    assert_eq!(status, 201, "{agent}");
    let bearer = format!("Bearer {}", agent["key"].as_str().unwrap());
    let resp = send(
        server.addr,
        "POST",
        "/api/v1/projects/WEB/issues/1/comments",
        &[
            ("Authorization", bearer.as_str()),
            ("Content-Type", "application/json"),
        ],
        &json!({"body": "done by a machine"}).to_string(),
    )
    .await;
    assert_eq!(resp.status, 201, "{}", resp.body);
    let comments = get(server.addr, "/p/WEB/1/comments", Some(&cookie))
        .await
        .body;
    assert!(comments.contains(r#"<span class="team-mark">"#));
    assert!(comments.contains(r#"<span class="badge" data-variant="outline">agent team</span>"#));
    let activity = get(server.addr, "/p/WEB/1/activity", Some(&cookie))
        .await
        .body;
    assert_eq!(
        activity
            .matches(r#"<span class="badge" data-variant="outline">agent team</span>"#)
            .count(),
        1,
        "{activity}"
    );

    // The script behaviour a test here can see: it is only text to this setup.
    let js = get(server.addr, "/assets/app.js", None).await.body;
    for needle in [
        "'#board .card-link'",
        "event.ctrlKey || event.metaKey",
        "showModal()",
        "'.window-box'",
        "'close-window'",
        "addEventListener('cancel'",
        "'#board .card[data-number=\"'",
        "onCardEvent(data)",
    ] {
        assert!(js.contains(needle), "app.js lacks {needle}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn a_card_created_from_the_board_can_be_shown_in_the_panel() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;
    let board = get(server.addr, "/p/WEB", Some(&cookie)).await.body;
    let column = board
        .split(r#"data-action="new-issue" data-column-id=""#)
        .nth(1)
        .and_then(|rest| rest.split('"').next())
        .and_then(|id| id.parse::<i64>().ok())
        .expect("every column has a + button");
    // One dialog behind every "+", with each field an issue is created with.
    assert_eq!(board.matches(r#"data-form="add-issue""#).count(), 1);
    for name in [
        "title",
        "description",
        "column_id",
        "type_id",
        "priority",
        "assignee_id",
        "initiative",
        "parent",
    ] {
        assert!(
            board.contains(&format!(r#"name="{name}""#)),
            "the dialog lacks {name}"
        );
    }
    // The filter matches on team and initiative, and labels once there are any.
    for rule in ["team", "initiative"] {
        assert!(
            board.contains(&format!(r#"data-rule="{rule}""#)),
            "the filter lacks {rule}"
        );
    }
    assert!(board.contains("data-initiative=") && board.contains("data-team="));

    // What the dialog sends; the answer's number is what the panel opens.
    let (status, made) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/issues",
            json!({"title": "fresh card", "column_id": column}),
        )
        .await;
    assert_eq!(status, 201, "{made}");
    let number = made["number"].as_i64().expect("the answer has a number");

    let fragment = get(server.addr, "/p/WEB/board", Some(&cookie)).await.body;
    assert!(
        fragment.contains(&format!(r#"class="card-link" href="/p/WEB/{number}""#)),
        "{fragment}"
    );
    let page = get(server.addr, &format!("/p/WEB/{number}"), Some(&cookie))
        .await
        .body;
    assert!(page.contains(&format!(r#"data-issue-number="{number}""#)));
    assert!(page.contains("fresh card"));

    // Only teams are offered: the owner is reached through their own team, and
    // there is no context field.
    assert!(board.contains(r#"id="ni-team""#) && !board.contains(r#"name="context_id""#));
    assert!(!board.contains(r#"data-value="1" data-find="#), "{board}");
    let team: i64 = board
        .split(r#"" data-find=""#)
        .next()
        .and_then(|before| before.rsplit(r#"data-value=""#).next())
        .and_then(|id| id.parse().ok())
        .expect("the picker offers the owner's team");
    let (status, given) = server
        .api(
            &cookie,
            "PATCH",
            &format!("/projects/WEB/issues/{number}"),
            json!({"assignee_id": team}),
        )
        .await;
    assert_eq!(status, 200, "{given}");
    let page = get(server.addr, &format!("/p/WEB/{number}"), Some(&cookie))
        .await
        .body;
    assert!(page.contains("Aurora runs nothing for this card"), "{page}");
    assert!(page.contains("people-brief") && page.contains(r#"id="f-team""#));
    let board = get(server.addr, "/p/WEB", Some(&cookie)).await.body;
    assert!(board.contains(&format!(r#"data-team="{team}""#)));
    assert!(board.contains(r#"class="team-chip""#) && board.contains("Aurora runs nothing"));

    let js = get(server.addr, "/assets/app.js", None).await.body;
    for needle in [
        "refreshBoard(true).then(function () { openNewCard(made.number); })",
        "panelCard || commandOpen()",
        "openPanel(String(number), '/p/'",
    ] {
        assert!(js.contains(needle), "app.js lacks {needle}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn comments_fragment_needs_a_session_and_renders_the_list_alone() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;
    comment(&server, &cookie, "fragment text", None).await;

    let resp = get(server.addr, "/p/WEB/1/comments", Some(&cookie)).await;
    assert_eq!(resp.status, 200);
    assert!(resp.body.starts_with("<section"), "{}", resp.body);
    assert!(resp.body.contains(r#"id="comments""#));
    assert!(resp.body.contains("fragment text"));
    assert!(!resp.body.contains("<html"));
    assert_eq!(resp.header("cache-control"), Some("no-store"));

    // The script refreshes with the CSRF header: no cookie is a plain 401, no redirect.
    let resp = send(
        server.addr,
        "GET",
        "/p/WEB/1/comments",
        &[("X-Requested-With", "aurora")],
        "",
    )
    .await;
    assert_eq!(resp.status, 401);
    let resp = get(server.addr, "/p/WEB/1/comments", None).await;
    assert_eq!(resp.status, 303);
    assert_eq!(
        get(server.addr, "/p/WEB/99/comments", Some(&cookie))
            .await
            .status,
        404
    );
    assert_eq!(
        get(server.addr, "/p/NOPE/1/comments", Some(&cookie))
            .await
            .status,
        404
    );

    // The script knows the forms and refreshes the fragment on comment events.
    let js = get(server.addr, "/assets/app.js", None).await.body;
    for needle in [
        "'add-comment'",
        "'add-reply'",
        "'edit-comment'",
        "/comments'",
        "comment.",
    ] {
        assert!(js.contains(needle), "app.js lacks {needle}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn stream_reports_comment_events_for_the_issue() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;
    let mut sse = Sse::open(server.addr, "/events/stream?project=WEB", &cookie, None).await;
    let id = comment(&server, &cookie, "live", None).await;
    sse.read_until("comment.created").await;
    let (status, _) = server
        .api(
            &cookie,
            "PATCH",
            &format!("/projects/WEB/comments/{id}"),
            json!({"body": "live, edited"}),
        )
        .await;
    assert_eq!(status, 200);
    sse.read_until("comment.edited").await;
    let events = sse.events();
    assert_eq!(events[0]["kind"], "comment.created");
    assert_eq!(
        events[0]["entity_kind"], "issue",
        "the page reacts to its own issue's events"
    );
    assert_eq!(events[0]["entity_id"], 1);
    assert!(
        !sse.seen.contains("live, edited"),
        "the stream carries no comment text"
    );
    server.shutdown().await;
}

// ---- initiatives ----

/// Creates an initiative in WEB and returns its id.
async fn initiative(server: &Server, cookie: &str, body: Value) -> i64 {
    let (status, made) = server
        .api(cookie, "POST", "/projects/WEB/initiatives", body)
        .await;
    assert_eq!(status, 201, "{made}");
    made["id"].as_i64().unwrap()
}

async fn assign(server: &Server, cookie: &str, number: i64, initiative: i64) {
    let (status, issue) = server
        .api(
            cookie,
            "PATCH",
            &format!("/projects/WEB/issues/{number}"),
            json!({ "initiative": initiative }),
        )
        .await;
    assert_eq!(status, 200, "{issue}");
}

async fn done_column(server: &Server, cookie: &str) -> i64 {
    let (_, columns) = server
        .api(cookie, "GET", "/projects/WEB/columns", Value::Null)
        .await;
    columns
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["state_type"] == "completed")
        .unwrap()["id"]
        .as_i64()
        .unwrap()
}

#[tokio::test]
async fn initiatives_page_lists_progress_health_and_a_create_form() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    let numbers = seed(&server, &cookie).await;

    // Nothing yet: an empty state, the form and the nav link are there.
    let resp = get(server.addr, "/p/WEB/initiatives", Some(&cookie)).await;
    assert_eq!(resp.status, 200);
    assert!(resp.body.contains("No initiatives yet"));
    assert!(resp.body.contains(r#"data-page="initiatives""#));
    assert!(resp.body.contains(r#"data-form="new-initiative""#));
    assert!(resp.body.contains(r#"name="target_date" type="date""#));
    assert!(resp.body.contains(r#"href="/p/WEB/initiatives""#));
    let board = get(server.addr, "/p/WEB", Some(&cookie)).await;
    let sidebar = &board.body[..index_of(&board.body, "<main")];
    assert!(
        sidebar.contains(r#"href="/p/WEB/initiatives""#)
            && sidebar.contains(r#"<span class="rail-name">Initiatives</span>"#),
        "the sidebar links to the initiatives"
    );

    let launch = initiative(
        &server,
        &cookie,
        json!({"name": "Launch", "status": "active", "target_date": "2999-01-01"}),
    )
    .await;
    let evil = initiative(&server, &cookie, json!({"name": "<b>Evil</b> \"one\""})).await;
    assign(&server, &cookie, numbers[0], launch).await;
    assign(&server, &cookie, numbers[1], launch).await;
    let done = done_column(&server, &cookie).await;
    let (status, _) = server
        .api(
            &cookie,
            "POST",
            &format!("/projects/WEB/issues/{}/move", numbers[0]),
            json!({ "column_id": done }),
        )
        .await;
    assert_eq!(status, 200);

    let resp = get(server.addr, "/p/WEB/initiatives", Some(&cookie)).await;
    assert_eq!(resp.status, 200);
    let body = &resp.body;
    assert_eq!(resp.header("cache-control"), Some("no-store"));
    assert!(body.contains(&format!(r#"href="/p/WEB/initiatives/{launch}""#)));
    assert!(body.contains("1 of 2 cards"), "{body}");
    assert!(body.contains(r#"aria-valuenow="50" data-value="50""#));
    assert!(body.contains("0 of 0 cards"));
    assert!(body.contains("Target 2999-01-01"));
    assert!(body.contains("No target date"));
    // Health is in words, not only a colour.
    assert!(body.contains(r#"data-health="on_track""#), "{body}");
    assert!(body.contains("On track"));
    assert!(body.contains("No health signal"));
    assert!(body.contains(r#"data-status="active""#));
    assert!(
        index_of(body, "Launch") < index_of(body, "Evil"),
        "creation order"
    );

    // Escaping, and no inline script or style.
    assert!(body.contains("&lt;b&gt;Evil&lt;/b&gt; &quot;one&quot;"));
    assert!(!body.contains("<b>Evil"));
    assert!(!body.contains(" style="));
    assert!(!body.contains("<style"));
    assert_eq!(body.matches("<script").count(), 4);
    let _ = evil;

    // The list fragment on its own, behind the session.
    let frag = get(server.addr, "/p/WEB/initiatives/list", Some(&cookie)).await;
    assert_eq!(frag.status, 200);
    assert!(frag.body.starts_with("<section"), "{}", frag.body);
    assert!(frag.body.contains(r#"id="initiative-list""#));
    assert!(frag.body.contains("1 of 2 cards"));
    assert!(!frag.body.contains("<html"));
    assert_eq!(
        get(server.addr, "/p/WEB/initiatives/list", None)
            .await
            .status,
        303
    );
    let resp = send(
        server.addr,
        "GET",
        "/p/WEB/initiatives/list",
        &[("X-Requested-With", "aurora")],
        "",
    )
    .await;
    assert_eq!(resp.status, 401);
    assert_eq!(
        get(server.addr, "/p/WEB/initiatives", None).await.status,
        303
    );
    assert_eq!(
        get(server.addr, "/p/NOPE/initiatives", Some(&cookie))
            .await
            .status,
        404
    );
    server.shutdown().await;
}

#[tokio::test]
async fn initiative_page_adds_issues_and_documents_and_its_states_agree() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;
    let id = initiative(
        &server,
        &cookie,
        json!({"name": "Offline", "status": "proposed"}),
    )
    .await;
    let path = format!("/p/WEB/initiatives/{id}");
    let api = format!("/projects/WEB/initiatives/{id}");
    let (status, made) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/documents",
            json!({"title": "Plan"}),
        )
        .await;
    assert_eq!(status, 201, "{made}");
    let (status, made) = server
        .api(
            &cookie,
            "POST",
            &format!("{api}/requirements"),
            json!({"kind": "must", "text": "Works offline"}),
        )
        .await;
    assert_eq!(status, 201, "{made}");
    let (status, made) = server
        .api(&cookie, "POST", &format!("{api}/approve"), json!({}))
        .await;
    assert_eq!(status, 200, "{made}");

    // The step after approval is taken on the page.
    let body = get(server.addr, &path, Some(&cookie)).await.body;
    assert!(body.contains("Next: add cards"), "{body}");
    for wanted in [
        r#"data-action="new-issue""#,
        r#"data-form="add-issue""#,
        r#"data-form="initiative-add-issues""#,
        r#"data-form="new-document""#,
        r#"data-form="initiative-add-documents""#,
    ] {
        assert!(body.contains(wanted), "{wanted}: {body}");
    }
    // A new issue starts on this initiative.
    assert!(body.contains(&format!(r#"name="initiative" value="{id}""#)));

    // A sketch again: the earlier approval no longer counts.
    let (status, made) = server
        .api(&cookie, "PATCH", &api, json!({"status": "proposed"}))
        .await;
    assert_eq!(status, 200, "{made}");
    let body = get(server.addr, &path, Some(&cookie)).await.body;
    assert!(body.contains("Next: approve this sketch"), "{body}");
    assert!(body.contains(", not approved"), "{body}");

    // Done says what was left open.
    let (status, made) = server
        .api(&cookie, "PATCH", &api, json!({"status": "completed"}))
        .await;
    assert_eq!(status, 200, "{made}");
    let body = get(server.addr, &path, Some(&cookie)).await.body;
    assert!(body.contains("Still open: 1 requirement."), "{body}");
    assert!(!body.contains("Nothing is left to do"), "{body}");
    server.shutdown().await;
}

#[tokio::test]
async fn initiative_page_has_editable_fields_progress_and_its_issues() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    let numbers = seed(&server, &cookie).await;
    let id = initiative(
        &server,
        &cookie,
        json!({
            "name": "Ship <it>",
            "description": "</textarea><script>alert(2)</script>\nline two",
            "status": "paused",
            "target_date": "2031-02-03"
        }),
    )
    .await;
    assign(&server, &cookie, numbers[0], id).await;
    assign(&server, &cookie, numbers[2], id).await;
    assign(&server, &cookie, numbers[1], id).await;
    let (status, _) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/issues/2/archive",
            Value::Null,
        )
        .await;
    assert_eq!(status, 200);
    let done = done_column(&server, &cookie).await;
    server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/issues/3/move",
            json!({ "column_id": done }),
        )
        .await;

    let resp = get(
        server.addr,
        &format!("/p/WEB/initiatives/{id}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(resp.status, 200);
    let body = &resp.body;
    assert!(body.contains(r#"data-page="initiative""#));
    assert!(body.contains(&format!(r#"data-initiative-id="{id}""#)));
    assert!(body.contains(r#"data-form="initiative-edit""#));
    assert!(body.contains(r#"data-field="target_date""#));
    assert!(body.contains(r#"type="date" value="2031-02-03""#));
    // The stage it has is named; the menu and the next step offer the others.
    assert!(body.contains("<strong>Paused</strong>"), "{body}");
    assert!(body.contains(r#"data-status="active""#));
    assert!(!body.contains(r#"data-status="paused""#));
    assert!(body.contains(r#"data-action="delete-initiative""#));

    // Progress counts the two live issues (one done); the archived one is out.
    assert!(body.contains("1 of 2 done"), "{body}");
    assert!(body.contains(r#"aria-label="1 done, 1 not started""#));
    assert!(body.contains(r#"href="/p/WEB/1""#));
    assert!(body.contains(r#"href="/p/WEB/3""#));
    assert!(
        !body.contains(r#"href="/p/WEB/2""#),
        "archived issues are not listed"
    );
    assert!(body.contains(r#"data-state="completed""#));
    assert!(body.contains(r#"href="/p/WEB/initiatives""#));

    // Escaping.
    assert!(body.contains("Ship &lt;it&gt;"));
    assert!(!body.contains("Ship <it>"));
    assert!(body.contains("&lt;/textarea&gt;&lt;script&gt;alert(2)&lt;/script&gt;"));
    assert_eq!(body.matches("<script").count(), 4);
    assert!(!body.contains(" style="));

    // An empty initiative says so and offers no broken bar.
    let empty = initiative(&server, &cookie, json!({"name": "Empty"})).await;
    let resp = get(
        server.addr,
        &format!("/p/WEB/initiatives/{empty}"),
        Some(&cookie),
    )
    .await;
    assert!(resp.body.contains("No cards yet"));
    assert!(!resp.body.contains("ini-bar"));

    // Unknown ids, and ids of other projects, are 404 pages.
    for path in [
        format!("/p/WEB/initiatives/{}", id + 100),
        format!("/p/NOPE/initiatives/{id}"),
    ] {
        assert_eq!(
            get(server.addr, &path, Some(&cookie)).await.status,
            404,
            "{path}"
        );
    }
    let (status, _) = server
        .api(
            &cookie,
            "POST",
            "/projects",
            json!({"key": "OTH", "name": "Other"}),
        )
        .await;
    assert_eq!(status, 201);
    assert_eq!(
        get(
            server.addr,
            &format!("/p/OTH/initiatives/{id}"),
            Some(&cookie)
        )
        .await
        .status,
        404
    );
    server.shutdown().await;
}

#[tokio::test]
async fn issue_page_picks_the_initiative_and_the_board_and_activity_show_it() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    let numbers = seed(&server, &cookie).await;
    let id = initiative(&server, &cookie, json!({"name": "Launch <1>"})).await;
    initiative(&server, &cookie, json!({"name": "Other one"})).await;

    // Unassigned: the select offers none and both initiatives, none selected.
    let resp = get(server.addr, "/p/WEB/1", Some(&cookie)).await;
    let body = &resp.body;
    assert!(body.contains(r#"id="f-initiative""#));
    assert!(body.contains(r#"data-field="initiative""#));
    assert!(
        body.contains(r#"<option value="" selected>None</option>"#),
        "{body}"
    );
    assert!(body.contains(&format!(
        r#"<option value="{id}">Launch &lt;1&gt; (planned)</option>"#
    )));
    assert!(body.contains("Other one (planned)"));

    assign(&server, &cookie, numbers[0], id).await;
    let resp = get(server.addr, "/p/WEB/1", Some(&cookie)).await;
    assert!(
        resp.body.contains(&format!(
            r#"<option value="{id}" selected>Launch &lt;1&gt; (planned)</option>"#
        )),
        "{}",
        resp.body
    );
    assert!(resp.body.contains(r#"<option value="">None</option>"#));
    // The activity names the initiative.
    assert!(resp.body.contains("initiative: none"), "{}", resp.body);
    assert!(resp.body.contains("Launch &lt;1&gt;"));
    let frag = get(server.addr, "/p/WEB/1/activity", Some(&cookie)).await;
    assert!(frag.body.contains("initiative: none"));

    // The board card carries a chip.
    let board = get(server.addr, "/p/WEB/board", Some(&cookie)).await;
    assert!(board.body.contains("chip-initiative"), "{}", board.body);
    assert!(board.body.contains("Launch &lt;1&gt;"));
    assert_eq!(board.body.matches("chip-initiative").count(), 1);

    // The script saves the field with PATCH and knows the initiative pages.
    let js = get(server.addr, "/assets/app.js", None).await.body;
    for needle in [
        "field === 'initiative'",
        "'new-initiative'",
        "delete-initiative",
        "/initiatives",
        "/list'",
        "swapInitiative",
        "initiativeId",
        "initiative.deleted",
        "page === 'initiatives'",
    ] {
        assert!(js.contains(needle), "app.js lacks {needle}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn stream_reports_initiative_and_issue_events() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    let numbers = seed(&server, &cookie).await;
    let mut sse = Sse::open(server.addr, "/events/stream?project=WEB", &cookie, None).await;

    let id = initiative(&server, &cookie, json!({"name": "Live"})).await;
    sse.read_until("initiative.created").await;
    assign(&server, &cookie, numbers[0], id).await;
    sse.read_until("issue.updated").await;
    let (status, _) = server
        .api(
            &cookie,
            "PATCH",
            &format!("/projects/WEB/initiatives/{id}"),
            json!({"status": "active"}),
        )
        .await;
    assert_eq!(status, 200);
    sse.read_until("initiative.updated").await;
    let (status, _) = server
        .api(
            &cookie,
            "DELETE",
            &format!("/projects/WEB/initiatives/{id}"),
            Value::Null,
        )
        .await;
    assert_eq!(status, 204);
    sse.read_until("initiative.deleted").await;

    let events = sse.events();
    let created = events
        .iter()
        .find(|e| e["kind"] == "initiative.created")
        .unwrap();
    // The page reacts to events whose entity is its initiative, or an issue.
    assert_eq!(created["entity_kind"], "initiative");
    assert_eq!(created["entity_id"], id);
    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    assert_eq!(
        kinds,
        [
            "initiative.created",
            "issue.updated",
            "initiative.updated",
            "issue.updated",
            "initiative.deleted"
        ]
    );
    assert_eq!(events[1]["entity_kind"], "issue");
    assert!(!sse.seen.contains("Live"), "the stream carries no names");
    server.shutdown().await;
}

// ---- documents ----

async fn document(server: &Server, cookie: &str, body: Value) -> i64 {
    let (status, made) = server
        .api(cookie, "POST", "/projects/WEB/documents", body)
        .await;
    assert_eq!(status, 201, "{made}");
    made["id"].as_i64().unwrap()
}

#[tokio::test]
async fn documents_pages_list_a_tree_render_safely_and_show_history() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;

    // Empty: the empty state, the form and the nav link.
    let resp = get(server.addr, "/p/WEB/documents", Some(&cookie)).await;
    assert_eq!(resp.status, 200);
    assert!(resp.body.contains("No documents yet"));
    assert!(resp.body.contains(r#"data-page="documents""#));
    assert!(resp.body.contains(r#"data-form="new-document""#));
    assert!(resp.body.contains(r#"href="/p/WEB/documents""#));

    let hostile = "# Heading\n\n<script>alert(1)</script>\n\n[bad](javascript:alert(1)) \
                   [good](https://example.com) ![pic](https://example.com/x.png)\n\n\
                   <img src=x onerror=alert(2)>";
    let top = document(
        &server,
        &cookie,
        json!({"title": "<img src=x onerror=alert(3)>", "body": hostile}),
    )
    .await;
    let child = document(
        &server,
        &cookie,
        json!({"title": "Child doc", "parent": top}),
    )
    .await;

    // The tree: both titles, the child indented one level, the title escaped.
    let resp = get(server.addr, "/p/WEB/documents", Some(&cookie)).await;
    assert!(
        resp.body
            .contains(&format!(r#"href="/p/WEB/documents/{top}""#))
    );
    assert!(resp.body.contains(r#"data-depth="0""#));
    assert!(resp.body.contains(r#"data-depth="1""#));
    assert!(resp.body.contains("&lt;img src=x onerror=alert(3)&gt;"));
    assert!(!resp.body.contains("<img src=x"));
    // The page opens the new-document dialog with the parent from the query.
    let resp = get(
        server.addr,
        &format!("/p/WEB/documents?parent={child}"),
        Some(&cookie),
    )
    .await;
    assert!(
        resp.body.contains(&format!(r#"data-parent="{child}""#)),
        "{}",
        resp.body
    );
    assert!(resp.body.contains(&format!(r#"data-value="{child}""#)));

    // The document page: rendered, escaped, with the editor and its revision.
    let page = get(
        server.addr,
        &format!("/p/WEB/documents/{top}"),
        Some(&cookie),
    )
    .await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains(r#"data-page="document""#));
    assert!(page.body.contains(&format!(r#"data-document-id="{top}""#)));
    assert!(page.body.contains(r#"id="doc""#));
    assert!(page.body.contains(r#"data-revision="1""#));
    assert!(page.body.contains(r#"data-form="save-document""#));
    assert!(page.body.contains("<h1>Heading</h1>"));
    assert!(page.body.contains("https://example.com"));
    assert_eq!(
        page.body.matches("<script").count(),
        4,
        "only the four asset scripts: {}",
        page.body
    );
    // The editor's textarea holds the source as escaped text; the rendered part has no such address.
    let rendered = &page.body[index_of(&page.body, r#"id="doc-body""#)
        ..index_of(&page.body, r#"<form id="doc-editor""#)];
    assert!(!rendered.contains("javascript:"), "{rendered}");
    assert!(!page.body.contains("<img"), "no image is ever loaded");
    assert!(!page.body.contains("onerror=alert(2)>"), "{}", page.body);
    assert!(page.body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(page.body.contains(r#"id="doc-tab-preview""#));
    // The sub-document is listed, and the crumbs of the child lead back to the parent.
    assert!(page.body.contains("Child doc"));
    let page_child = get(
        server.addr,
        &format!("/p/WEB/documents/{child}"),
        Some(&cookie),
    )
    .await;
    assert!(
        page_child
            .body
            .contains(&format!(r#"href="/p/WEB/documents/{top}""#))
    );

    // Edit twice, restore the first revision: history lists all four, newest first.
    for text in ["two", "three"] {
        let (status, _) = server
            .api(
                &cookie,
                "PATCH",
                &format!("/projects/WEB/documents/{child}"),
                json!({"body": text}),
            )
            .await;
        assert_eq!(status, 200);
    }
    let (status, _) = server
        .api(
            &cookie,
            "POST",
            &format!("/projects/WEB/documents/{child}/restore"),
            json!({"revision": 2}),
        )
        .await;
    assert_eq!(status, 200);
    let history = get(
        server.addr,
        &format!("/p/WEB/documents/{child}/history"),
        Some(&cookie),
    )
    .await;
    assert_eq!(history.status, 200);
    let newest = index_of(&history.body, "Revision 4");
    let oldest = index_of(&history.body, "Revision 1");
    assert!(newest < oldest, "newest first");
    assert!(history.body.contains("restored from 2"));
    assert!(history.body.contains("current"));

    // A past revision has a restore button; the current one does not.
    let old = get(
        server.addr,
        &format!("/p/WEB/documents/{child}/history/2"),
        Some(&cookie),
    )
    .await;
    assert_eq!(old.status, 200);
    assert!(old.body.contains(r#"data-action="restore-revision""#));
    assert!(old.body.contains(r#"data-revision="2""#));
    assert!(old.body.contains(r#"data-base-revision="4""#));
    assert!(old.body.contains("two"));
    let current = get(
        server.addr,
        &format!("/p/WEB/documents/{child}/history/4"),
        Some(&cookie),
    )
    .await;
    assert!(!current.body.contains(r#"data-action="restore-revision""#));
    assert_eq!(
        get(
            server.addr,
            &format!("/p/WEB/documents/{child}/history/99"),
            Some(&cookie)
        )
        .await
        .status,
        404
    );
    assert_eq!(
        get(server.addr, "/p/WEB/documents/9999", Some(&cookie))
            .await
            .status,
        404
    );
    server.shutdown().await;
}

#[tokio::test]
async fn document_fragments_need_a_session_and_issue_and_initiative_pages_list_documents() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    let numbers = seed(&server, &cookie).await;
    let id = document(
        &server,
        &cookie,
        json!({"title": "Spec <b>", "body": "text"}),
    )
    .await;
    let initiative_id = initiative(&server, &cookie, json!({"name": "Launch"})).await;
    for target in [
        json!({"issue": numbers[0]}),
        json!({"initiative": initiative_id}),
    ] {
        let (status, link) = server
            .api(
                &cookie,
                "POST",
                &format!("/projects/WEB/documents/{id}/links"),
                target,
            )
            .await;
        assert_eq!(status, 201, "{link}");
    }

    for path in [
        "/p/WEB/documents/list".to_string(),
        format!("/p/WEB/documents/{id}/content"),
    ] {
        let resp = get(server.addr, &path, Some(&cookie)).await;
        assert_eq!(resp.status, 200, "{path}");
        assert!(!resp.body.contains("<html"), "{path}");
        assert_eq!(resp.header("cache-control"), Some("no-store"));
        let anonymous = send(
            server.addr,
            "GET",
            &path,
            &[("X-Requested-With", "aurora")],
            "",
        )
        .await;
        assert_eq!(anonymous.status, 401, "{path}");
        assert_eq!(get(server.addr, &path, None).await.status, 303, "{path}");
    }
    let fragment = get(
        server.addr,
        &format!("/p/WEB/documents/{id}/content"),
        Some(&cookie),
    )
    .await;
    assert!(
        fragment.body.starts_with(r#"<div id="doc""#),
        "{}",
        fragment.body
    );

    // Both sides show the link, with the title escaped and an unlink button.
    for path in [
        format!("/p/WEB/{}", numbers[0]),
        format!("/p/WEB/initiatives/{initiative_id}"),
    ] {
        let resp = get(server.addr, &path, Some(&cookie)).await;
        assert_eq!(resp.status, 200, "{path}");
        assert!(resp.body.contains("Documents"), "{path}");
        assert!(
            resp.body
                .contains(&format!(r#"href="/p/WEB/documents/{id}""#)),
            "{path}"
        );
        assert!(resp.body.contains("Spec &lt;b&gt;"), "{path}");
        assert!(!resp.body.contains("Spec <b>"), "{path}");
        assert!(
            resp.body.contains(r#"data-action="remove-doc-link""#),
            "{path}"
        );
    }
    let doc_page = get(
        server.addr,
        &format!("/p/WEB/documents/{id}"),
        Some(&cookie),
    )
    .await;
    assert!(doc_page.body.contains(&format!("/p/WEB/{}", numbers[0])));
    assert!(
        doc_page
            .body
            .contains(&format!("/p/WEB/initiatives/{initiative_id}"))
    );
    assert!(doc_page.body.contains(r#"data-form="add-doc-link""#));

    // An archived document is not offered an editor or a link form.
    let (status, _) = server
        .api(
            &cookie,
            "POST",
            &format!("/projects/WEB/documents/{id}/archive"),
            Value::Null,
        )
        .await;
    assert_eq!(status, 200);
    let archived = get(
        server.addr,
        &format!("/p/WEB/documents/{id}"),
        Some(&cookie),
    )
    .await;
    assert!(archived.body.contains("archived"));
    assert!(!archived.body.contains(r#"data-form="save-document""#));
    assert!(!archived.body.contains(r#"data-form="add-doc-link""#));
    assert!(
        archived
            .body
            .contains(r#"data-action="unarchive-document""#)
    );
    server.shutdown().await;
}

#[tokio::test]
async fn stream_reports_document_events_for_the_document() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;
    let mut sse = Sse::open(server.addr, "/events/stream?project=WEB", &cookie, None).await;

    let id = document(
        &server,
        &cookie,
        json!({"title": "Live", "body": "secret words"}),
    )
    .await;
    sse.read_until("document.created").await;
    let (status, _) = server
        .api(
            &cookie,
            "PATCH",
            &format!("/projects/WEB/documents/{id}"),
            json!({"body": "other secret words"}),
        )
        .await;
    assert_eq!(status, 200);
    sse.read_until("document.updated").await;

    let events = sse.events();
    let created = events
        .iter()
        .find(|e| e["kind"] == "document.created")
        .unwrap();
    // The page reacts to events whose entity is its document.
    assert_eq!(created["entity_kind"], "document");
    assert_eq!(created["entity_id"], id);
    assert!(
        !sse.seen.contains("secret words"),
        "the stream carries no text"
    );
    server.shutdown().await;
}

// ---- search ----

fn enc(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b == b'-' {
                char::from(b).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

#[tokio::test]
async fn search_page_marks_matches_escapes_text_and_links_to_the_content() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;

    // Pages need a session; every signed-in page's top bar leads to the search.
    let resp = get(server.addr, "/search?q=first", None).await;
    assert_eq!(resp.status, 303);
    assert!(resp.header("location").unwrap().starts_with("/sign-in"));
    let board = get(server.addr, "/p/WEB", Some(&cookie)).await;
    assert!(board.body.contains(r#"href="/search""#));
    assert!(!board.body.contains(r#"id="search-q""#));
    let sign_in = get(server.addr, "/sign-in", None).await;
    assert!(!sign_in.body.contains(r#"href="/search""#));

    let (status, _) = server
        .api(
            &cookie,
            "PATCH",
            "/projects/WEB/issues/1",
            json!({"title": "Fix <b>flicker</b> now", "description": "the <script>alert(1)</script> flicker"}),
        )
        .await;
    assert_eq!(status, 200);
    let comment_id = comment(
        &server,
        &cookie,
        "a flicker <img src=x onerror=alert(1)> seen",
        None,
    )
    .await;
    let doc = document(
        &server,
        &cookie,
        json!({"title": "Flicker notes", "body": "how the flicker happens"}),
    )
    .await;

    // The empty page explains itself.
    let idle = get(server.addr, "/search", Some(&cookie)).await;
    assert_eq!(idle.status, 200);
    assert!(idle.body.contains("Type words to find"));
    assert!(idle.body.contains(r#"name="project""#));
    assert!(idle.body.contains(r#"name="kind""#));

    let found = get(server.addr, "/search?q=flicker", Some(&cookie)).await;
    assert_eq!(found.status, 200, "{}", found.body);
    // Matches are wrapped by the renderer; the text around them is escaped.
    assert!(found.body.contains("<mark>flicker</mark>"));
    assert!(found.body.contains("Fix &lt;b&gt;"));
    assert!(!found.body.contains("<b>flicker</b>"));
    assert!(!found.body.contains("<script>alert"));
    assert!(!found.body.contains("<img src=x"));
    assert!(found.body.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
    // Kind badges are text; the three kinds link to their pages.
    assert!(
        found
            .body
            .contains(r#"<span class="badge" data-variant="secondary">Card</span>"#)
    );
    assert!(
        found
            .body
            .contains(r#"<span class="badge" data-variant="secondary">Comment</span>"#)
    );
    assert!(
        found
            .body
            .contains(r#"<span class="badge" data-variant="secondary">Document</span>"#)
    );
    assert!(found.body.contains(r#"href="/p/WEB/1""#));
    assert!(
        found
            .body
            .contains(&format!(r#"href="/p/WEB/1#comment-{comment_id}""#))
    );
    assert!(
        found
            .body
            .contains(&format!(r#"href="/p/WEB/documents/{doc}""#))
    );
    assert!(found.body.contains("Results 1\u{2013}3 of 3"));
    // The search page's box keeps the text.
    assert!(found.body.contains(r#"value="flicker""#));

    // The issue page has the element the comment link points at.
    let issue = get(server.addr, "/p/WEB/1", Some(&cookie)).await;
    assert!(
        issue
            .body
            .contains(&format!(r#"id="comment-{comment_id}""#))
    );

    // Filters.
    let docs = get(
        server.addr,
        "/search?q=flicker&kind=document",
        Some(&cookie),
    )
    .await;
    assert!(docs.body.contains(&format!("/p/WEB/documents/{doc}")));
    assert!(!docs.body.contains(">Card</span>"));
    assert!(docs.body.contains(r#"<option value="document" selected>"#));
    let project = get(server.addr, "/search?q=flicker&project=WEB", Some(&cookie)).await;
    assert!(project.body.contains(r#"<option value="WEB" selected>"#));

    // Archived issues appear only when asked for, with a text label.
    let (status, _) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/issues/1/archive",
            Value::Null,
        )
        .await;
    assert_eq!(status, 200);
    let hidden = get(server.addr, "/search?q=fix&kind=issue", Some(&cookie)).await;
    assert!(hidden.body.contains("Nothing found"));
    let shown = get(
        server.addr,
        "/search?q=fix&kind=issue&include_archived=1",
        Some(&cookie),
    )
    .await;
    assert!(
        shown
            .body
            .contains(r#"<span class="badge" data-variant="destructive">Archived</span>"#)
    );
    assert!(shown.body.contains("Archived"));
    assert!(shown.body.contains("checked"));

    // The script opens the command search on `/`.
    let js = get(server.addr, "/assets/app.js", None).await.body;
    assert!(js.contains("event.key !== '/'"));
    server.shutdown().await;
}

#[tokio::test]
async fn every_signed_in_page_carries_the_command_search_and_one_control_for_it() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;

    for path in [
        "/?list=1",
        "/dashboard",
        "/search",
        "/p/WEB",
        "/p/WEB/1",
        "/p/WEB/initiatives",
        "/p/WEB/999",
    ] {
        let body = get(server.addr, path, Some(&cookie)).await.body;
        // One control, a link to the search page, and no box beside it.
        assert_eq!(body.matches(r#"id="search-button""#).count(), 1, "{path}");
        assert!(
            body.contains(r#"href="/search" aria-keyshortcuts="Control+K Meta+K /""#),
            "{path}"
        );
        assert!(!body.contains(r#"id="search-q""#), "{path}");
        // The section's name is the part of the location that is never cut.
        if path.starts_with("/p/WEB") && path != "/p/WEB/999" {
            assert!(body.contains(r#"<li class="section">"#), "{path}");
            assert!(body.contains(r#"href="/p/WEB" title=""#), "{path}");
        }
        // The dialog is closed until the script opens it.
        assert_eq!(
            body.matches(r#"<dialog class="command-search" id="command-search" aria-label="Jump to a card or page">"#)
                .count(),
            1,
            "{path}"
        );
        assert!(body.contains(r#"for="command-q""#), "{path}");
        assert!(
            body.contains(r#"id="command-status" role="status""#),
            "{path}"
        );
    }
    let sign_in = get(server.addr, "/sign-in", None).await.body;
    assert!(!sign_in.contains("command-search"));
    assert!(!sign_in.contains("search-button"));

    let js = get(server.addr, "/assets/app.js", None).await.body;
    for needle in [
        "startCommandSearch();",
        "event.ctrlKey || event.metaKey",
        "toLowerCase() !== 'k'",
        "button.addEventListener('click'",
        "/api/v1/search?kind=issue&limit=8&q=",
        "$$('.rail nav a')",
        "ArrowDown",
        "ArrowUp",
        "span.textContent = part[1];",
    ] {
        assert!(js.contains(needle), "app.js lacks {needle}");
    }

    let css = get(server.addr, "/assets/app.css", None).await.body;
    for needle in [
        ".command-search[open]",
        ".top-crumbs li.section {\n  flex: none;",
        "width: min(620px, calc(100vw - 24px));",
        ".run-side .facts {\n  display: grid;",
        ".project-list a .key {\n  flex: none;",
        ".hit-title {\n  display: inline-block;",
    ] {
        assert!(
            css.replace("\r\n", "\n").contains(needle),
            "app.css lacks {needle}"
        );
    }
    server.shutdown().await;
}

#[tokio::test]
async fn search_page_has_empty_and_error_states_and_pages() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;

    let empty = get(server.addr, "/search?q=zzzz", Some(&cookie)).await;
    assert_eq!(empty.status, 200);
    assert!(empty.body.contains("Nothing found for"));
    // Reflected text is escaped wherever it appears.
    let nasty = get(
        server.addr,
        &format!("/search?q={}", enc("\"><script>x</script>")),
        Some(&cookie),
    )
    .await;
    assert_eq!(nasty.status, 200);
    assert!(!nasty.body.contains("<script>x"));
    assert!(nasty.body.contains("&lt;script&gt;x&lt;/script&gt;"));

    let words = get(server.addr, "/search?q=%2A%2A", Some(&cookie)).await;
    assert_eq!(words.status, 422);
    assert!(words.body.contains(r#"role="alert""#));
    assert!(words.body.contains("empty query"));
    let project = get(server.addr, "/search?q=first&project=NOPE", Some(&cookie)).await;
    assert_eq!(project.status, 404);
    assert!(project.body.contains("no such project"));
    let kind = get(server.addr, "/search?q=first&kind=bogus", Some(&cookie)).await;
    assert_eq!(kind.status, 422);
    let long = get(
        server.addr,
        &format!("/search?q={}", "a".repeat(250)),
        Some(&cookie),
    )
    .await;
    assert_eq!(long.status, 422);
    // A page number that is not one is the first page.
    let odd = get(server.addr, "/search?q=first&page=abc", Some(&cookie)).await;
    assert_eq!(odd.status, 200);
    assert!(odd.body.contains("Results 1"));

    for i in 0..25 {
        let (status, _) = server
            .api(
                &cookie,
                "POST",
                "/projects/WEB/issues",
                json!({"title": format!("pageword {i}")}),
            )
            .await;
        assert_eq!(status, 201);
    }
    let first = get(server.addr, "/search?q=pageword", Some(&cookie)).await;
    assert_eq!(
        first
            .body
            .matches(r#"class="search-hit surface-card""#)
            .count(),
        20
    );
    assert!(first.body.contains("Results 1\u{2013}20 of 25"));
    assert!(
        first
            .body
            .contains(r#"href="/search?q=pageword&amp;page=2""#)
    );
    assert!(!first.body.contains(">Previous<"));
    let second = get(server.addr, "/search?q=pageword&page=2", Some(&cookie)).await;
    assert_eq!(
        second
            .body
            .matches(r#"class="search-hit surface-card""#)
            .count(),
        5
    );
    assert!(second.body.contains("Results 21\u{2013}25 of 25"));
    assert!(second.body.contains(">Previous<"));
    assert!(!second.body.contains(">Next<"));
    assert!(
        second
            .body
            .contains(r#"href="/search?q=pageword">Previous"#)
    );
    let past = get(server.addr, "/search?q=pageword&page=9", Some(&cookie)).await;
    assert_eq!(past.status, 200);
    assert!(past.body.contains("Nothing found"));
    server.shutdown().await;
}

#[tokio::test]
async fn shutdown_ends_open_streams_without_waiting_for_the_drain() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    let mut sse = Sse::open(server.addr, "/events/stream", &cookie, None).await;

    let started = std::time::Instant::now();
    let mut server = server;
    let _ = server.stop.take().unwrap().send(());
    let task = server.task.take().unwrap();
    // The drain limit is 10 s; a stream that ends on shutdown finishes far sooner.
    tokio::time::timeout(Duration::from_secs(4), task)
        .await
        .expect("shutdown must not wait for the open stream")
        .unwrap()
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(4));

    // The client sees the stream end (EOF), not a hang.
    let mut rest = Vec::new();
    let eof = tokio::time::timeout(Duration::from_secs(2), sse.stream.read_to_end(&mut rest)).await;
    assert!(eof.is_ok(), "the stream did not end");
}

/// The owner's Housekeeping panel: unknown folders are listed by
/// name, escaped, with the manual commands as text; nothing is removed.
#[tokio::test]
async fn the_teams_page_shows_the_housekeeping_panel_to_the_owner_and_escapes_names() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    let stray = server._dir.path().join("worktrees").join("a&b'c");
    std::fs::create_dir_all(&stray).unwrap();

    let anonymous = get(server.addr, "/settings/teams", None).await;
    assert_ne!(anonymous.status, 200, "needs a session");
    assert!(!anonymous.body.contains("Housekeeping"));

    let page = get(server.addr, "/settings/teams", Some(&cookie)).await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("Housekeeping"), "{}", page.body);
    assert!(
        page.body.contains("worktrees/a&amp;b'c"),
        "the name is escaped: {}",
        page.body
    );
    assert!(!page.body.contains("a&b'c"));
    assert!(
        page.body
            .contains("git -C &lt;repository&gt; worktree remove")
    );
    assert!(stray.is_dir(), "looking deletes nothing");
    server.shutdown().await;
}

#[tokio::test]
async fn pages_have_landmarks_unique_titles_and_mark_the_current_section() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;

    let paths = [
        "/?list=1",
        "/dashboard",
        "/runs",
        "/dashboards",
        "/settings/teams",
        "/p/WEB",
        "/p/WEB/documents",
        "/p/WEB/initiatives",
        "/p/WEB/workflows",
        "/p/WEB/settings/webhooks",
    ];
    let mut titles = Vec::new();
    for path in paths {
        let resp = get(server.addr, path, Some(&cookie)).await;
        assert_eq!(resp.status, 200, "{path}");
        let body = &resp.body;
        assert!(
            body.contains("<html lang=\"en\" data-theme=\"auto\" data-accent=\"pearl\">"),
            "{path}: lang"
        );
        assert!(body.contains("name=\"viewport\""), "{path}: viewport");
        assert!(body.contains("href=\"#main\""), "{path}: skip link");
        assert!(body.contains("<header") && body.contains("<nav") && body.contains("<main"));
        let start = index_of(body, "<title>") + "<title>".len();
        let end = index_of(body, "</title>");
        titles.push((path, body[start..end].to_string()));
    }
    for (i, (path, title)) in titles.iter().enumerate() {
        for (other, other_title) in &titles[i + 1..] {
            assert!(
                title != other_title || (*path == "/dashboard" && *other == "/dashboards"),
                "{path} and {other} share the title {title:?}"
            );
        }
    }

    for (path, link) in [
        ("/runs", "href=\"/runs\" aria-current=\"page\""),
        ("/p/WEB/documents", "/documents\" aria-current=\"page\""),
        ("/p/WEB/workflows", "/workflows\" aria-current=\"page\""),
        ("/p/WEB/initiatives", "/initiatives\" aria-current=\"page\""),
    ] {
        let resp = get(server.addr, path, Some(&cookie)).await;
        assert!(resp.body.contains(link), "{path}: {link}");
        // The rail and the phone menu each mark the one current entry; only one
        // of the two is shown at any width.
        assert_eq!(
            resp.body.matches("aria-current=\"page\"").count(),
            2,
            "{path}"
        );
    }
    // The settings window marks its section; the board behind it keeps its own.
    let resp = get(server.addr, "/p/WEB/settings/webhooks", Some(&cookie)).await;
    assert!(
        resp.body
            .contains("/settings/webhooks\" aria-current=\"page\"")
    );
    assert_eq!(resp.body.matches("aria-current=\"page\"").count(), 3);
    server.shutdown().await;
}

/// Asked for by its address the window comes on the board; the script asks for
/// the window alone and lays it over the page it is on.
#[tokio::test]
async fn project_settings_are_one_window_with_the_sections_a_person_may_use() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;
    let token = server
        .store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (name, kind, role) VALUES ('mia', 'human', 'member')",
                [],
            )?;
            let member = tx.last_insert_rowid();
            Ok(aurora_store::auth::open_session(tx, aurora_store::now_millis(), member)?.token)
        })
        .await
        .unwrap();
    let member = format!("aurora_session={token}");
    let sections = [
        ("general", false),
        ("columns", false),
        ("types", false),
        ("labels", false),
        ("teams", false),
        ("notes", true),
        ("repository", true),
        ("integration", true),
        ("approvers", false),
        ("webhooks", false),
    ];
    for (section, _) in sections {
        let path = format!("/p/WEB/settings/{section}");
        let whole = get(server.addr, &path, Some(&cookie)).await;
        assert_eq!(whole.status, 200, "{path}");
        assert!(whole.body.contains("id=\"project-window\""), "{path}");
        assert!(whole.body.contains("class=\"column surface-canvas\""));
        let alone = send(
            server.addr,
            "GET",
            &path,
            &[("Cookie", &cookie), ("X-Requested-With", "aurora")],
            "",
        )
        .await;
        assert_eq!(alone.status, 200, "{path}");
        assert!(alone.body.starts_with("<dialog class=\"window\""), "{path}");
        let current = format!("href=\"{path}\" aria-current=\"page\"");
        assert!(alone.body.contains(&current), "{path}");
    }
    for nothing in ["nope", "teams/99"] {
        let path = format!("/p/WEB/settings/{nothing}");
        assert_eq!(get(server.addr, &path, Some(&cookie)).await.status, 404);
    }

    // The notes, the repository and the integration are the owner's.
    let own = get(server.addr, "/p/WEB/settings", Some(&member)).await;
    assert_eq!(own.status, 200);
    for (section, owner_only) in sections {
        let path = format!("/p/WEB/settings/{section}");
        let link = own.body.contains(&format!("href=\"{path}\""));
        let status = get(server.addr, &path, Some(&member)).await.status;
        assert_eq!((link, status == 200), (!owner_only, !owner_only), "{path}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn the_cycle_pages_count_the_cards_and_offer_only_the_owner_its_actions() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    let numbers = seed(&server, &cookie).await;
    let token = server
        .store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (name, kind, role) VALUES ('mia', 'human', 'member')",
                [],
            )?;
            let member = tx.last_insert_rowid();
            Ok(aurora_store::auth::open_session(tx, aurora_store::now_millis(), member)?.token)
        })
        .await
        .unwrap();
    let member = format!("aurora_session={token}");
    let page = |path: &'static str, who: String| {
        let addr = server.addr;
        async move { get(addr, path, Some(&who)).await }
    };
    let (list, one) = ("/p/WEB/cycles", "/p/WEB/cycles/1");

    let empty = page(list, cookie.clone()).await.body;
    assert!(empty.contains("No cycles yet"), "{empty}");
    assert!(empty.contains(r#"data-form="new-cycle""#), "{empty}");

    let new = json!({"name": "First", "objective": "Ship it", "criteria": "Tests pass"});
    let (status, _) = server
        .api(&cookie, "POST", "/projects/WEB/cycles", new)
        .await;
    assert_eq!(status, 201);
    for number in &numbers[..2] {
        let path = format!("/projects/WEB/issues/{number}/cycle");
        let (status, _) = server
            .api(&cookie, "PUT", &path, json!({"cycle_id": 1}))
            .await;
        assert_eq!(status, 200);
    }
    let (_, columns) = server
        .api(&cookie, "GET", "/projects/WEB/columns", Value::Null)
        .await;
    let done = columns
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["state_type"] == "completed")
        .unwrap()["id"]
        .clone();
    let path = format!("/projects/WEB/issues/{}/move", numbers[0]);
    let (status, moved) = server
        .api(&cookie, "POST", &path, json!({"column_id": done}))
        .await;
    assert_eq!(status, 200, "{moved}");

    let counts = "1 of 2 cards done";
    let listed = page(list, cookie.clone()).await.body;
    assert!(listed.contains(r#"href="/p/WEB/cycles/1""#), "{listed}");
    assert!(listed.contains(counts), "{listed}");

    let shown = page(one, cookie.clone()).await.body;
    for part in [
        "Ship it",
        "Tests pass",
        "First</a>",
        "Second</a>",
        counts,
        r#"data-part="done" x="0" y="0" width="1""#,
        r#"data-state="open""#,
        r#"data-state="closed""#,
        r#"data-form="cycle-edit""#,
        r#"data-form="cycle-add-cards""#,
        r#"data-form="add-issue""#,
    ] {
        assert!(shown.contains(part), "{part}: {shown}");
    }
    assert!(!shown.contains("style="), "{shown}");

    let state = "/projects/WEB/cycles/1/state";
    let (status, refused) = server
        .api(&cookie, "POST", state, json!({"state": "open"}))
        .await;
    assert_eq!(status, 409, "{refused}");
    // What the script shows as the refusal.
    let words = refused["error"].as_str().unwrap();
    assert!(words.starts_with("The cycle cannot open."), "{words}");

    let (_, me) = server.api(&cookie, "GET", "/auth/me", Value::Null).await;
    let id = me["user"]["id"].as_i64().or_else(|| me["id"].as_i64());
    let team = json!({"assignee_id": id.expect("who I am"), "description": "Do it"});
    for number in &numbers[..2] {
        let path = format!("/projects/WEB/issues/{number}");
        let (status, card) = server.api(&cookie, "PATCH", &path, team.clone()).await;
        assert_eq!(status, 200, "{card}");
    }
    let (status, opened) = server
        .api(&cookie, "POST", state, json!({"state": "open"}))
        .await;
    assert_eq!(status, 200, "{opened}");
    // Off until it is switched on, and the page says what that means.
    let shown = page(one, cookie.clone()).await.body;
    for part in ["Nothing starts by itself", "Switch on the coordinator"] {
        assert!(shown.contains(part), "{part}: {shown}");
    }
    let theirs = page(one, member.clone()).await.body;
    assert!(theirs.contains("Nothing starts by itself"), "{theirs}");
    assert!(!theirs.contains("coordinator-state"), "{theirs}");
    for (switch, says) in [
        ("on", "It is on. 0 of 10 starts used today."),
        ("paused", "Resume the coordinator"),
    ] {
        let path = "/projects/WEB/coordinator";
        let (status, set) = server
            .api(&cookie, "PUT", path, json!({"state": switch}))
            .await;
        assert_eq!(status, 200, "{set}");
        let shown = page(one, cookie.clone()).await.body;
        assert!(shown.contains(says), "{says}: {shown}");
    }
    let shown = page(one, cookie.clone()).await.body;
    assert!(shown.contains(r#"data-state="paused""#), "{shown}");
    assert!(!shown.contains("are not started"), "{shown}");

    // A card of the open cycle cannot be emptied.
    let path = format!("/projects/WEB/issues/{}", numbers[1]);
    let (status, refused) = server
        .api(&cookie, "PATCH", &path, json!({"description": null}))
        .await;
    assert_eq!(status, 409, "{refused}");
    let words = refused["error"].as_str().unwrap();
    assert!(words.contains("write what to do"), "{words}");

    // An open cycle that stops meeting the rules says so.
    let new = json!({"title": "outside", "type_id": 1});
    let (status, outside) = server
        .api(&cookie, "POST", "/projects/WEB/issues", new)
        .await;
    assert_eq!(status, 201, "{outside}");
    let link = json!({"kind": "relates", "to": outside["number"]});
    let (status, linked) = server
        .api(&cookie, "POST", &format!("{path}/links"), link)
        .await;
    assert_eq!(status, 201, "{linked}");
    let shown = page(one, cookie.clone()).await.body;
    assert!(shown.contains("are not started"), "{shown}");
    assert!(shown.contains("in this cycle or done"), "{shown}");

    // Only one cycle is open at a time: the other one says which to close.
    let (status, _) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/cycles",
            json!({"name": "Second"}),
        )
        .await;
    assert_eq!(status, 201);
    let blocked = page("/p/WEB/cycles/2", cookie.clone()).await.body;
    assert!(blocked.contains("Pause or close it first."), "{blocked}");
    assert!(!blocked.contains(r#"data-state="open""#), "{blocked}");

    let theirs = page(one, member.clone()).await.body;
    assert!(theirs.contains("Ship it"), "{theirs}");
    for change in [
        r#"data-action="cycle-state""#,
        "data-form=\"cycle-",
        r#"data-form="add-issue""#,
    ] {
        assert!(!theirs.contains(change), "{change}: {theirs}");
    }
    assert!(!page(list, member).await.body.contains("new-cycle"));

    server
        .api(&cookie, "POST", state, json!({"state": "closed"}))
        .await;
    let closed = page(one, cookie.clone()).await.body;
    assert!(!closed.contains(r#"data-action="cycle-state""#), "{closed}");
    assert_eq!(page("/p/WEB/cycles/9", cookie).await.status, 404);
    server.shutdown().await;
}

/// On a phone the sidebar gives way to a menu that needs no script, and nothing on
/// a page is allowed to be wider than it. Whether a page really fits is seen
/// only in a browser; these are the rules and markup it rests on.
#[tokio::test]
async fn every_signed_in_page_has_the_rail_and_the_stylesheet_fits_it_to_a_phone() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;

    for path in [
        "/inbox",
        "/?list=1",
        "/dashboard",
        "/runs",
        "/dashboards",
        "/settings/teams",
        "/notifications",
        "/settings/appearance",
        "/settings/keys",
        "/settings/mcp",
        "/search?q=a",
        "/p/WEB",
        "/p/WEB/initiatives",
        "/p/WEB/cycles",
        "/p/WEB/documents",
        "/p/WEB/graph",
        "/p/WEB/settings/teams",
        "/p/WEB/workflows",
        "/p/WEB/settings/webhooks",
    ] {
        let resp = get(server.addr, path, Some(&cookie)).await;
        assert_eq!(resp.status, 200, "{path}");
        for part in [
            "content=\"width=device-width, initial-scale=1\"",
            "<div class=\"app\">",
            "<div class=\"rail\">",
        ] {
            assert!(resp.body.contains(part), "{path}: {part}");
        }
    }

    let css = get(server.addr, "/assets/app.css", None).await.body;
    let css = css.replace('\r', "");
    let phone = css
        .split_once("@media (max-width: 480px) {\n  .topbar {")
        .expect("the phone rules")
        .1;
    assert!(phone.contains(".user-menu summary"));
    // The rail gives way to the menu on phones; the menu is a `details`, so no
    // script is needed to reach a page.
    assert!(css.contains("  .rail {\n    display: none;"));
    assert!(css.contains(".nav-menu {\n    display: block;"));
    for rule in [
        "fieldset {\n  min-width: 0;\n}",
        "main pre {\n  max-width: 100%;\n  overflow: auto;\n}",
        ".app-main {\n  flex: 1;\n  min-width: 0;\n}",
    ] {
        assert!(css.contains(rule), "{rule}");
    }
    server.shutdown().await;
}

/// Every `href` in a piece of the page.
fn hrefs(html: &str) -> std::collections::BTreeSet<&str> {
    html.split(" href=\"")
        .skip(1)
        .filter_map(|rest| rest.split('"').next())
        .collect()
}

/// What the single top bar linked to before the sidebar replaced it, written
/// out so that a link cannot be dropped without notice.
#[tokio::test]
async fn the_sidebar_and_top_bar_keep_every_link_with_a_name_and_an_icon() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;

    let global = [
        "/",
        "/inbox",
        "/?list=1",
        "/dashboard",
        "/runs",
        "/dashboards",
        "/notifications",
        "/settings",
        "/settings/appearance",
        "/search",
    ];
    let project = [
        "/p/WEB",
        "/p/WEB/initiatives",
        "/p/WEB/cycles",
        "/p/WEB/documents",
        "/p/WEB/graph",
        "/p/WEB/workflows",
        "/p/WEB/validation",
        "/p/WEB/settings",
    ];
    for (path, in_project) in [("/dashboard", false), ("/p/WEB/settings/webhooks", true)] {
        let resp = get(server.addr, path, Some(&cookie)).await;
        let body = &resp.body;
        let shell = &body[index_of(body, "<body")..index_of(body, "<main")];
        let mut expected: std::collections::BTreeSet<&str> = global.into_iter().collect();
        if in_project {
            expected.extend(project);
        }
        // The skip link comes first, so it is first in the keyboard's order.
        expected.insert("#main");
        assert_eq!(hrefs(shell), expected, "{path}");
        assert!(index_of(shell, "href=\"#main\"") < index_of(shell, "class=\"rail\""));
        assert!(index_of(shell, "class=\"rail\"") < index_of(shell, "<header"));
        assert!(shell.contains(r#"id="search-button""#), "{path}: search");
        let main_nav = shell
            .split_once(r#"<nav class="main-nav""#)
            .unwrap()
            .1
            .split_once("</nav>")
            .unwrap()
            .0;
        assert!(
            main_nav.contains(r#"href="/?list=1""#),
            "{path}: All projects"
        );
        assert!(
            shell.contains(r#"data-action="sign-out""#),
            "{path}: sign out"
        );

        for link in shell.split("<a class=\"rail-link").skip(1) {
            let link = link.split("</a>").next().unwrap();
            assert!(link.contains(r#"aria-hidden="true""#), "{path}: {link}");
            let name = link.split("<span class=\"rail-name\">").nth(1);
            assert!(
                name.is_some_and(|n| !n.starts_with('<')),
                "{path}: a name in text: {link}"
            );
        }
        // One sidebar entry for each address but the skip link's, the search
        // and the user menu's Appearance.
        assert_eq!(
            shell.matches("<a class=\"rail-link").count(),
            expected.len() - 3,
            "{path}"
        );
    }
    for link in global.into_iter().chain(project) {
        let address = link.split('#').next().unwrap();
        let resp = get(server.addr, address, Some(&cookie)).await;
        assert!([200, 303].contains(&resp.status), "{link}: {}", resp.status);
    }
    server.shutdown().await;
}

#[tokio::test]
async fn the_old_context_addresses_lead_to_the_teams() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;
    let (status, context) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/contexts",
            json!({"name": "Rendering", "instructions": "Check the layout."}),
        )
        .await;
    assert_eq!(status, 201);
    let context_id = context["id"].as_i64().unwrap();
    let (status, agent) = server
        .api(
            &cookie,
            "POST",
            "/agents",
            json!({"name": "Builder", "command": "claude", "projects": ["WEB"]}),
        )
        .await;
    assert_eq!(status, 201);
    let (agent_id, team) = (
        agent["id"].as_i64().unwrap(),
        agent["user_id"].as_i64().unwrap(),
    );
    let section = "/p/WEB/settings/teams".to_string();
    let leads = async |old: &str, to: &str| {
        let moved = get(server.addr, old, Some(&cookie)).await;
        assert_eq!(moved.status, 303, "{old}");
        assert_eq!(moved.header("location"), Some(to), "{old}");
    };

    for old in [
        "/p/WEB/contexts",
        "/p/WEB/areas",
        "/p/WEB/settings/contexts",
        "/p/WEB/settings/contexts/new",
        "/p/WEB/settings/contexts/999",
        // An area no team holds is in the section itself.
        &format!("/p/WEB/settings/contexts/{context_id}"),
    ] {
        leads(old, &section).await;
    }

    let (status, given) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/contexts",
            json!({"name": "Held"}),
        )
        .await;
    assert_eq!(status, 201);
    let held = given["id"].as_i64().unwrap();
    server
        .store
        .write(move |tx| {
            tx.execute(
                "UPDATE project_context SET team_user_id = ?1 WHERE id = ?2",
                [team, held],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let window =
        format!("/settings/teams?team={team}&section=area-{held}#team-window-{team}/area-{held}");
    leads(&format!("/p/WEB/settings/contexts/{held}"), &window).await;
    leads(
        &format!("/p/WEB/settings/contexts?setup={held}&tab=agents"),
        &window,
    )
    .await;

    let team_page = format!("/settings/teams?team={team}");
    for old in ["", "/7", "/7/confirm/reset"] {
        leads(&format!("/agents/{agent_id}/contexts{old}"), &team_page).await;
    }
    let unknown = get(server.addr, "/p/NONE/settings/contexts", Some(&cookie)).await;
    assert_eq!(unknown.status, 404);
    server.shutdown().await;
}

#[tokio::test]
async fn mcp_setup_is_signed_in_and_shows_no_key() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    let anonymous = get(server.addr, "/mcp-setup", None).await;
    assert_eq!(anonymous.status, 303);
    assert!(
        anonymous
            .header("location")
            .unwrap()
            .starts_with("/sign-in")
    );

    let old = get(server.addr, "/mcp-setup", Some(&cookie)).await;
    assert_eq!(old.status, 303);
    assert_eq!(old.header("location").unwrap(), "/settings/mcp");
    let guide = get(server.addr, "/settings/mcp", Some(&cookie)).await;
    assert_eq!(guide.status, 200);
    assert!(!guide.body.contains(r#"href="/mcp-setup""#));
    for part in [
        r#"data-mcp-setup="http://localhost" data-mcp-browser-origin"#,
        r#"id="mcp-claude-heading""#,
        r#"id="mcp-apps-heading""#,
        r#"data-dialog="mcp-other" aria-controls="mcp-other""#,
        r#"data-form="mcp-key""#,
        r#"id="mcp-key-result" hidden"#,
        r#"data-copy="mcp-fresh-header""#,
        r#"data-copy="mcp-fresh-codex""#,
        "Visual Studio Code",
        "gemini mcp add --scope user --transport http aurora",
    ] {
        assert!(guide.body.contains(part), "missing {part}");
    }
    for old in ["AURORA_API_KEY", "mcp-create-key"] {
        assert!(!guide.body.contains(old), "{old} is gone");
    }
    assert!(!guide.body.contains("id=\"fresh-key\""));
    let (status, key) = server
        .api(
            &cookie,
            "POST",
            "/keys",
            json!({"name": "MCP client", "scope": "read"}),
        )
        .await;
    assert_eq!(status, 201);
    assert_eq!(key["scope"], "read");
    let secret = key["key"].as_str().unwrap();
    let refreshed = get(server.addr, "/settings/mcp", Some(&cookie)).await;
    assert!(!refreshed.body.contains(secret));
    server.shutdown().await;
}

/// The `<a class="dg-node" ...>` element of one issue in the dependency graph.
fn gnode<'a>(body: &'a str, key: &str, number: i64) -> &'a str {
    let marker = format!("href=\"/p/{key}/{number}\" transform");
    let at = index_of(body, &marker);
    let start = body[..at].rfind("<a ").unwrap();
    let end = at + body[at..].find("</a>").unwrap();
    &body[start..end]
}

/// Where a box sits from the left: its `translate(x y)`.
fn gnode_x(node: &str) -> i64 {
    let at = &node[index_of(node, "translate(") + 10..];
    at[..at.find(' ').unwrap()].parse().unwrap()
}

async fn link(server: &Server, cookie: &str, from: i64, to: i64) {
    let (status, body) = server
        .api(
            cookie,
            "POST",
            &format!("/projects/WEB/issues/{from}/links"),
            json!({"kind": "blocks", "to": to}),
        )
        .await;
    assert_eq!(status, 201, "{body}");
}

#[tokio::test]
async fn graph_page_draws_blockers_left_marks_ready_and_links_to_issues() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await; // WEB-1, WEB-2, WEB-3
    link(&server, &cookie, 1, 2).await;
    link(&server, &cookie, 2, 3).await;

    let resp = get(server.addr, "/p/WEB/graph", Some(&cookie)).await;
    assert_eq!(resp.status, 200, "{}", resp.body);
    let body = resp.body;
    assert!(body.contains(r#"<svg class="dg""#), "{body}");
    assert!(
        body.contains("3 cards · 2 links · <b class=\"dg-ready-count\">1 ready to start</b>"),
        "{body}"
    );
    let (a, b, c) = (
        gnode(&body, "WEB", 1),
        gnode(&body, "WEB", 2),
        gnode(&body, "WEB", 3),
    );
    assert!(gnode_x(a) < gnode_x(b) && gnode_x(b) < gnode_x(c));
    assert!(
        a.contains("data-s=\"ready\"") && a.contains(">Ready<"),
        "{a}"
    );
    assert!(
        b.contains("data-s=\"blocked\"") && b.contains(">Blocked<"),
        "{b}"
    );
    assert!(!c.contains("data-s=\"ready\""), "{c}");
    assert_eq!(body.matches("data-kind=\"open\"").count(), 2);
    assert!(body.contains("WEB-1 blocks WEB-2"));
    assert!(body.contains("Can start first"));
    assert!(body.contains("id=\"graph-issue\""), "the window of a card");
    assert!(body.contains("aria-current=\"page\""));
    assert!(!body.contains(" style="), "no inline style in the page");

    // A done blocker frees the next issue and is coloured as done.
    let (_, columns) = server
        .api(&cookie, "GET", "/projects/WEB/columns", Value::Null)
        .await;
    let started = columns[2]["id"].as_i64().unwrap();
    let done = columns[3]["id"].as_i64().unwrap();
    for (n, column) in [(1, done), (3, started)] {
        let (status, _) = server
            .api(
                &cookie,
                "POST",
                &format!("/projects/WEB/issues/{n}/move"),
                json!({"column_id": column}),
            )
            .await;
        assert_eq!(status, 200);
    }
    let body = get(server.addr, "/p/WEB/graph", Some(&cookie)).await.body;
    assert!(gnode(&body, "WEB", 1).contains("data-s=\"done\""));
    assert!(gnode(&body, "WEB", 2).contains("data-s=\"ready\""));
    assert!(gnode(&body, "WEB", 3).contains("data-s=\"started\""));
    // The arrow from a finished blocker is faint and says it no longer holds.
    assert!(body.contains("data-kind=\"faint\""));
    assert!(body.contains("WEB-1 blocked WEB-2"));

    let body = get(server.addr, "/p/WEB/graph?q=third", Some(&cookie))
        .await
        .body;
    assert!(body.contains("href=\"/p/WEB/3\"") && !body.contains("href=\"/p/WEB/2\""));
    let body = get(server.addr, "/p/WEB/graph?open=1", Some(&cookie))
        .await
        .body;
    assert!(!body.contains("href=\"/p/WEB/1\" transform") && body.contains("2 cards"));
    let body = get(
        server.addr,
        "/p/WEB/graph?q=nothing-like-this",
        Some(&cookie),
    )
    .await
    .body;
    assert!(body.contains("No cards match"));
    assert!(body.contains("Clear filters"));
    let resp = get(server.addr, "/p/WEB/graph?initiative=abc", Some(&cookie)).await;
    assert_eq!(resp.status, 200);

    let anon = get(server.addr, "/p/WEB/graph", None).await;
    assert_eq!(anon.status, 303);
    server.shutdown().await;
}

#[tokio::test]
async fn graph_page_escapes_titles_and_handles_empty_projects() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;
    let (status, _) = server
        .api(
            &cookie,
            "POST",
            "/projects/WEB/issues",
            json!({"title": "<script>alert(1)</script> & \"q\""}),
        )
        .await;
    assert_eq!(status, 201);
    link(&server, &cookie, 1, 4).await;
    let body = get(server.addr, "/p/WEB/graph", Some(&cookie)).await.body;
    assert!(!body.contains("<script>alert"), "{body}");
    assert!(body.contains("&lt;script&gt;alert(1)"), "{body}");

    let (status, _) = server
        .api(
            &cookie,
            "POST",
            "/projects",
            json!({"key": "EMP", "name": "Empty"}),
        )
        .await;
    assert_eq!(status, 201);
    let resp = get(server.addr, "/p/EMP/graph", Some(&cookie)).await;
    assert_eq!(resp.status, 200);
    assert!(resp.body.contains("No cards yet"));
    // The sidebar has icons of its own; no graph is drawn.
    assert!(!resp.body.contains(r#"<svg class="dg""#));
    let (status, graph) = server
        .api(
            &cookie,
            "GET",
            "/projects/EMP/dependency-graph",
            Value::Null,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        graph,
        json!({"nodes": [], "edges": [], "cycles": [], "truncated": false})
    );
    assert_eq!(
        get(server.addr, "/p/NOPE/graph", Some(&cookie))
            .await
            .status,
        404
    );
    server.shutdown().await;
}

#[tokio::test]
async fn graph_page_shows_a_cycle_instead_of_breaking() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;
    link(&server, &cookie, 1, 2).await;
    link(&server, &cookie, 2, 3).await;
    // The write path refuses this; an import could leave it.
    server
        .store
        .write(|tx| {
            tx.execute(
                "INSERT INTO issue_link (from_issue_id, to_issue_id, kind, created)
                 SELECT a.id, b.id, 'blocks', 1 FROM issue a, issue b
                 WHERE a.number = 3 AND b.number = 1 AND a.project_id = b.project_id",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let resp = get(server.addr, "/p/WEB/graph", Some(&cookie)).await;
    assert_eq!(resp.status, 200, "{}", resp.body);
    assert!(
        resp.body
            .contains("3 cards wait for each other, so none can start")
    );
    assert!(resp.body.contains("data-kind=\"loop\""));
    assert!(gnode(&resp.body, "WEB", 2).contains("data-s=\"loop\""));

    let (status, graph) = server
        .api(
            &cookie,
            "GET",
            "/projects/WEB/dependency-graph",
            Value::Null,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(graph["cycles"], json!([[1, 2, 3]]));
    server.shutdown().await;
}

#[tokio::test]
async fn graph_api_returns_nodes_and_edges() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    seed(&server, &cookie).await;
    link(&server, &cookie, 1, 2).await;
    let (status, graph) = server
        .api(
            &cookie,
            "GET",
            "/projects/WEB/dependency-graph",
            Value::Null,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(graph["edges"], json!([{"from": 1, "to": 2}]));
    assert_eq!(graph["truncated"], false);
    let nodes = graph["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 3);
    assert_eq!(
        nodes[1],
        json!({"number": 2, "identifier": "WEB-2", "title": "Second",
               "state_type": "backlog", "column": "Backlog", "initiative_id": null,
               "assignee": null, "layer": 1, "ready": false, "cyclic": false})
    );
    assert_eq!(nodes[0]["ready"], true);
    let (status, only) = server
        .api(
            &cookie,
            "GET",
            "/projects/WEB/dependency-graph?q=second&open=true",
            Value::Null,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(only["nodes"].as_array().unwrap().len(), 1);
    assert_eq!(only["nodes"][0]["ready"], false);
    let (status, _) = server
        .api(
            &cookie,
            "GET",
            "/projects/WEB/dependency-graph?open=maybe",
            Value::Null,
        )
        .await;
    assert_eq!(status, 422);
    server.shutdown().await;
}

#[tokio::test]
async fn the_card_picks_its_cycle_and_the_board_shows_and_filters_by_it() {
    let server = Server::start().await;
    let cookie = server.owner_cookie().await;
    let numbers = seed(&server, &cookie).await;
    let page = async |path: &str| get(server.addr, path, Some(&cookie)).await.body;

    // A project without cycles shows nothing about them.
    assert!(!page("/p/WEB/1").await.contains("f-cycle"));
    assert!(!page("/p/WEB").await.contains("filter-cycle"));

    let mut ids = Vec::new();
    for name in ["Alpha <1>", "Beta"] {
        let (status, made) = server
            .api(
                &cookie,
                "POST",
                "/projects/WEB/cycles",
                json!({"name": name}),
            )
            .await;
        assert_eq!(status, 201, "{made}");
        ids.push(made["id"].as_i64().unwrap());
    }
    let first = ids[0];
    let card = page("/p/WEB/1").await;
    assert!(
        card.contains(r#"<label for="f-cycle">Cycle</label>"#),
        "{card}"
    );
    assert!(card.contains(r#"data-field="cycle""#));
    assert!(card.contains(&format!(
        r#"<option value="{first}">Alpha &lt;1&gt; (planned)</option>"#
    )));

    let (status, issue) = server
        .api(
            &cookie,
            "PUT",
            &format!("/projects/WEB/issues/{}/cycle", numbers[0]),
            json!({ "cycle_id": first }),
        )
        .await;
    assert_eq!(status, 200, "{issue}");
    let card = page("/p/WEB/1").await;
    assert!(card.contains(&format!(r#"<option value="{first}" selected>"#)));
    assert!(card.contains("cycle: none → Alpha &lt;1&gt;"), "{card}");
    let board = page("/p/WEB").await;
    assert!(board.contains(&format!(r#"data-cycle="{first}""#)));
    assert!(board.contains("Cycle: Alpha &lt;1&gt;"));
    assert!(board.contains(r#"id="filter-cycle""#));
    assert!(board.contains(&format!(r#"data-rule="cycle" data-value="{first}""#)));
    assert!(board.contains(r#"data-rule="cycle" data-value="""#));

    // A closed cycle is named on the card and no longer offered.
    let (status, closed) = server
        .api(
            &cookie,
            "POST",
            &format!("/projects/WEB/cycles/{first}/state"),
            json!({"state": "closed"}),
        )
        .await;
    assert_eq!(status, 200, "{closed}");
    let card = page("/p/WEB/1").await;
    assert!(card.contains("Closed: Alpha &lt;1&gt;"), "{card}");
    assert!(!card.contains("Alpha &lt;1&gt; ("));
    let board = page("/p/WEB").await;
    assert!(!board.contains("Cycle: Alpha"));
    assert!(!board.contains(&format!(r#"data-rule="cycle" data-value="{first}""#)));
    server.shutdown().await;
}
