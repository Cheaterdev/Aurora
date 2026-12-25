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
    /// - card 5 carries the hold label of the enabled workflow `build`;
    /// - idea 1 has an open question, idea 2 a proposed breakdown.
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
        self.sql(
            "INSERT INTO initiative (id, project_id, name, created, updated)
             VALUES (101, 1, 'A faster board', ?1, ?1), (102, 1, 'Dark exports', ?1, ?1)",
            vec![now - 4 * DAY],
        )
        .await;
        self.sql(
            "INSERT INTO idea_record (id, project_id, number, initiative_id, stage, author_id,
                                      author_kind, created, updated)
             VALUES (1, 1, 1, 101, 'needs_answers', 1, 'person', ?1, ?1),
                    (2, 1, 2, 102, 'breakdown_proposed', 1, 'person', ?1, ?1)",
            vec![now - 4 * DAY],
        )
        .await;
        self.sql(
            "INSERT INTO initiative_requirement (initiative_id, text, kind, position, author_id,
                                                 author_kind, created, updated)
             VALUES (101, 'Which boards?', 'question', 1, 1, 'assistant', ?1, ?1)",
            vec![now - 4 * DAY],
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
    assert!(body.contains("Nothing waits for a person."), "{body}");
    assert!(
        !body.contains("inbox-filters"),
        "no filters for an empty inbox"
    );
    let entry = nav_entry(&body);
    assert!(entry.contains("aria-current=\"page\""), "{entry}");
    assert!(!entry.contains("rail-badge"), "{entry}");
    assert!(!entry.contains("waiting"), "{entry}");
}

#[tokio::test]
async fn every_kind_is_listed_by_project_and_kind_with_its_evidence() {
    let server = Server::start().await;
    server.every_kind().await;
    let body = server.page("/inbox").await;

    assert!(body.contains("8 items wait"), "{body}");
    assert!(body.contains("Demo board"));
    // The kinds in the order of urgency.
    let groups = [
        "To confirm (2)",
        "Runs that need a person (1)",
        "Workflow links to confirm (1)",
        "Workflows waiting at a limit (1)",
        "Held cards (1)",
        "Initiatives with open questions (1)",
        "Initiatives with a proposed breakdown (1)",
    ];
    let places: Vec<usize> = groups.iter().map(|g| at(&body, g)).collect();
    assert!(places.windows(2).all(|w| w[0] < w[1]), "{places:?}");

    // Each item opens its card or idea, a run its own evidence.
    for link in [
        "href=\"/p/DEMO/1\"",
        "href=\"/p/DEMO/2\"",
        "href=\"/p/DEMO/3\"",
        "href=\"/p/DEMO/4\"",
        "href=\"/p/DEMO/5\"",
        "href=\"/p/DEMO/8\"",
        "href=\"/p/DEMO/ideas/1\"",
        "href=\"/p/DEMO/ideas/2\"",
        "href=\"/p/DEMO/runs/1\"",
    ] {
        at(&body, link);
    }
    assert!(
        !body.contains("href=\"/p/DEMO/6\""),
        "card 6 waits on nobody"
    );
    assert!(body.contains("ready for confirmation: look at the page"));
    assert!(body.contains("1 open question(s) about the idea"));
    assert!(body.contains("the card carries the label &quot;hold&quot;"));

    // Card 1 holds up two open cards, so it comes before the older card 8.
    assert!(at(&body, "href=\"/p/DEMO/1\"") < at(&body, "href=\"/p/DEMO/8\""));
    assert!(body.contains("2 open cards wait on it"), "{body}");
    assert!(body.contains("1 open card waits on it"), "{body}");

    // Headings for the project, the kind and the item, for screen readers.
    assert!(body.contains("<h2 id=\"inbox-DEMO\">"), "{body}");
    assert!(
        body.contains("<h3 id=\"inbox-DEMO-confirmation\">"),
        "{body}"
    );
    assert!(body.contains("<h4>"), "{body}");
}

#[tokio::test]
async fn the_navigation_counts_what_waits_on_every_page() {
    let server = Server::start().await;
    server.every_kind().await;
    for path in ["/inbox", "/runs", "/p/DEMO"] {
        let body = server.page(path).await;
        let entry = nav_entry(&body);
        assert!(entry.contains("8 waiting"), "{path}: {entry}");
        assert!(entry.contains("<span class=\"rail-badge\" aria-hidden=\"true\">8</span>"));
        assert!(body.contains("Inbox (8 waiting)"), "{path}: the phone menu");
    }

    // Settling a decision takes it off the count.
    server
        .sql("UPDATE issue_confirmation SET state = 'confirmed'", vec![])
        .await;
    let body = server.page("/runs").await;
    assert!(nav_entry(&body).contains("6 waiting"));
}

#[tokio::test]
async fn the_filters_are_a_plain_form_and_narrow_the_list() {
    let server = Server::start().await;
    server.every_kind().await;
    let body = server.page("/inbox").await;
    at(
        &body,
        "<form class=\"search-filters surface-list inbox-filters\" method=\"get\" action=\"/inbox\">",
    );
    at(
        &body,
        "<select class=\"select\" id=\"inbox-project\" name=\"project\">",
    );
    at(
        &body,
        "<select class=\"select\" id=\"inbox-kind\" name=\"kind\">",
    );
    assert!(!body.contains("Clear filters"));

    let held = server.page("/inbox?kind=held").await;
    assert!(held.contains("href=\"/p/DEMO/5\""), "{held}");
    assert!(!held.contains("href=\"/p/DEMO/1\""));
    assert!(held.contains("<option value=\"held\" selected>"), "{held}");
    assert!(held.contains("Clear filters"));
    // The total stays the inbox's, not the filter's.
    assert!(held.contains("8 items wait"));

    let ideas = server.page("/inbox?project=DEMO&kind=idea_questions").await;
    assert!(ideas.contains("href=\"/p/DEMO/ideas/1\""));
    assert!(!ideas.contains("href=\"/p/DEMO/ideas/2\""));

    for path in ["/inbox?project=NOPE", "/inbox?kind=nonsense"] {
        let none = server.page(path).await;
        assert!(none.contains("Nothing matches these filters."), "{path}");
        assert!(!none.contains("Nothing waits for a person."));
    }
}
