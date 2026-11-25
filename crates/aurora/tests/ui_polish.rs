//! The interface rules of the polish pass, over the real router: every list
//! page says what is missing, every page keeps its heading order and labels,
//! forms keep what was typed, and the stylesheet carries the narrow-screen and
//! reduced-motion rules. The HTML is read with a small tag reader, not matched
//! as loose text.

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
    body: String,
}

async fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> (Resp, Vec<(String, String)>) {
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
        .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
        .collect();
    (
        Resp {
            status,
            body: body.to_string(),
        },
        headers,
    )
}

struct Server {
    addr: SocketAddr,
    cookie: String,
    stop: Option<oneshot::Sender<()>>,
    task: Option<JoinHandle<anyhow::Result<()>>>,
    _dir: tempfile::TempDir,
}

impl Server {
    /// A server with the owner signed in through the setup form.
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
        Server {
            addr,
            cookie: String::new(),
            stop: Some(stop),
            task: Some(task),
            _dir: dir,
        }
    }

    async fn sign_up(&mut self) {
        let (resp, headers) = send(
            self.addr,
            "POST",
            "/setup",
            &[("Content-Type", "application/x-www-form-urlencoded")],
            &format!("name=owner&password={PASSWORD}"),
        )
        .await;
        assert_eq!(resp.status, 303, "{}", resp.body);
        self.cookie = headers
            .iter()
            .find(|(k, _)| k == "set-cookie")
            .map(|(_, v)| v.split(';').next().unwrap().to_string())
            .unwrap();
    }

    async fn page(&self, path: &str) -> Resp {
        send(self.addr, "GET", path, &[("Cookie", &self.cookie)], "")
            .await
            .0
    }

    async fn anonymous(&self, path: &str) -> Resp {
        send(self.addr, "GET", path, &[], "").await.0
    }

    async fn api(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let text = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let (resp, _) = send(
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

// ---- a small reader for the markup maud writes ----

#[derive(Debug)]
struct Tag {
    name: String,
    closing: bool,
    attrs: Vec<(String, String)>,
    /// Where the tag starts, to compare positions.
    at: usize,
}

impl Tag {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn has(&self, name: &str) -> bool {
        self.attrs.iter().any(|(k, _)| k == name)
    }
}

fn tags(html: &str) -> Vec<Tag> {
    let bytes = html.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        let rest = &html[i + 1..];
        if rest.starts_with('!') || rest.starts_with('?') {
            i += 1;
            continue;
        }
        let closing = rest.starts_with('/');
        let body = rest.trim_start_matches('/');
        let name: String = body
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-')
            .collect();
        if name.is_empty() {
            i += 1;
            continue;
        }
        let mut j = i + 1 + usize::from(closing) + name.len();
        let mut attrs = Vec::new();
        loop {
            while j < bytes.len() && (bytes[j] as char).is_whitespace() {
                j += 1;
            }
            if j >= bytes.len() || bytes[j] == b'>' {
                break;
            }
            if bytes[j] == b'/' {
                j += 1;
                continue;
            }
            let start = j;
            while j < bytes.len() && !matches!(bytes[j], b'=' | b'>' | b' ' | b'\n' | b'\t') {
                j += 1;
            }
            let key = html[start..j].to_string();
            let mut value = String::new();
            if j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                if bytes[j] == b'"' {
                    let end = html[j + 1..].find('"').map_or(bytes.len(), |e| j + 1 + e);
                    value = html[j + 1..end].to_string();
                    j = end + 1;
                } else {
                    let s = j;
                    while j < bytes.len() && !matches!(bytes[j], b'>' | b' ') {
                        j += 1;
                    }
                    value = html[s..j].to_string();
                }
            }
            attrs.push((key, value));
        }
        out.push(Tag {
            name,
            closing,
            attrs,
            at: i,
        });
        i = j + 1;
    }
    out
}

/// The text between a tag and its closing tag, markup removed.
fn text_after(html: &str, tag: &Tag, all: &[Tag]) -> String {
    let start = html[tag.at..].find('>').map_or(tag.at, |e| tag.at + e + 1);
    let end = all
        .iter()
        .find(|t| t.closing && t.name == tag.name && t.at > tag.at)
        .map_or(html.len(), |t| t.at);
    let mut text = String::new();
    let mut inside = false;
    for c in html[start..end].chars() {
        match c {
            '<' => inside = true,
            '>' => inside = false,
            c if !inside => text.push(c),
            _ => {}
        }
    }
    text.trim().to_string()
}

