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
    store: Store,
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
        let kept = store.clone();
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
            store: kept,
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

    /// Nothing creates a member yet, so one is seeded with a live session.
    /// Returns the cookie.
    async fn member_cookie(&self) -> String {
        let token = self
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
        format!("aurora_session={token}")
    }

    async fn page_as(&self, cookie: &str, path: &str) -> Resp {
        send(self.addr, "GET", path, &[("Cookie", cookie)], "")
            .await
            .0
    }

    async fn api_as(&self, cookie: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
        let (resp, _) = send(
            self.addr,
            method,
            &format!("/api/v1{path}"),
            &[
                ("Cookie", cookie),
                ("X-Requested-With", "aurora"),
                ("Content-Type", "application/json"),
            ],
            &body.to_string(),
        )
        .await;
        (
            resp.status,
            serde_json::from_str(&resp.body).unwrap_or(Value::Null),
        )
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
        ("/?list=1", "No projects yet"),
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
    assert!(home.body.contains(r#"data-action="new-project""#));
    assert!(
        home.body
            .contains(r#"<dialog class="dialog" id="new-project""#)
    );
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
        "/runs".to_string(),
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
        "/p/WEB/workflows".to_string(),
        "/p/WEB/workflow-new".to_string(),
        "/p/WEB/workflow-import".to_string(),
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

// ---- a waiting workflow link ----

#[tokio::test]
async fn a_waiting_link_has_named_buttons_for_people_and_only_this_site_may_post_them() {
    let (server, number) = full().await;
    server
        .store
        .write(move |tx| {
            Ok(tx.execute(
                "INSERT INTO workflow_firing (id, workflow_id, workflow_name, workflow_version,
                     link_key, project_id, issue_id, first_event_id, latest_event_id, created,
                     due, column_id, body_json, state)
                 SELECT 7, 1, 'build', 1, 'again', project_id, id, 1, 1, 1, 1, column_id,
                        '{\"link\":{\"key\":\"again\",\"on\":\"issue.created\",\
                          \"action\":{\"kind\":\"delegate\"}},\"node\":null}',
                        'waiting'
                 FROM issue WHERE number = ?1",
                [number],
            )?)
        })
        .await
        .unwrap();
    let path = format!("/p/WEB/{number}");
    let page = server.page(&path).await;
    assert_eq!(page.status, 200);
    assert!(
        page.body.contains("wants to delegate this card"),
        "{}",
        page.body
    );
    let all = tags(&page.body);
    for (verb, label) in [("confirm", "Confirm"), ("reject", "Reject")] {
        let action = format!("{path}/firings/7/{verb}");
        let form = all
            .iter()
            .find(|t| t.name == "form" && t.attr("action") == Some(&action))
            .unwrap_or_else(|| panic!("no form posting to {action}"));
        assert!(form.has("data-busy"));
        let button = all
            .iter()
            .find(|t| t.name == "button" && !t.closing && t.at > form.at)
            .unwrap();
        assert_eq!(text_after(&page.body, button, &all), label);
        assert_eq!(
            button.attr("aria-label").unwrap(),
            format!("{label} link again of workflow build")
        );
        assert_eq!(button.attr("aria-describedby"), Some("firing-7"));
    }
    assert!(page.body.contains(r#"id="firing-7""#));
    let levels = headings(&page.body);
    for pair in levels.windows(2) {
        assert!(pair[1] <= pair[0] + 1, "a skipped level: {levels:?}");
    }

    let post = async |origin: Option<&str>| {
        let mut headers = vec![
            ("Cookie", server.cookie.as_str()),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ];
        headers.extend(origin.map(|o| ("Origin", o)));
        send(
            server.addr,
            "POST",
            &format!("{path}/firings/7/reject"),
            &headers,
            "request_id=reject-form-0001",
        )
        .await
    };
    for origin in [None, Some("http://elsewhere.example")] {
        assert_eq!(post(origin).await.0.status, 403, "{origin:?}");
    }
    // The second time is the same request again: the same answer.
    for _ in 0..2 {
        let (resp, headers) = post(Some("http://localhost")).await;
        assert_eq!(resp.status, 303, "{}", resp.body);
        let to = headers.iter().find(|(k, _)| k == "location").unwrap();
        assert_eq!(to.1, format!("{path}?link=rejected#workflow-confirmations"));
    }
    let after = server.page(&format!("{path}?link=rejected")).await;
    let all = tags(&after.body);
    // The place the redirect points at can take the focus and says what happened.
    let section = all
        .iter()
        .find(|t| t.attr("id") == Some("workflow-confirmations"))
        .unwrap();
    assert_eq!(section.attr("tabindex"), Some("-1"));
    assert!(after.body.contains("Rejected. The link will not act."));
    assert!(!after.body.contains("/firings/7/"));
    server.shutdown().await;
}

// ---- a stop at a workflow limit ----

#[tokio::test]
async fn a_limit_marker_shows_on_the_card_and_only_this_site_may_dismiss_it() {
    let (server, number) = full().await;
    let (status, other) = server
        .api("POST", "/projects/WEB/issues", json!({"title": "Second"}))
        .await;
    assert_eq!(status, 201, "{other}");
    let (_, initiatives) = server
        .api("GET", "/projects/WEB/initiatives", Value::Null)
        .await;
    let initiative = initiatives[0]["id"].as_i64().unwrap();
    for card in [number, other["number"].as_i64().unwrap()] {
        let (status, body) = server
            .api(
                "PATCH",
                &format!("/projects/WEB/issues/{card}"),
                json!({"initiative": initiative}),
            )
            .await;
        assert_eq!(status, 200, "{body}");
    }
    let lists = [
        "/p/WEB".to_string(),
        "/p/WEB/board".to_string(),
        format!("/p/WEB/initiatives/{initiative}"),
        format!("/p/WEB/initiatives/{initiative}/progress"),
    ];
    for list in &lists {
        let resp = server.page(list).await;
        assert_eq!(resp.status, 200, "{list}");
        assert!(!resp.body.contains("Waiting for a person"), "{list}");
    }
    server
        .store
        .write(move |tx| {
            Ok(tx.execute(
                "INSERT INTO workflow_firing (id, workflow_id, workflow_name, workflow_version,
                     link_key, project_id, issue_id, first_event_id, latest_event_id, created,
                     due, column_id, body_json, state, reason, marker)
                 SELECT 8, 1, 'build', 1, 'again', project_id, id, 1, 1, 1, 1, column_id,
                        '{\"link\":{\"key\":\"again\",\"on\":\"issue.created\",\
                          \"action\":{\"kind\":\"delegate\"}},\"node\":null}',
                        'stopped_limit', 'budget max_runs_per_day reached (1)', 'open'
                 FROM issue WHERE number = ?1",
                [number],
            )?)
        })
        .await
        .unwrap();
    // One chip in each list, on the stopped card only, saying what it waits for.
    let why = "workflow build: budget max_runs_per_day reached (1)";
    let chip = format!(
        "<span class=\"chip chip-blocked\" title=\"{why}\">Waiting for a person\
         <span class=\"sr-only\">: {why}</span></span>"
    );
    for list in &lists {
        let body = server.page(list).await.body;
        assert_eq!(body.matches(&chip).count(), 1, "{list}: {body}");
        assert_eq!(body.matches("Waiting for a person").count(), 1, "{list}");
        // The chip is in the stopped card's item: after its identifier and
        // before the other card's.
        let at = |text: &str| body.find(text).unwrap();
        let (own, next) = (at(">WEB-1</span>"), at(">WEB-2</span>"));
        assert!(own < at(&chip) && at(&chip) < next, "{list}: {body}");
    }
    let path = format!("/p/WEB/{number}");
    let page = server.page(&path).await;
    assert_eq!(page.status, 200);
    assert!(
        page.body
            .contains("Waiting for a person: budget max_runs_per_day reached (1)"),
        "{}",
        page.body
    );
    let all = tags(&page.body);
    let action = format!("{path}/firings/8/dismiss");
    let form = all
        .iter()
        .find(|t| t.name == "form" && t.attr("action") == Some(&action))
        .unwrap_or_else(|| panic!("no form posting to {action}"));
    assert!(form.has("data-busy"));
    let button = all
        .iter()
        .find(|t| t.name == "button" && !t.closing && t.at > form.at)
        .unwrap();
    assert_eq!(text_after(&page.body, button, &all), "Dismiss");
    assert_eq!(
        button.attr("aria-label").unwrap(),
        "Dismiss the limit marker of link again of workflow build"
    );
    assert_eq!(button.attr("aria-describedby"), Some("limit-8"));
    assert!(page.body.contains(r#"id="limit-8""#));
    let levels = headings(&page.body);
    for pair in levels.windows(2) {
        assert!(pair[1] <= pair[0] + 1, "a skipped level: {levels:?}");
    }

    let post = async |origin: Option<&str>, request_id: &str| {
        let mut headers = vec![
            ("Cookie", server.cookie.as_str()),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ];
        headers.extend(origin.map(|o| ("Origin", o)));
        send(
            server.addr,
            "POST",
            &action,
            &headers,
            &format!("request_id={request_id}"),
        )
        .await
    };
    for origin in [None, Some("http://elsewhere.example")] {
        assert_eq!(post(origin, "dismiss-form-0001").await.0.status, 403);
    }
    // The same request again gets the same answer; a new one finds it gone.
    for (request_id, done) in [
        ("dismiss-form-0001", "dismissed"),
        ("dismiss-form-0001", "dismissed"),
        ("dismiss-form-0002", "unmarked"),
    ] {
        let (resp, headers) = post(Some("http://localhost"), request_id).await;
        assert_eq!(resp.status, 303, "{}", resp.body);
        let to = headers.iter().find(|(k, _)| k == "location").unwrap();
        assert_eq!(to.1, format!("{path}?link={done}#workflow-limits"));
    }
    let after = server.page(&format!("{path}?link=dismissed")).await;
    let all = tags(&after.body);
    let section = all
        .iter()
        .find(|t| t.attr("id") == Some("workflow-limits"))
        .unwrap();
    assert_eq!(section.attr("tabindex"), Some("-1"));
    assert!(
        after
            .body
            .contains("Dismissed. The stopped link is not retried.")
    );
    assert!(!after.body.contains("Waiting for a person"));
    for list in &lists {
        let body = server.page(list).await.body;
        assert!(!body.contains("Waiting for a person"), "{list}");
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
async fn the_runs_entry_is_in_the_main_navigation_and_opens_the_list_of_runs() {
    let (server, number) = full().await;
    let page = server.page(&format!("/p/WEB/{number}")).await;
    let all = tags(&page.body);
    let nav = all
        .iter()
        .position(|t| t.name == "nav" && t.attr("aria-label") == Some("Main"))
        .expect("the main navigation");
    let runs = all[nav..]
        .iter()
        .find(|t| t.name == "a" && t.attr("href") == Some("/runs"))
        .expect("a Runs link in the main navigation");
    assert!(!runs.has("aria-current"), "only the run pages are marked");
    let list = server.page("/runs").await;
    assert_eq!(list.status, 200);
    let current = tags(&list.body)
        .into_iter()
        .any(|t| t.attr("href") == Some("/runs") && t.attr("aria-current") == Some("page"));
    assert!(current, "marked on the list");
    let dashboard = server.page("/dashboard").await;
    assert!(dashboard.body.contains(r#"id="dash-recent-h""#));
    assert!(
        dashboard
            .body
            .contains(r#"<a class="btn" data-variant="outline" href="/runs">All runs</a>"#)
    );
    server.shutdown().await;
}

// ---- the framed pages ----

#[tokio::test]
async fn the_dashboard_starts_with_stat_tiles_that_never_show_unknown_cost_as_zero() {
    let (server, _) = full().await;
    for path in ["/dashboard", "/dashboard/live"] {
        let page = server.page(path).await;
        assert_eq!(page.status, 200, "{path}");
        let all = tags(&page.body);
        assert!(
            all.iter()
                .any(|t| t.name == "ul" && t.attr("class") == Some("stats")),
            "{path}: the tiles"
        );
        let tiles = all
            .iter()
            .filter(|t| {
                t.name == "li"
                    && t.attr("class")
                        .is_some_and(|c| c.split(' ').any(|c| c == "tile"))
            })
            .count();
        assert_eq!(tiles, 4, "{path}");
        for label in ["running now", "queued", "ended today", "cost today"] {
            assert!(page.body.contains(label), "{path}: {label}");
        }
        assert!(!page.body.contains("$0"), "{path}");
        assert!(!page.body.contains("style="), "{path}: no inline style");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn a_missing_page_keeps_the_sidebar_of_a_signed_in_person() {
    let (server, _) = full().await;
    for path in ["/p/NOPE", "/p/WEB/999999", "/agents/999999"] {
        let page = server.page(path).await;
        assert_eq!(page.status, 404, "{path}: {}", page.body);
        assert!(
            page.body.contains("There is nothing at this address."),
            "{path}"
        );
        let all = tags(&page.body);
        assert!(
            all.iter()
                .any(|t| t.name == "nav" && t.attr("aria-label") == Some("Main")),
            "{path}: the sidebar"
        );
        assert!(page.body.contains("user-menu"), "{path}: the user menu");
    }
    // Without a session nothing about anyone is drawn.
    let anonymous = server.anonymous("/p/WEB/999999").await;
    assert_eq!(anonymous.status, 303);
    server.shutdown().await;
}

#[test]
fn the_framed_pages_share_one_frame_and_charts_take_the_accent() {
    let css = stylesheet();
    let at = css.find("\n.tile,\n").expect("the shared rule");
    let frame = &css[at..];
    let frame = &frame[..frame.find('{').expect("the shared rule")];
    for selector in [
        ".dash-section,",
        ".widget,",
        ".rule-card,",
        ".card-form,",
        ".page .run-list,",
        ".page .doc-tree,",
        ".agent-list,",
        ".page fieldset:not(.checks),",
        ".wf-canvas",
    ] {
        assert!(frame.contains(selector), "{selector}");
    }
    assert!(css.contains(".bar-ok {\n  fill: var(--primary);\n}"));
    assert!(css.contains(".tile-accent strong {\n  color: var(--primary);\n}"));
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
        "--target: 36px",
        "@media (any-pointer: coarse) {\n  :root {\n    --target: 44px;",
    ] {
        assert!(css.contains(token), "{token}");
    }
    // Two radii: surfaces (the library's own `--radius`, not set here) and
    // controls, two pixels less.
    let radius = css
        .lines()
        .filter(|l| l.trim_start().starts_with("--radius"))
        .map(str::trim)
        .collect::<Vec<_>>();
    assert_eq!(radius, ["--radius-small: calc(var(--radius) - 2px);"]);
    // Nothing is loaded from another host, fonts included.
    for outside in ["http:", "https:", "@import", "@font-face"] {
        assert!(!css.contains(outside), "{outside}");
    }
    assert!(css.contains("overflow-wrap: anywhere"));
    assert!(css.contains("@media (prefers-reduced-motion: reduce)"));
    assert!(css.contains("@media (max-width: 700px)"));
    // Tables scroll sideways inside their wrapper instead of widening the page.
    let wrap = css
        .find(".table-scroll,\n.table-wrap")
        .expect("the wrapper rule");
    assert!(css[wrap..].contains("overflow-x: auto"));
    // Buttons and fields are tall enough to touch.
    // This is true both of the plain elements and of those that carry a
    // component-library class.
    for rule in [
        "\nbutton:where(:not(.btn)) {",
        "\ninput:where(:not(.input)),\nselect:where(:not(.select)),\ntextarea:where(:not(.textarea)) {",
        "\n.btn,\n.input:where(:not([type=\"checkbox\"], [type=\"radio\"], [type=\"color\"])),\n.select {",
    ] {
        let at = css.find(rule).unwrap() + 1;
        let block = &css[at..css[at..].find('}').map(|e| at + e).unwrap()];
        assert!(block.contains("min-height: var(--target)"), "{rule}");
    }
    assert!(css.contains("button.danger"));
    assert!(css.contains(":focus-visible"));
    // The site's rules sit below the library's components, so a site rule
    // never quietly beats a library control; the order is set before any rule.
    let order = "@layer theme, base, app, components, utilities, app-overrides;";
    let first_rule = css.find('{').unwrap();
    assert!(css.find(order).is_some_and(|at| at < first_rule));
}

// ---- the calm board ----

#[tokio::test]
async fn the_board_keeps_its_heading_for_screen_readers_and_names_a_type_only_among_several() {
    let (server, number) = full().await;
    let html = server.page("/p/WEB").await.body;
    assert!(html.contains(r#"<h1 class="sr-only">Website</h1>"#));
    assert_eq!(headings(&html).iter().filter(|l| **l == 1).count(), 1);
    assert!(!html.contains("board-head"));
    assert!(!html.contains("chip-type"));

    // The move list is in the page as it was; the button for a finger names its card.
    let all = tags(&html);
    let select = all
        .iter()
        .find(|t| t.attr("class") == Some("move-select"))
        .expect("the list");
    assert!(!select.has("hidden") && !select.has("tabindex"));
    let toggle = all
        .iter()
        .find(|t| t.attr("class") == Some("move-toggle"))
        .expect("the button");
    assert_eq!(toggle.attr("type"), Some("button"));
    assert_eq!(toggle.attr("data-action"), Some("show-move"));
    assert_eq!(toggle.attr("aria-expanded"), Some("false"));
    assert_eq!(
        text_after(&html, toggle, &all),
        format!("Move WEB-{number}")
    );

    let (status, _) = server
        .api("POST", "/projects/WEB/issue-types", json!({"name": "Bug"}))
        .await;
    assert_eq!(status, 201);
    for path in ["/p/WEB", "/p/WEB/board"] {
        let html = server.page(path).await.body;
        assert!(
            html.contains(r#"<span class="chip chip-type">Task</span>"#),
            "{path}"
        );
    }
    server.shutdown().await;
}

/// The rules and the script this rests on; how it behaves needs a browser.
#[test]
fn the_move_list_is_put_away_only_with_the_script_and_stays_reachable() {
    let css = stylesheet();
    let block = |selector: &str| {
        let at = css
            .find(&format!("{selector} {{"))
            .unwrap_or_else(|| panic!("{selector}"));
        &css[at..at + css[at..].find('}').unwrap()]
    };
    // Without the script nothing hides the list and no button is offered.
    assert!(!block("\n.move-to select").contains("opacity"));
    assert!(block("\n.move-toggle").contains("display: none"));
    // See-through, never removed, so the keyboard still reaches it.
    let away = block("\n.js .card .move-to");
    assert!(away.contains("opacity: 0;") && away.contains("pointer-events: none;"));
    assert!(!away.contains("display") && !away.contains("visibility"));
    for shown in [
        ".js .card:hover .move-to",
        ".js .card:has(:focus-visible) .move-to",
        ".js .card .move-to:focus-within",
        ".js .card.moving .move-to",
    ] {
        assert!(block(shown).contains("opacity: 1;"), "{shown}");
    }
    assert!(css.contains("@media (hover: hover) {\n  .js .card:hover .move-to {"));
    let touch = &css[css
        .find("@media (any-pointer: coarse) {\n  .js .card-foot.bare")
        .expect("the touch rules")..];
    assert!(touch.contains(".js .move-toggle {\n    display: inline-block;"));

    let js =
        std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/app.js")).unwrap();
    for needle in [
        "document.documentElement.classList.add('js');",
        "action === 'show-move'",
        "card.classList.toggle('moving')",
        "button.setAttribute('aria-expanded', String(open));",
    ] {
        assert!(js.contains(needle), "app.js lacks {needle}");
    }
}

// ---- coordinator notes and the agent role ----

fn tag_with_id<'a>(all: &'a [Tag], name: &str, id: &str) -> Option<&'a Tag> {
    all.iter()
        .find(|t| !t.closing && t.name == name && t.attr("id") == Some(id))
}

fn forms(html: &str) -> Vec<String> {
    tags(html)
        .iter()
        .filter(|t| !t.closing && t.name == "form")
        .filter_map(|t| t.attr("data-form").map(str::to_string))
        .collect()
}

#[tokio::test]
async fn the_notes_box_names_its_controls_and_shows_them_only_to_an_owner() {
    let (server, _) = full().await;
    let member = server.member_cookie().await;

    // Nothing pinned: no block, and an owner pins from the project tools.
    let html = server.page("/p/WEB").await.body;
    let all = tags(&html);
    assert!(tag_with_id(&all, "h2", "notes-heading").is_none());
    assert!(!html.contains(r#"class="notes-box""#));
    let tools = html.find(r#"<details class="tools">"#).expect("the tools");
    assert!(html.find(r#"data-form="pin-notes""#).expect("the form") > tools);
    let label = all
        .iter()
        .find(|t| !t.closing && t.name == "label" && t.attr("for") == Some("notes-document"))
        .expect("the select has a label");
    assert_eq!(text_after(&html, label, &all), "Document to pin");
    assert!(tag_with_id(&all, "select", "notes-document").is_some());
    let owner_forms = forms(&html);
    assert!(
        owner_forms.contains(&"pin-notes".to_string()),
        "{owner_forms:?}"
    );
    assert!(!owner_forms.contains(&"unpin-notes".to_string()));

    // A member sees neither the block nor a control.
    let html = server.page_as(&member, "/p/WEB").await.body;
    assert!(!html.contains("Coordinator notes"));
    let seen = forms(&html);
    assert!(
        !seen.iter().any(|f| f.ends_with("-notes")),
        "a member sees no notes control: {seen:?}"
    );
    assert!(!html.contains("notes-document"));

    // Pinned: the owner gets Unpin, the member the link only.
    let (status, _) = server
        .api("PUT", "/projects/WEB/notes", json!({"document_id": 1}))
        .await;
    assert_eq!(status, 200);
    let html = server.page("/p/WEB").await.body;
    let all = tags(&html);
    let owner_forms = forms(&html);
    assert!(
        owner_forms.contains(&"unpin-notes".to_string()),
        "{owner_forms:?}"
    );
    assert!(owner_forms.contains(&"pin-notes".to_string()));
    let unpin = all
        .iter()
        .find(|t| !t.closing && t.name == "form" && t.attr("data-form") == Some("unpin-notes"))
        .expect("the unpin form");
    assert!(text_after(&html, unpin, &all).starts_with("Unpin"));
    // The block is closed until asked for, and its first line names the notes.
    let notes = all
        .iter()
        .find(|t| t.name == "details" && t.attr("class") == Some("notes-box"))
        .expect("the block");
    assert!(!notes.has("open"));
    let heading = tag_with_id(&all, "h2", "notes-heading").expect("the heading");
    assert_eq!(text_after(&html, heading, &all), "Coordinator notes");
    assert!(heading.at > notes.at);
    assert!(html.contains(r#"<span class="notes-title">Notes</span>"#));
    let html = server.page_as(&member, "/p/WEB").await.body;
    assert!(html.contains(r#"class="notes-box""#));
    assert!(html.contains("/p/WEB/documents/1"));
    assert!(!forms(&html).iter().any(|f| f.ends_with("-notes")));

    // A member and an agent key cannot pin or unpin through the API either.
    let (status, _) = server
        .api_as(
            &member,
            "PUT",
            "/projects/WEB/notes",
            json!({"document_id": 1}),
        )
        .await;
    assert_eq!(status, 403);
    let (status, _) = server
        .api_as(&member, "DELETE", "/projects/WEB/notes", Value::Null)
        .await;
    assert_eq!(status, 403);
    let (status, agent) = server
        .api(
            "POST",
            "/agents",
            json!({"name": "keyed", "command": "x", "projects": ["WEB"], "create_key": true}),
        )
        .await;
    assert_eq!(status, 201, "{agent}");
    let header = format!("Bearer {}", agent["key"].as_str().expect("a key"));
    for (method, body) in [("PUT", "{\"document_id\":1}"), ("DELETE", "")] {
        let (resp, _) = send(
            server.addr,
            method,
            "/api/v1/projects/WEB/notes",
            &[
                ("Authorization", &header),
                ("Content-Type", "application/json"),
            ],
            body,
        )
        .await;
        assert_eq!(resp.status, 403, "{method}: {}", resp.body);
    }
    server.shutdown().await;
}

#[tokio::test]
async fn the_agent_form_sets_and_shows_the_role_and_only_an_owner_can_change_it() {
    let (server, _) = full().await;
    let member = server.member_cookie().await;

    // The new-agent form offers both roles, worker first and selected.
    let html = server.page("/agents").await.body;
    let all = tags(&html);
    let label = all
        .iter()
        .find(|t| !t.closing && t.name == "label" && t.attr("for") == Some("a-role"))
        .expect("the role select has a label");
    assert_eq!(text_after(&html, label, &all), "Role");
    assert!(tag_with_id(&all, "select", "a-role").is_some());
    let options: Vec<&Tag> = all
        .iter()
        .filter(|t| {
            !t.closing
                && t.name == "option"
                && t.attr("value")
                    .is_some_and(|v| v == "worker" || v == "coordinator")
        })
        .collect();
    assert_eq!(options.len(), 2);
    assert!(options[0].has("selected") && !options[1].has("selected"));

    // Create with the role, as the form does, and read it back everywhere.
    let (status, made) = server
        .api(
            "POST",
            "/agents",
            json!({"name": "chief", "command": "x", "projects": ["WEB"], "role": "coordinator"}),
        )
        .await;
    assert_eq!(status, 201, "{made}");
    let id = made["id"]
        .as_i64()
        .or(made["agent"]["id"].as_i64())
        .expect("an id");
    let html = server.page(&format!("/agents/{id}")).await.body;
    let all = tags(&html);
    assert!(
        all.iter().any(|t| {
            !t.closing
                && t.name == "option"
                && t.attr("value") == Some("coordinator")
                && t.has("selected")
        }),
        "the edit form shows coordinator"
    );

    // Edit it back and forth.
    let (status, patched) = server
        .api("PATCH", &format!("/agents/{id}"), json!({"role": "worker"}))
        .await;
    assert_eq!(status, 200, "{patched}");
    let html = server.page(&format!("/agents/{id}")).await.body;
    let all = tags(&html);
    let worker = all
        .iter()
        .find(|t| !t.closing && t.name == "option" && t.attr("value") == Some("worker"))
        .expect("the worker option");
    assert!(worker.has("selected"));
    let (status, _) = server
        .api(
            "PATCH",
            &format!("/agents/{id}"),
            json!({"role": "coordinator"}),
        )
        .await;
    assert_eq!(status, 200);

    // A member reads the role as a fact, has no select, and cannot set it.
    let html = server.page_as(&member, &format!("/agents/{id}")).await.body;
    assert!(!html.contains("a-role"), "no role select for a member");
    let all = tags(&html);
    let dt = all
        .iter()
        .find(|t| !t.closing && t.name == "dt" && text_after(&html, t, &all) == "Role")
        .expect("the Role fact");
    let dd = all
        .iter()
        .find(|t| !t.closing && t.name == "dd" && t.at > dt.at)
        .expect("its value");
    assert_eq!(text_after(&html, dd, &all), "coordinator");
    let (status, _) = server
        .api_as(
            &member,
            "PATCH",
            &format!("/agents/{id}"),
            json!({"role": "worker"}),
        )
        .await;
    assert_eq!(status, 403);
    let (status, _) = server
        .api_as(
            &member,
            "POST",
            "/agents",
            json!({"name": "sneak", "command": "x", "role": "coordinator"}),
        )
        .await;
    assert_eq!(status, 403);
    let (_, still) = server
        .api("GET", &format!("/agents/{id}"), Value::Null)
        .await;
    assert_eq!(still["role"], "coordinator");
    server.shutdown().await;
}
