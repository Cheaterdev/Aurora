//! The `/inbox` page and the count beside it in the navigation. The decisions
//! are written as rows, with no runner or workflow engine, so they stay as
//! written.

use std::net::SocketAddr;

use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;

const DAY: i64 = 86_400_000;

struct Server {
    addr: SocketAddr,
    store: Store,
    owner: String,
    stop: Option<oneshot::Sender<()>>,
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
        let owner = common::owner_key(&store).await;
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
        Server {
            addr,
            store,
            owner,
            stop: Some(stop),
            _dir: dir,
        }
    }

    async fn request(&self, method: &str, path: &str, body: &str) -> (u16, String) {
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            self.owner,
            body.len()
        );
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).await.unwrap();
        let status = text.split(' ').nth(1).unwrap().parse().unwrap();
        let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
        (status, body.to_string())
    }

    async fn page(&self, path: &str) -> String {
        let (status, body) = self.request("GET", path, "").await;
        assert_eq!(status, 200, "{path}: {body}");
        body
    }

    async fn api(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, text) = self
            .request(method, &format!("/api/v1{path}"), &body.to_string())
            .await;
        assert!((200..300).contains(&status), "{path}: {text}");
        serde_json::from_str(text.trim()).unwrap_or(Value::Null)
    }

    async fn sql(&self, sql: &'static str, values: Vec<i64>) {
        self.store
            .write(move |tx| {
                tx.execute(sql, aurora_store::rusqlite::params_from_iter(values))?;
                Ok(())
            })
            .await
            .unwrap();
    }

    /// Project DEMO with cards 1 to 8 and an item of every kind:
    ///
    /// - card 1 and card 8 wait for confirmation; card 1 is the newer but
    ///   holds up two open cards (it blocks 6, which blocks 7);
    /// - card 2's run ended needing a person (run 1), and card 2 blocks 7;
    /// - card 3 has a workflow link waiting for confirmation;
    /// - card 4 has a "Waiting for a person" marker;
    /// - card 5 carries the hold label of the enabled workflow `build`.
    async fn every_kind(&self) {
        let now = aurora_store::now_millis();
        self.api(
            "POST",
            "/projects",
            json!({"key": "DEMO", "name": "Demo board"}),
        )
        .await;
        self.api(
            "POST",
            "/projects/DEMO/issue-types",
            json!({"name": "Task"}),
        )
        .await;
        for n in 1..=8 {
            self.api(
                "POST",
                "/projects/DEMO/issues",
                json!({"title": format!("card {n}")}),
            )
            .await;
        }
        for (from, to) in [(1, 6), (6, 7), (2, 7)] {
            self.api(
                "POST",
                &format!("/projects/DEMO/issues/{from}/links"),
                json!({"kind": "blocks", "to": to}),
            )
            .await;
        }
        let agent = self
            .api(
                "POST",
                "/agents",
                json!({"name": "bot", "command": "x", "projects": ["DEMO"],
                       "on_assign": false, "on_mention": false, "create_key": true}),
            )
            .await["agent"]["id"]
            .as_i64()
            .unwrap();
        let hold = self
            .api(
                "POST",
                "/projects/DEMO/labels",
                json!({"name": "hold", "color": "#000000"}),
            )
            .await["id"]
            .as_i64()
            .unwrap();
        self.api(
            "POST",
            "/projects/DEMO/workflows",
            json!({"definition": {
                "name": "build",
                "budget": {"max_runs_per_day": 5},
                "hold_label": hold,
                "nodes": [{"key": "build", "role": "Builder", "agent": "bot"}],
                "links": [{"key": "changed", "on": "issue.updated",
                           "action": {"kind": "start_node"}, "to": "build"}]
            }}),
        )
        .await;
        self.api("POST", "/projects/DEMO/workflows/build/enable", json!({}))
            .await;
        self.api(
            "PATCH",
            "/projects/DEMO/issues/5",
            json!({"labels": [hold]}),
        )
        .await;

        self.sql(
            "INSERT INTO issue_confirmation (issue_id, state, note, changed)
             SELECT id, 'ready', 'look at the page', ?2 FROM issue WHERE number = ?1",
            vec![1, now - DAY],
        )
        .await;
        self.sql(
            "INSERT INTO issue_confirmation (issue_id, state, note, changed)
             SELECT id, 'ready', '', ?2 FROM issue WHERE number = ?1",
            vec![8, now - 5 * DAY],
        )
        .await;
        self.sql(
            "INSERT INTO run (id, agent_id, issue_id, project_id, reason, status, boot_id,
                              message, created, queued_at, started, finished, duration_ms,
                              outcome, outcome_reason)
             SELECT 1, ?2, id, project_id, 'manual', 'succeeded', 'boot', 'hi', ?3, ?3, ?3,
                    ?3, 0, 'needs_person', 'asked a question'
             FROM issue WHERE number = ?1",
            vec![2, agent, now - 2 * DAY],
        )
        .await;
        // Card 3: a link waiting for confirmation; card 4: a limit marker.
        self.sql(
            "INSERT INTO workflow_firing
                 (workflow_id, workflow_name, workflow_version, link_key, project_id,
                  issue_id, first_event_id, latest_event_id, created, due, column_id,
                  body_json, state, reason, decided, marker)
             SELECT w.id, 'build', 1, 'changed', i.project_id, i.id, 1, 1, ?3, ?3,
                    i.column_id, '{}',
                    CASE WHEN i.number = ?1 THEN 'waiting' ELSE 'stopped_limit' END,
                    CASE WHEN i.number = ?1 THEN ''
                         ELSE 'round limit of link \"changed\" reached (2)' END,
                    ?3, CASE WHEN i.number = ?2 THEN 'open' END
             FROM issue i, workflow w WHERE i.number IN (?1, ?2)",
            vec![3, 4, now - 3 * DAY],
        )
        .await;
    }
}

