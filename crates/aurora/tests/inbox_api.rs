//! Reading the inbox over `GET /api/v1/inbox` and the MCP tool `get_inbox`:
//! the same items and filters as the page, limited to the projects the caller
//! may use, and nothing to act with. The decisions are written as rows, with
//! no runner or workflow engine, so they stay as written.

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

/// The seeded server and the key of the agent `bot`, which may use DEMO only.
struct Fixture {
    server: Server,
    bot: String,
    bot_id: i64,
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

    async fn request(&self, key: &str, method: &str, path: &str, body: &str) -> (u16, Value) {
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {key}\r\n\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).await.unwrap();
        let status = text.split(' ').nth(1).unwrap().parse().unwrap();
        let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
        (
            status,
            serde_json::from_str(body.trim()).unwrap_or(Value::Null),
        )
    }

    async fn api(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, reply) = self
            .request(
                &self.owner,
                method,
                &format!("/api/v1{path}"),
                &body.to_string(),
            )
            .await;
        assert!((200..300).contains(&status), "{path}: {reply}");
        reply
    }

    /// `GET /api/v1/inbox{query}` with `key`.
    async fn inbox(&self, key: &str, query: &str) -> (u16, Value) {
        self.request(key, "GET", &format!("/api/v1/inbox{query}"), "")
            .await
    }

    /// The `result` of an MCP `tools/call`.
    async fn mcp(&self, key: &str, name: &str, arguments: Value) -> Value {
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        })
        .to_string();
        let (status, reply) = self.request(key, "POST", "/mcp", &body).await;
        assert_eq!(status, 200, "{reply}");
        reply["result"].clone()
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
}

/// Project DEMO with an item of every kind, and project OTHER with one card
/// to confirm:
///
/// - DEMO-1 and DEMO-8 wait for confirmation; DEMO-1 holds up two open cards
///   (it blocks 6, which blocks 7), DEMO-8 is put aside for two days;
/// - DEMO-2's run ended needing a person, and DEMO-2 blocks 7;
/// - DEMO-3 has a workflow link waiting for confirmation;
/// - DEMO-4 has a "Waiting for a person" marker;
/// - DEMO-5 carries the hold label of the enabled workflow `build`;
/// - DEMO idea 1 has an open question, idea 2 a proposed breakdown;
/// - OTHER-1 waits for confirmation.
async fn seeded() -> Fixture {
    let server = Server::start().await;
    let now = aurora_store::now_millis();
    for (key, name) in [("DEMO", "Demo board"), ("OTHER", "Other board")] {
        server
            .api("POST", "/projects", json!({"key": key, "name": name}))
            .await;
        server
            .api(
                "POST",
                &format!("/projects/{key}/issue-types"),
                json!({"name": "Task"}),
            )
            .await;
    }
    for n in 1..=8 {
        server
            .api(
                "POST",
                "/projects/DEMO/issues",
                json!({"title": format!("card {n}")}),
            )
            .await;
    }
    server
        .api(
            "POST",
            "/projects/OTHER/issues",
            json!({"title": "elsewhere"}),
        )
        .await;
    for (from, to) in [(1, 6), (6, 7), (2, 7)] {
        server
            .api(
                "POST",
                &format!("/projects/DEMO/issues/{from}/links"),
                json!({"kind": "blocks", "to": to}),
            )
            .await;
    }
    let made = server
        .api(
            "POST",
            "/agents",
            json!({"name": "bot", "command": "x", "projects": ["DEMO"],
                   "on_assign": false, "on_mention": false, "create_key": true}),
        )
        .await;
    let bot = made["key"].as_str().unwrap().to_string();
    let bot_id = made["agent"]["id"].as_i64().unwrap();
    let hold = server
        .api(
            "POST",
            "/projects/DEMO/labels",
            json!({"name": "hold", "color": "#000000"}),
        )
        .await["id"]
        .as_i64()
        .unwrap();
    server
        .api(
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
    server
        .api("POST", "/projects/DEMO/workflows/build/enable", json!({}))
        .await;
    server
        .api(
            "PATCH",
            "/projects/DEMO/issues/5",
            json!({"labels": [hold]}),
        )
        .await;

    server
        .sql(
            "INSERT INTO issue_confirmation (issue_id, state, note, changed)
             SELECT i.id, 'ready', 'look at the page', ?3
             FROM issue i JOIN project p ON p.id = i.project_id
             WHERE i.number = ?1 AND p.id = ?2",
            vec![1, 1, now - DAY],
        )
        .await;
    server
        .sql(
            "INSERT INTO issue_confirmation (issue_id, state, note, changed)
             SELECT i.id, 'ready', '', ?3
             FROM issue i JOIN project p ON p.id = i.project_id
             WHERE i.number = ?1 AND p.id = ?2",
            vec![8, 1, now - 5 * DAY],
        )
        .await;
    server
        .sql(
            "INSERT INTO issue_confirmation (issue_id, state, note, changed)
             SELECT i.id, 'ready', '', ?3
             FROM issue i JOIN project p ON p.id = i.project_id
             WHERE i.number = ?1 AND p.id = ?2",
            vec![1, 2, now - DAY],
        )
        .await;
    server
        .sql(
            "INSERT INTO run (id, agent_id, issue_id, project_id, reason, status, boot_id,
                              message, created, queued_at, started, finished, duration_ms,
                              outcome, outcome_reason)
             SELECT 1, ?2, id, project_id, 'manual', 'succeeded', 'boot', 'hi', ?3, ?3, ?3,
                    ?3, 0, 'needs_person', 'asked a question'
             FROM issue WHERE number = ?1 AND project_id = 1",
            vec![2, bot_id, now - 2 * DAY],
        )
        .await;
    server
        .sql(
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
             FROM issue i, workflow w WHERE i.number IN (?1, ?2) AND i.project_id = 1",
            vec![3, 4, now - 3 * DAY],
        )
        .await;
    server
        .sql(
            "INSERT INTO initiative (id, project_id, name, created, updated)
             VALUES (101, 1, 'A faster board', ?1, ?1), (102, 1, 'Dark exports', ?1, ?1)",
            vec![now - 4 * DAY],
        )
        .await;
    server
        .sql(
            "INSERT INTO idea_record (id, project_id, number, initiative_id, stage, author_id,
                                      author_kind, created, updated)
             VALUES (1, 1, 1, 101, 'needs_answers', 1, 'person', ?1, ?1),
                    (2, 1, 2, 102, 'breakdown_proposed', 1, 'person', ?1, ?1)",
            vec![now - 4 * DAY],
        )
        .await;
    server
        .sql(
            "INSERT INTO initiative_requirement (initiative_id, text, kind, position, author_id,
                                                 author_kind, created, updated)
             VALUES (101, 'Which boards?', 'question', 1, 1, 'assistant', ?1, ?1)",
            vec![now - 4 * DAY],
        )
        .await;
    server
        .sql(
            "INSERT INTO inbox_triage (project_id, subject, number, deferred_until, deferred)
             VALUES (1, 'card', 8, ?1, ?2)",
            vec![now + 2 * DAY, now],
        )
        .await;
    Fixture {
        server,
        bot,
        bot_id,
    }
}