fn headings(html: &str) -> Vec<u8> {
    tags(html)
        .iter()
        .filter(|t| !t.closing && t.name.len() == 2 && t.name.starts_with('h'))
        .filter_map(|t| t.name[1..].parse().ok())
        .collect()
}

/// A project with no issues, issue types, documents, initiatives or agents.
async fn bare() -> Server {
    let mut server = Server::start().await;
    server.sign_up().await;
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

/// The same project with an issue type, three issues, an agent, a
/// document and an initiative: the pages with something on them.
async fn full() -> (Server, i64) {
    let server = bare().await;
    let (status, _) = server
        .api("POST", "/projects/WEB/issue-types", json!({"name": "Task"}))
        .await;
    assert_eq!(status, 201);
    let (status, issue) = server
        .api("POST", "/projects/WEB/issues", json!({"title": "First"}))
        .await;
    assert_eq!(status, 201, "{issue}");
    let number = issue["number"].as_i64().unwrap();
    let (status, agent) = server
        .api(
            "POST",
            "/agents",
            json!({"name": "bot", "command": "claude", "projects": ["WEB"], "create_key": false}),
        )
        .await;
    assert_eq!(status, 201, "{agent}");
    let (status, doc) = server
        .api(
            "POST",
            "/projects/WEB/documents",
            json!({"title": "Notes", "body": "Hello"}),
        )
        .await;
    assert_eq!(status, 201, "{doc}");
    let (status, initiative) = server
        .api(
            "POST",
            "/projects/WEB/initiatives",
            json!({"name": "Launch"}),
        )
        .await;
    assert_eq!(status, 201, "{initiative}");
    let _ = (agent, doc, initiative);
    (server, number)
}

// ---- empty states ----

#[tokio::test]
async fn every_list_page_with_no_data_says_what_is_missing_and_where_to_start() {
    let mut server = Server::start().await;
    server.sign_up().await;

    for (path, text) in [
        ("/?list=1", "No projects yet."),
        ("/agents", "No agents yet."),
        ("/dashboards", "No dashboards are defined yet."),
        ("/dashboard", "No agent is running right now."),
        ("/dashboard", "No run has ended yet."),
        ("/dashboard", "Nothing is waiting for a slot."),
        ("/dashboard", "No run ended in the last 24 hours."),
    ] {
        let resp = server.page(path).await;
        assert_eq!(resp.status, 200, "{path}");
        assert!(resp.body.contains(text), "{path}: {text}");
    }
    // The ones that have a place to start link to it.
    let home = server.page("/?list=1").await;
    assert!(home.body.contains(r##"href="#new-project""##));
    assert!(home.body.contains(r#"id="new-project""#));
    let agents = server.page("/agents").await;
    assert!(agents.body.contains(r##"href="#new-agent""##));
    assert!(agents.body.contains(r#"id="new-agent""#));

    let (status, _) = server
        .api(
            "POST",
            "/projects",
            json!({"key": "WEB", "name": "Website"}),
        )
        .await;
    assert_eq!(status, 201);
    for (path, text) in [
        ("/p/WEB/initiatives", "No initiatives yet."),
        ("/p/WEB/documents", "No documents yet."),
        ("/p/WEB/automations", "No rules yet."),
        ("/p/WEB/automations", "Nothing has fired yet."),
        ("/p/WEB/webhooks", "No webhooks yet."),
        ("/search?q=nothing", "Nothing found"),
    ] {
        let resp = server.page(path).await;
        assert_eq!(resp.status, 200, "{path}");
        assert!(resp.body.contains(text), "{path}: {text}");
    }
    for path in ["/p/WEB/automations", "/p/WEB/webhooks"] {
        let page = server.page(path).await;
        assert!(page.body.contains(r##"href="#new-heading""##), "{path}");
        assert!(page.body.contains(r#"id="new-heading""#), "{path}");
    }

    // Every board column says it is empty; the add button stays where it was.
    let board = server.page("/p/WEB").await;
    let columns = board.body.matches(r#"class="column""#).count();
    assert!(columns >= 3, "{}", board.body);
    assert_eq!(board.body.matches("column-empty").count(), columns);
    assert!(board.body.contains("No issues in Backlog."));
    server.shutdown().await;
}

#[tokio::test]
async fn an_issue_without_runs_comments_or_links_says_so_and_a_new_agent_has_no_contexts() {
    let (server, number) = full().await;
    let issue = server.page(&format!("/p/WEB/{number}")).await;
    assert_eq!(issue.status, 200);
    assert!(issue.body.contains("No runs yet."));
    assert!(issue.body.contains("No comments yet."));
    let (_, agents) = server.api("GET", "/agents", Value::Null).await;
    let id = agents.as_array().unwrap()[0]["id"].as_i64().unwrap();
    let contexts = server.page(&format!("/agents/{id}/contexts")).await;
    assert_eq!(contexts.status, 200);
    assert!(contexts.body.contains("This agent has no context yet."));
    server.shutdown().await;
}

// ---- headings, labels, names ----

async fn main_paths(server: &Server, number: i64) -> Vec<String> {
    let (_, agents) = server.api("GET", "/agents", Value::Null).await;
    let agent = agents.as_array().unwrap()[0]["id"].as_i64().unwrap();
    vec![
        "/?list=1".to_string(),
        "/dashboard".to_string(),
        "/dashboards".to_string(),
        "/agents".to_string(),
        format!("/agents/{agent}"),
        format!("/agents/{agent}/contexts"),
        "/p/WEB".to_string(),
        format!("/p/WEB/{number}"),
        "/p/WEB/documents".to_string(),
        "/p/WEB/initiatives".to_string(),
        "/p/WEB/automations".to_string(),
        "/p/WEB/webhooks".to_string(),
        "/search?q=First".to_string(),
    ]
}

#[tokio::test]
async fn headings_start_at_one_h1_and_never_skip_a_level() {
    let (server, number) = full().await;
    let mut paths = main_paths(&server, number).await;
    for path in paths.drain(..) {
        let resp = server.page(&path).await;
        assert_eq!(resp.status, 200, "{path}");
        let levels = headings(&resp.body);
        assert_eq!(levels.first(), Some(&1), "{path}: {levels:?}");
        assert_eq!(
            levels.iter().filter(|l| **l == 1).count(),
            1,
            "{path}: {levels:?}"
        );
        for pair in levels.windows(2) {
            assert!(pair[1] <= pair[0] + 1, "{path} skips a level: {levels:?}");
        }
    }
    for path in ["/sign-in"] {
        let resp = server.anonymous(path).await;
        let levels = headings(&resp.body);
        assert_eq!(levels, vec![1], "{path}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn every_field_has_a_label_and_every_button_a_name_and_tables_have_scoped_headers() {
    let (server, number) = full().await;
    let mut paths = main_paths(&server, number).await;
    paths.push("/p/WEB/documents/1".to_string());
    paths.push("/p/WEB/initiatives/1".to_string());
    for path in &paths {
        let resp = server.page(path).await;
        assert_eq!(resp.status, 200, "{path}");
        let html = &resp.body;
        let all = tags(html);
        let label_for: Vec<&str> = all
            .iter()
            .filter(|t| !t.closing && t.name == "label")
            .filter_map(|t| t.attr("for"))
            .collect();
        // Spans of the page that sit inside a wrapping label.
        let mut wrapped = Vec::new();
        let mut open: Option<usize> = None;
        for t in &all {
            if t.name == "label" && !t.closing && t.attr("for").is_none() {
                open = Some(t.at);
            } else if t.name == "label"
                && t.closing
                && let Some(start) = open.take()
            {
                wrapped.push((start, t.at));
            }
        }
        for t in all.iter().filter(|t| !t.closing) {
            let field = matches!(t.name.as_str(), "input" | "select" | "textarea");
            if field {
                let kind = t.attr("type").unwrap_or("text");
                if matches!(kind, "hidden" | "submit" | "button") {
                    continue;
                }
                let named = t.has("aria-label")
                    || t.has("aria-labelledby")
                    || t.attr("id").is_some_and(|id| label_for.contains(&id))
                    || wrapped.iter().any(|(a, b)| t.at > *a && t.at < *b);
                assert!(named, "{path}: no label for {t:?}");
            }
            if t.name == "button" {
                let text = text_after(html, t, &all);
                assert!(
                    !text.is_empty() || t.has("aria-label"),
                    "{path}: a button without a name: {t:?}"
                );
            }
            if t.name == "th" {
                assert!(t.has("scope"), "{path}: a table header without scope");
            }
            if t.name == "table" {
                let before = &html[..t.at];
                assert!(
                    before.trim_end().ends_with(r#"<div class="table-wrap">"#),
                    "{path}: a table outside a scroll wrapper"
                );
            }
        }
    }
    server.shutdown().await;
}

// ---- the sign-in forms ----

#[tokio::test]
async fn a_failed_sign_in_keeps_the_name_and_ties_the_message_to_the_field() {
    let mut server = Server::start().await;
    server.sign_up().await;
    let (resp, _) = send(
        server.addr,
        "POST",
        "/sign-in",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        "name=owner%20%22quoted%22&password=wrong",
    )
    .await;
    assert!(resp.status >= 400, "{}", resp.body);
    let all = tags(&resp.body);
    let name = all
        .iter()
        .find(|t| t.attr("id") == Some("name"))
        .expect("the name field");
    assert_eq!(name.attr("value"), Some("owner &quot;quoted&quot;"));
    assert_eq!(name.attr("aria-invalid"), Some("true"));
    assert_eq!(name.attr("aria-describedby"), Some("name-error"));
    assert!(all.iter().any(|t| t.attr("id") == Some("name-error")));
    assert!(resp.body.contains("error-summary"));
    assert!(resp.body.contains(r##"href="#name""##));
    assert!(
        resp.body.contains(r#"data-busy="#),
        "the form is marked for the script"
    );
    let password = all
        .iter()
        .find(|t| t.attr("id") == Some("password"))
        .unwrap();
    assert!(!password.has("value"), "a password is never put back");
    // Required and optional are said in words.
    assert!(resp.body.contains("(required)"));
    server.shutdown().await;
}

// ---- time, flash, navigation ----

#[tokio::test]
async fn times_are_relative_with_the_exact_time_in_the_title() {
    let (server, number) = full().await;
    let issue = server.page(&format!("/p/WEB/{number}")).await;
    let all = tags(&issue.body);
    let times: Vec<&Tag> = all
        .iter()
        .filter(|t| !t.closing && t.name == "time")
        .collect();
    assert!(!times.is_empty());
    for t in times {
        let title = t
            .attr("title")
            .expect("a time has its exact time in the title");
        assert!(title.ends_with(" UTC"), "{title}");
        assert!(t.has("datetime"));
    }
    assert!(issue.body.contains("just now"));
    server.shutdown().await;
}

#[tokio::test]
async fn the_runs_entry_is_in_the_main_navigation_and_points_at_recent_runs() {
    let (server, number) = full().await;
    let page = server.page(&format!("/p/WEB/{number}")).await;
    let all = tags(&page.body);
    let nav = all
        .iter()
        .position(|t| t.name == "nav" && t.attr("aria-label") == Some("Main"))
        .expect("the main navigation");
    let runs = all[nav..]
        .iter()
        .find(|t| t.name == "a" && t.attr("href") == Some("/dashboard#dash-recent-h"))
        .expect("a Runs link in the main navigation");
    assert!(!runs.has("aria-current"), "only the run pages are marked");
    let dashboard = server.page("/dashboard").await;
    assert!(
        dashboard.body.contains(r#"id="dash-recent-h""#),
        "the link has a target"
    );
    server.shutdown().await;
}

// ---- the stylesheet ----

fn stylesheet() -> String {
    std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/app.css"))
        .unwrap()
        .replace("\r\n", "\n")
}

#[test]
fn the_stylesheet_has_the_scales_the_narrow_rules_and_reduced_motion() {
    let css = stylesheet();
    for token in [
        "--space-1: 4px",
        "--space-2: 8px",
        "--space-3: 12px",
        "--space-4: 16px",
        "--space-5: 24px",
        "--space-6: 32px",
        "--text-small:",
        "--text-base:",
        "--text-large:",
        "--text-title:",
        "--target: 44px",
    ] {
        assert!(css.contains(token), "{token}");
    }
    // One radius.
    let radius = css
        .lines()
        .filter(|l| l.trim_start().starts_with("--radius"))
        .collect::<Vec<_>>();
    assert_eq!(radius.len(), 2);
    assert!(radius.iter().all(|l| l.contains("8px")), "{radius:?}");
    assert!(css.contains("overflow-wrap: anywhere"));
    assert!(css.contains("@media (prefers-reduced-motion: reduce)"));
    assert!(css.contains("@media (max-width: 700px)"));
    // Tables scroll sideways inside their wrapper instead of widening the page.
    let wrap = css
        .find(".table-scroll,\n.table-wrap")
        .expect("the wrapper rule");
    assert!(css[wrap..].contains("overflow-x: auto"));
    // Buttons and fields are tall enough to touch.
    for rule in ["}\n\nbutton {", "}\n\ninput,\nselect,\ntextarea {"] {
        let at = css.find(rule).unwrap() + 1;
        let block = &css[at..css[at..].find('}').map(|e| at + e).unwrap()];
        assert!(block.contains("min-height: var(--target)"), "{rule}");
    }
    assert!(css.contains("button.danger"));
    assert!(css.contains(":focus-visible"));
}