/// The position of `needle` in `body`, failing when it is missing.
fn at(body: &str, needle: &str) -> usize {
    body.find(needle)
        .unwrap_or_else(|| panic!("{needle} is missing"))
}

/// The inbox entry of the sidebar, up to its closing tag.
fn nav_entry(body: &str) -> &str {
    let start = at(body, "href=\"/inbox\"");
    let end = body[start..].find("</a>").unwrap() + start;
    &body[start..end]
}

#[tokio::test]
async fn with_nothing_waiting_the_page_says_so_and_the_navigation_has_no_count() {
    let server = Server::start().await;
    let body = server.page("/inbox").await;
    assert!(body.contains("<h1>Inbox</h1>"), "{body}");
    assert!(body.contains("<h2>Nothing needs you</h2>"), "{body}");
    assert!(body.contains("<h2>Nothing is put aside</h2>"), "{body}");
    assert!(body.contains("<h2>Nothing done yet</h2>"), "{body}");
    assert!(
        !body.contains("id=\"inbox-project\""),
        "no picker without projects to choose from"
    );
    let entry = nav_entry(&body);
    assert!(entry.contains("aria-current=\"page\""), "{entry}");
    assert!(!entry.contains("rail-badge"), "{entry}");
    assert!(!entry.contains("waiting"), "{entry}");
}