fn labels(list: &Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|item| item["label"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn the_api_lists_every_item_in_the_inbox_order() {
    let Fixture { server, .. } = seeded().await;
    let (status, inbox) = server.inbox(&server.owner, "").await;
    assert_eq!(status, 200, "{inbox}");
    assert_eq!(inbox["count"], 8, "{inbox}");
    let items = labels(&inbox["items"]);
    assert_eq!(items.len(), 8, "{items:?}");
    // The one holding up the most open cards first, then by what it holds up.
    assert_eq!(items[0], "DEMO-1");
    assert_eq!(items[1], "DEMO-2");
    for wanted in [
        "DEMO-3",
        "DEMO-4",
        "DEMO-5",
        "DEMO idea 1",
        "DEMO idea 2",
        "OTHER-1",
    ] {
        assert!(items.iter().any(|l| l == wanted), "{wanted}: {items:?}");
    }
    assert_eq!(labels(&inbox["deferred"]), vec!["DEMO-8"]);

    let first = &inbox["items"][0];
    assert_eq!(first["kind"], "confirmation");
    assert_eq!(first["project"], "DEMO");
    assert_eq!(first["subject"], "card");
    assert_eq!(first["number"], 1);
    assert_eq!(first["link"], "/p/DEMO/1");
    assert_eq!(first["blocked_cards"], 2);
    assert_eq!(first["assignee"], Value::Null);
    assert_eq!(first["deferred_until"], Value::Null);
    assert_eq!(first["reason"], "ready for confirmation: look at the page");
    assert_eq!(first["signals"].as_array().unwrap().len(), 1);
    assert!(first["age_ms"].as_i64().unwrap() >= DAY);
    assert_eq!(inbox["items"][1]["signals"][0]["run_id"], 1);
    assert!(inbox["deferred"][0]["deferred_until"].as_i64().is_some());
}

#[tokio::test]
async fn the_api_takes_the_page_filters() {
    let Fixture { server, .. } = seeded().await;
    let owner = server.owner.clone();

    let (status, demo) = server.inbox(&owner, "?project=DEMO").await;
    assert_eq!(status, 200, "{demo}");
    assert_eq!(labels(&demo["items"]).len(), 7);
    assert!(!labels(&demo["items"]).contains(&"OTHER-1".to_string()));
    // The count is the caller's whole inbox, before the filters.
    assert_eq!(demo["count"], 8);

    let (_, held) = server.inbox(&owner, "?kind=held").await;
    assert_eq!(labels(&held["items"]), vec!["DEMO-5"]);
    assert_eq!(labels(&held["deferred"]), Vec::<String>::new());

    let (_, confirm) = server
        .inbox(&owner, "?project=DEMO&kind=confirmation")
        .await;
    assert_eq!(labels(&confirm["items"]), vec!["DEMO-1"]);
    assert_eq!(labels(&confirm["deferred"]), vec!["DEMO-8"]);

    // Empty values are no filter, as on the page's form.
    let (_, blank) = server.inbox(&owner, "?project=&kind=").await;
    assert_eq!(labels(&blank["items"]).len(), 8);

    // A project nobody has is simply empty for a person.
    let (status, none) = server.inbox(&owner, "?project=NOPE").await;
    assert_eq!(status, 200, "{none}");
    assert_eq!(labels(&none["items"]).len(), 0);

    let (status, bad) = server.inbox(&owner, "?kind=urgent").await;
    assert_eq!(status, 422, "{bad}");
    assert!(
        bad["error"].as_str().unwrap().contains("needs_person"),
        "{bad}"
    );
    let (status, bad) = server.inbox(&owner, "?sort=age").await;
    assert_eq!(status, 422, "{bad}");
}

#[tokio::test]
async fn a_restricted_agent_reads_only_its_projects() {
    let Fixture { server, bot, .. } = seeded().await;
    let (status, inbox) = server.inbox(&bot, "").await;
    assert_eq!(status, 200, "{inbox}");
    assert_eq!(inbox["count"], 7, "{inbox}");
    let items = labels(&inbox["items"]);
    assert_eq!(items.len(), 7, "{items:?}");
    assert!(items.iter().all(|l| l.starts_with("DEMO")), "{items:?}");
    assert_eq!(labels(&inbox["deferred"]), vec!["DEMO-8"]);

    let (status, refused) = server.inbox(&bot, "?project=OTHER").await;
    assert_eq!(status, 403, "{refused}");
    // A project that does not exist gets the same answer, so the list of
    // projects is not probed.
    let (status, _) = server.inbox(&bot, "?project=NOPE").await;
    assert_eq!(status, 403);
    let (status, demo) = server.inbox(&bot, "?project=DEMO&kind=held").await;
    assert_eq!(status, 200, "{demo}");
    assert_eq!(labels(&demo["items"]), vec!["DEMO-5"]);
}

#[tokio::test]
async fn the_mcp_tool_answers_like_the_api() {
    let Fixture { server, bot, .. } = seeded().await;
    let (_, rest) = server.inbox(&bot, "").await;
    let asked = server.mcp(&bot, "get_inbox", json!({})).await;
    assert_ne!(asked["isError"], true, "{asked}");
    let data = &asked["structuredContent"];
    assert_eq!(data["count"], rest["count"]);
    assert_eq!(labels(&data["items"]), labels(&rest["items"]));
    assert_eq!(labels(&data["deferred"]), labels(&rest["deferred"]));
    let text = asked["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("7 item(s) wait, 1 put aside"), "{text}");
    assert!(text.contains("DEMO-1: ready for confirmation"), "{text}");

    let held = server
        .mcp(
            &bot,
            "get_inbox",
            json!({"project": "DEMO", "kind": "held"}),
        )
        .await;
    assert_eq!(
        labels(&held["structuredContent"]["items"]),
        vec!["DEMO-5"],
        "{held}"
    );

    let refused = server
        .mcp(&bot, "get_inbox", json!({"project": "OTHER"}))
        .await;
    assert_eq!(refused["isError"], true, "{refused}");
    let bad = server
        .mcp(&bot, "get_inbox", json!({"kind": "urgent"}))
        .await;
    assert_eq!(bad["isError"], true, "{bad}");
    let unknown = server
        .mcp(&bot, "get_inbox", json!({"request_id": "r1"}))
        .await;
    assert_eq!(unknown["isError"], true, "{unknown}");

    // The owner sees every project through the tool too.
    let all = server.mcp(&server.owner, "get_inbox", json!({})).await;
    assert_eq!(all["structuredContent"]["count"], 8, "{all}");
}

#[tokio::test]
async fn the_inbox_is_read_only_and_closed_to_a_disabled_agent() {
    let Fixture {
        server,
        bot,
        bot_id,
    } = seeded().await;
    for method in ["POST", "PUT", "PATCH", "DELETE"] {
        let (status, _) = server.request(&bot, method, "/api/v1/inbox", "{}").await;
        assert_eq!(status, 405, "{method}");
    }
    // The MCP tool is a read tool: listed as read-only, and no action tool
    // for the inbox exists.
    let (status, list) = server
        .request(
            &bot,
            "POST",
            "/mcp",
            &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}).to_string(),
        )
        .await;
    assert_eq!(status, 200, "{list}");
    let tools = list["result"]["tools"].as_array().unwrap();
    let inbox_tools: Vec<&Value> = tools
        .iter()
        .filter(|t| t["name"].as_str().unwrap().contains("inbox"))
        .collect();
    assert_eq!(inbox_tools.len(), 1, "{inbox_tools:?}");
    assert_eq!(inbox_tools[0]["name"], "get_inbox");
    assert_eq!(
        inbox_tools[0]["annotations"]["readOnlyHint"], true,
        "{:?}",
        inbox_tools[0]
    );

    server
        .api("POST", &format!("/agents/{bot_id}/disable"), json!({}))
        .await;
    let (status, _) = server.inbox(&bot, "").await;
    assert_eq!(status, 403);
}