#[tokio::test]
async fn every_kind_is_listed_by_what_is_asked_of_the_person() {
    let server = Server::start().await;
    server.every_kind().await;
    let body = server.page("/inbox").await;

    assert!(body.contains("6 things need you"), "{body}");
    let cards = ["inbox-questions", "inbox-decisions", "inbox-stopped"]
        .map(|id| at(&body, &format!("<h2 id=\"{id}\">")));
    assert!(cards.is_sorted(), "{cards:?}");
    // The cards 2; 1, 8 and 3; 4 and 5.
    let held = |from: usize, to: usize| body[from..to].matches("<li class=\"inbox-row\"").count();
    assert_eq!(held(cards[0], cards[1]), 1);
    assert_eq!(held(cards[1], cards[2]), 3);
    assert_eq!(held(cards[2], body.len()), 2);

    // Each item opens its card, a run its own evidence.
    for link in [
        "href=\"/p/DEMO/1\"",
        "href=\"/p/DEMO/2\"",
        "href=\"/p/DEMO/3\"",
        "href=\"/p/DEMO/4\"",
        "href=\"/p/DEMO/5\"",
        "href=\"/p/DEMO/8\"",
        "href=\"/p/DEMO/runs/1\"",
    ] {
        at(&body, link);
    }
    assert!(
        !body.contains("href=\"/p/DEMO/6\""),
        "card 6 waits on nobody"
    );
    assert!(body.contains("<p class=\"inbox-text\">Look at the page.</p>"));
    assert!(body.contains("The card carries the label &quot;hold&quot;"));

    // Card 1 holds up two open cards, so it comes before the older card 8.
    assert!(at(&body, "href=\"/p/DEMO/1\"") < at(&body, "href=\"/p/DEMO/8\""));
    assert!(body.contains("2 cards wait on it"), "{body}");
    assert!(body.contains("1 card waits on it"), "{body}");
}

#[tokio::test]
async fn the_navigation_counts_what_waits_on_every_page() {
    let server = Server::start().await;
    server.every_kind().await;
    for path in ["/inbox", "/runs", "/p/DEMO"] {
        let body = server.page(path).await;
        let entry = nav_entry(&body);
        assert!(entry.contains("6 waiting"), "{path}: {entry}");
        assert!(entry.contains("<span class=\"rail-badge\" aria-hidden=\"true\">6</span>"));
        assert!(body.contains("Inbox (6 waiting)"), "{path}: the phone menu");
    }

    // Settling a decision takes it off the count.
    server
        .sql("UPDATE issue_confirmation SET state = 'confirmed'", vec![])
        .await;
    let body = server.page("/runs").await;
    assert!(nav_entry(&body).contains("4 waiting"));
}

#[tokio::test]
async fn the_project_picker_shows_with_two_projects_and_narrows_the_list() {
    let server = Server::start().await;
    server.every_kind().await;
    let picker = "id=\"inbox-project\"";
    assert!(!server.page("/inbox").await.contains(picker));
    server
        .api("POST", "/projects", json!({"key": "MORE", "name": "More"}))
        .await;
    assert!(server.page("/inbox").await.contains(picker));
    let demo = server.page("/inbox?project=DEMO").await;
    assert!(demo.contains("href=\"/p/DEMO/1\""), "{demo}");

    for path in ["/inbox?project=MORE", "/inbox?project=NOPE"] {
        let none = server.page(path).await;
        assert!(none.contains("<h2>Nothing here needs you</h2>"), "{path}");
        assert!(!none.contains("href=\"/p/DEMO/1\""), "{path}");
        // The total stays the inbox's, not the filter's.
        assert!(none.contains("6 things need you"), "{path}");
    }
}

#[tokio::test]
async fn a_failed_check_of_the_whole_is_listed_with_the_way_to_the_card() {
    let server = Server::start().await;
    server
        .api(
            "POST",
            "/projects",
            json!({"key": "DEMO", "name": "Demo board"}),
        )
        .await;
    server
        .api(
            "POST",
            "/projects/DEMO/issue-types",
            json!({"name": "Task"}),
        )
        .await;
    server
        .api("POST", "/projects/DEMO/issues", json!({"title": "Shop"}))
        .await;
    server
        .sql(
            "INSERT INTO whole_check (issue_id, state, updated)
             SELECT id, 'failed', ?1 FROM issue",
            vec![aurora_store::now_millis()],
        )
        .await;

    let body = server.page("/inbox").await;
    assert!(body.contains("did not pass its check"), "{body}");
    assert!(body.contains("See what is missing"), "{body}");
    assert!(body.contains("complete the card yourself"), "{body}");
}
