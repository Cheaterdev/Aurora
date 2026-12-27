//! The MCP endpoint over HTTP: protocol, authentication, permissions, tools.

use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;

const DOCS: &str = include_str!("../../../docs/mcp.md");

struct Raw {
    status: u16,
    head: String,
    body: String,
}

impl Raw {
    fn json(&self) -> Value {
        serde_json::from_str(self.body.trim())
            .unwrap_or_else(|_| panic!("not JSON: {} {}", self.status, self.body))
    }

    fn header(&self, name: &str) -> Option<String> {
        self.head.lines().skip(1).find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name)
                .then(|| value.trim().to_string())
        })
    }
}

struct Server {
    addr: std::net::SocketAddr,
    owner: String,
    store: Store,
    _dir: tempfile::TempDir,
    stop: Option<oneshot::Sender<()>>,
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
            owner,
            store,
            _dir: dir,
            stop: Some(stop),
        }
    }

    async fn http(
        &self,
        method: &str,
        path: &str,
        key: Option<&str>,
        extra: &[(&str, &str)],
        body: &str,
    ) -> Raw {
        let mut head = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
        if !extra.iter().any(|(k, _)| k.eq_ignore_ascii_case("host")) {
            head.push_str("Host: localhost\r\n");
        }
        if let Some(key) = key {
            head.push_str(&format!("Authorization: Bearer {key}\r\n"));
        }
        for (name, value) in extra {
            head.push_str(&format!("{name}: {value}\r\n"));
        }
        head.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        ));
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(body.as_bytes()).await.unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).await.unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        Raw {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            head: head.to_string(),
            body: body.to_string(),
        }
    }

    /// A REST call with the owner's key; the body must be a success.
    async fn rest(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let text = body.map(|b| b.to_string()).unwrap_or_default();
        let raw = self
            .http(
                method,
                &format!("/api/v1{path}"),
                Some(&self.owner),
                &[],
                &text,
            )
            .await;
        assert!(
            (200..300).contains(&raw.status),
            "{method} {path}: {} {}",
            raw.status,
            raw.body
        );
        serde_json::from_str(raw.body.trim()).unwrap_or(Value::Null)
    }

    async fn mcp_raw(&self, key: Option<&str>, extra: &[(&str, &str)], body: &str) -> Raw {
        self.http("POST", "/mcp", key, extra, body).await
    }

    /// Posts a JSON-RPC message with the owner's key.
    async fn rpc(&self, message: Value) -> Raw {
        self.mcp_raw(Some(&self.owner), &[], &message.to_string())
            .await
    }

    async fn call_as(&self, key: &str, tool: &str, arguments: Value) -> Value {
        let raw = self
            .mcp_raw(
                Some(key),
                &[],
                &json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                        "params": {"name": tool, "arguments": arguments}})
                .to_string(),
            )
            .await;
        assert_eq!(raw.status, 200, "{tool}: {}", raw.body);
        let reply = raw.json();
        assert!(reply.get("error").is_none(), "{tool}: {reply}");
        reply["result"].clone()
    }

    /// A tool call that must succeed; returns its structured content.
    async fn ok_as(&self, key: &str, tool: &str, arguments: Value) -> Value {
        let result = self.call_as(key, tool, arguments).await;
        assert_eq!(result["isError"], false, "{tool}: {result}");
        result["structuredContent"].clone()
    }

    /// A tool call that must fail; returns the explanation.
    async fn err_as(&self, key: &str, tool: &str, arguments: Value) -> String {
        let result = self.call_as(key, tool, arguments).await;
        assert_eq!(result["isError"], true, "{tool}: {result}");
        result["content"][0]["text"].as_str().unwrap().to_string()
    }

    async fn new_key(&self, user_id: i64, scope: &str) -> (i64, String) {
        let made = self
            .rest(
                "POST",
                "/keys",
                Some(json!({"name": format!("k{user_id}{scope}"), "scope": scope, "user_id": user_id})),
            )
            .await;
        (
            made["id"].as_i64().unwrap(),
            made["key"].as_str().unwrap().to_string(),
        )
    }

    async fn agent(&self, name: &str) -> i64 {
        self.rest("POST", "/users", Some(json!({"name": name})))
            .await["id"]
            .as_i64()
            .unwrap()
    }

    /// Project TRK with the default columns and one issue type.
    async fn project(&self) {
        self.rest(
            "POST",
            "/projects",
            Some(json!({"key": "TRK", "name": "Tracker"})),
        )
        .await;
        self.rest(
            "POST",
            "/projects/TRK/issue-types",
            Some(json!({"name": "Task"})),
        )
        .await;
    }
}

fn request(id: i64, method: &str, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

fn tool_names(list: &Value) -> Vec<String> {
    list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn initialize_negotiates_the_protocol_revision() {
    let server = Server::start().await;
    for (asked, answered) in [
        ("2025-03-26", "2025-03-26"),
        ("2024-11-05", "2024-11-05"),
        ("2025-06-18", "2025-06-18"),
        ("2025-04-30", "2025-03-26"),
        ("2030-01-01", "2025-06-18"),
        ("2023-01-01", "2025-06-18"),
    ] {
        let raw = server
            .rpc(request(
                1,
                "initialize",
                json!({"protocolVersion": asked, "capabilities": {},
                       "clientInfo": {"name": "t", "version": "1"}}),
            ))
            .await;
        assert_eq!(raw.status, 200);
        assert_eq!(
            raw.header("content-type").as_deref(),
            Some("application/json")
        );
        let reply = raw.json();
        assert_eq!(reply["jsonrpc"], "2.0");
        assert_eq!(reply["id"], 1);
        assert_eq!(
            reply["result"]["protocolVersion"], answered,
            "asked {asked}"
        );
        assert_eq!(
            reply["result"]["capabilities"]["tools"]["listChanged"],
            false
        );
        assert_eq!(reply["result"]["serverInfo"]["name"], "aurora");
        assert_eq!(
            reply["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        assert!(reply["result"]["instructions"].as_str().unwrap().len() > 20);
    }
    // The server never issues a session id.
    let raw = server
        .rpc(request(
            2,
            "initialize",
            json!({"protocolVersion": "2025-03-26"}),
        ))
        .await;
    assert!(raw.header("mcp-session-id").is_none());
}

#[tokio::test]
async fn notifications_and_responses_are_accepted_without_a_body() {
    let server = Server::start().await;
    for message in [
        json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 1}}),
        json!({"jsonrpc": "2.0", "id": 7, "result": {}}),
        json!({"jsonrpc": "2.0", "id": 8, "error": {"code": -1, "message": "x"}}),
    ] {
        let raw = server.rpc(message.clone()).await;
        assert_eq!(raw.status, 202, "{message}");
        assert!(raw.body.is_empty(), "{message}: {}", raw.body);
    }
    let ping = server.rpc(request(5, "ping", json!({}))).await;
    assert_eq!(ping.status, 200);
    assert_eq!(
        ping.json(),
        json!({"jsonrpc": "2.0", "id": 5, "result": {}})
    );
}

#[tokio::test]
async fn tools_list_describes_every_tool() {
    let server = Server::start().await;
    let list = server.rpc(request(1, "tools/list", json!({}))).await.json();
    let names = tool_names(&list);
    for expected in [
        "list_projects",
        "get_project",
        "list_issues",
        "get_issue",
        "create_issue",
        "update_issue",
        "move_issue",
        "triage_issue",
        "review_removal",
        "archive_issue",
        "unarchive_issue",
        "add_comment",
        "list_comments",
        "list_artifacts",
        "get_artifact",
        "get_artifact_review",
        "list_test_definitions",
        "get_test_definition",
        "get_validation_policy",
        "attach_artifact",
        "edit_comment",
        "delete_comment",
        "link_issues",
        "unlink_issues",
        "create_follow_up",
        "get_issue_areas",
        "set_issue_areas",
        "set_card_cycle",
        "search",
        "list_documents",
        "get_document",
        "create_document",
        "update_document",
        "list_initiatives",
        "get_current_user",
    ] {
        assert!(names.iter().any(|n| n == expected), "missing {expected}");
    }
    assert!(
        !names
            .iter()
            .any(|n| n.contains("user") && n != "get_current_user")
    );
    for tool in list["result"]["tools"].as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        assert_eq!(tool["inputSchema"]["type"], "object", "{name}");
        assert!(tool["inputSchema"]["properties"].is_object(), "{name}");
        assert!(tool["description"].as_str().unwrap().len() > 20, "{name}");
        assert!(tool["annotations"]["readOnlyHint"].is_boolean(), "{name}");
    }
    let hint = |name: &str| {
        list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap()["annotations"]["readOnlyHint"]
            .clone()
    };
    assert_eq!(hint("get_issue"), true);
    assert_eq!(hint("search"), true);
    assert_eq!(hint("create_issue"), false);
    assert_eq!(hint("move_issue"), false);
}

#[tokio::test]
async fn a_context_with_paths_is_listed_by_the_area_map_tool() {
    let server = Server::start().await;
    server.project().await;
    let owner = server.owner.clone();
    let context = json!({"project": "TRK", "name": "Store", "paths": ["./crates/"]});
    server.ok_as(&owner, "save_project_context", context).await;
    let got = server
        .ok_as(&owner, "get_area_map", json!({"project": "TRK"}))
        .await;
    assert_eq!(
        got["areas"],
        json!([{"name": "@store", "prefixes": ["crates"]}])
    );
}

#[tokio::test]
async fn the_notes_tools_pin_read_and_unpin_for_an_owner() {
    let server = Server::start().await;
    server.project().await;
    let owner = server.owner.clone();
    let none = server
        .ok_as(&owner, "get_coordinator_notes", json!({"project": "TRK"}))
        .await;
    assert_eq!(none["notes"]["pinned"], Value::Null);
    let doc = server
        .ok_as(
            &owner,
            "create_document",
            json!({"project": "TRK", "title": "Notes", "body": "hello"}),
        )
        .await;
    let id = doc["id"].as_i64().expect("document id");
    let pinned = server
        .ok_as(
            &owner,
            "pin_coordinator_notes",
            json!({"project": "TRK", "document": id}),
        )
        .await;
    assert_eq!(pinned["notes"]["pinned"]["document_id"], id);
    assert_eq!(pinned["notes"]["pinned"]["chars"], 5);
    let bad = server
        .err_as(
            &owner,
            "pin_coordinator_notes",
            json!({"project": "TRK", "document": 99999}),
        )
        .await;
    assert!(bad.contains("not found"), "{bad}");
    let gone = server
        .ok_as(&owner, "unpin_coordinator_notes", json!({"project": "TRK"}))
        .await;
    assert_eq!(gone["notes"]["pinned"], Value::Null);
}

#[tokio::test]
async fn every_tool_is_documented_in_docs_mcp_md() {
    let server = Server::start().await;
    let list = server.rpc(request(1, "tools/list", json!({}))).await.json();
    let names = tool_names(&list);
    assert!(names.len() >= 22);
    for name in &names {
        let heading = format!("### `{name}`");
        assert!(
            DOCS.lines().any(|line| line.trim() == heading),
            "docs/mcp.md has no heading {heading}"
        );
    }
    for line in DOCS.lines() {
        if let Some(name) = line
            .strip_prefix("### `")
            .and_then(|rest| rest.strip_suffix('`'))
        {
            assert!(
                names.iter().any(|n| n == name),
                "docs/mcp.md documents {name}, which is not a tool"
            );
        }
    }
}

#[tokio::test]
async fn batches_are_answered_as_batches() {
    let server = Server::start().await;
    let raw = server
        .rpc(json!([
            request(1, "ping", json!({})),
            {"jsonrpc": "2.0", "method": "notifications/initialized"},
            request(2, "tools/list", json!({})),
            request(3, "nope", json!({})),
        ]))
        .await;
    assert_eq!(raw.status, 200);
    let answers = raw.json();
    let answers = answers.as_array().unwrap();
    assert_eq!(answers.len(), 3);
    assert_eq!(answers[0]["id"], 1);
    assert!(answers[1]["result"]["tools"].is_array());
    assert_eq!(answers[2]["error"]["code"], -32601);

    let only_notifications = server
        .rpc(json!([{"jsonrpc": "2.0", "method": "notifications/initialized"}]))
        .await;
    assert_eq!(only_notifications.status, 202);

    let empty = server.rpc(json!([])).await;
    assert_eq!(empty.status, 400);
    assert_eq!(empty.json()["error"]["code"], -32600);
}

#[tokio::test]
async fn malformed_messages_get_json_rpc_errors() {
    let server = Server::start().await;
    let parse = server.mcp_raw(Some(&server.owner), &[], "{not json").await;
    assert_eq!(parse.status, 400);
    assert_eq!(parse.json()["error"]["code"], -32700);
    assert_eq!(parse.json()["id"], Value::Null);

    let empty = server.mcp_raw(Some(&server.owner), &[], "").await;
    assert_eq!(empty.status, 400);
    assert_eq!(empty.json()["error"]["code"], -32700);

    for bad in [
        json!(5),
        json!("text"),
        json!({"foo": 1}),
        json!({"jsonrpc": "1.0", "id": 1, "method": "ping"}),
        json!({"jsonrpc": "2.0", "id": 1, "method": 7}),
        json!({"jsonrpc": "2.0", "id": [1], "method": "ping"}),
    ] {
        let raw = server.rpc(bad.clone()).await;
        assert_eq!(raw.status, 400, "{bad}");
        assert_eq!(raw.json()["error"]["code"], -32600, "{bad}");
    }

    let unknown = server.rpc(request(9, "resources/list", json!({}))).await;
    assert_eq!(unknown.status, 200);
    assert_eq!(unknown.json()["error"]["code"], -32601);
    assert_eq!(unknown.json()["id"], 9);

    for params in [
        request(1, "tools/call", json!({})),
        request(1, "tools/call", json!({"name": 5})),
        request(
            1,
            "tools/call",
            json!({"name": "list_projects", "arguments": [1]}),
        ),
        request(1, "tools/call", json!({"name": "no_such_tool"})),
        request(1, "initialize", json!({})),
    ] {
        let raw = server.rpc(params.clone()).await;
        assert_eq!(raw.json()["error"]["code"], -32602, "{params}");
    }
}

#[tokio::test]
async fn oversized_bodies_are_refused() {
    let server = Server::start().await;
    let big = format!(
        r#"{{"jsonrpc":"2.0","id":1,"method":"ping","params":{{"pad":"{}"}}}}"#,
        "x".repeat(1_100_000)
    );
    let raw = server.mcp_raw(Some(&server.owner), &[], &big).await;
    assert_eq!(raw.status, 413, "{}", raw.body);
    assert_eq!(raw.json()["error"]["code"], -32600);
}

#[tokio::test]
async fn only_post_is_served_and_the_protocol_header_is_checked() {
    let server = Server::start().await;
    for method in ["GET", "DELETE", "PUT"] {
        let raw = server
            .http(method, "/mcp", Some(&server.owner), &[], "")
            .await;
        assert_eq!(raw.status, 405, "{method}");
    }
    let bad = server
        .mcp_raw(
            Some(&server.owner),
            &[("MCP-Protocol-Version", "1999-01-01")],
            &request(1, "ping", json!({})).to_string(),
        )
        .await;
    assert_eq!(bad.status, 400);
    let good = server
        .mcp_raw(
            Some(&server.owner),
            &[("MCP-Protocol-Version", "2025-06-18")],
            &request(1, "ping", json!({})).to_string(),
        )
        .await;
    assert_eq!(good.status, 200);
}

#[tokio::test]
async fn keys_are_required_and_cookies_do_not_count() {
    let server = Server::start().await;
    let ping = request(1, "ping", json!({})).to_string();
    let user = server.agent("bot").await;
    let (id, key) = server.new_key(user, "write").await;
    assert_eq!(server.mcp_raw(Some(&key), &[], &ping).await.status, 200);

    let none = server.mcp_raw(None, &[], &ping).await;
    let bad = server.mcp_raw(Some("aur_nonsense"), &[], &ping).await;
    let cookie = server
        .mcp_raw(None, &[("Cookie", "aurora_session=abc")], &ping)
        .await;
    for raw in [&none, &bad, &cookie] {
        assert_eq!(raw.status, 401, "{}", raw.body);
        let challenge = raw.header("www-authenticate").unwrap();
        assert!(
            challenge.starts_with("Bearer resource_metadata=\"http://"),
            "{challenge}"
        );
        assert!(raw.json()["error"].is_string());
    }

    server.rest("DELETE", &format!("/keys/{id}"), None).await;
    let revoked = server.mcp_raw(Some(&key), &[], &ping).await;
    assert_eq!(revoked.status, 401);
}

#[tokio::test]
async fn the_origin_must_be_this_server_or_localhost() {
    let server = Server::start().await;
    let ping = request(1, "ping", json!({})).to_string();
    let check = |origin: &'static str, host: &'static str| {
        let ping = ping.clone();
        let server = &server;
        async move {
            server
                .mcp_raw(
                    Some(&server.owner),
                    &[("Origin", origin), ("Host", host)],
                    &ping,
                )
                .await
                .status
        }
    };
    assert_eq!(check("https://evil.example", "127.0.0.1:8787").await, 403);
    assert_eq!(check("null", "127.0.0.1:8787").await, 403);
    assert_eq!(check("http://localhost:3000", "127.0.0.1:8787").await, 200);
    assert_eq!(check("http://127.0.0.1:8787", "127.0.0.1:8787").await, 200);
    assert_eq!(
        check("https://tracker.example", "tracker.example").await,
        200
    );
    // The Origin is checked before the key: a hostile page learns nothing.
    let raw = server
        .mcp_raw(None, &[("Origin", "https://evil.example")], &ping)
        .await;
    assert_eq!(raw.status, 403);
}

#[tokio::test]
async fn a_read_key_reads_and_cannot_write() {
    let server = Server::start().await;
    server.project().await;
    let user = server.agent("viewer").await;
    let (_, read) = server.new_key(user, "read").await;

    let projects = server.ok_as(&read, "list_projects", json!({})).await;
    assert_eq!(projects["projects"][0]["key"], "TRK");
    let me = server.ok_as(&read, "get_current_user", json!({})).await;
    assert_eq!(me["scope"], "read");
    assert_eq!(me["user"]["id"], user);

    let text = server
        .err_as(
            &read,
            "create_issue",
            json!({"project": "TRK", "title": "x"}),
        )
        .await;
    assert!(text.contains("read-only"), "{text}");
    for tool in [
        "update_issue",
        "move_issue",
        "add_comment",
        "link_issues",
        "create_document",
    ] {
        let text = server.err_as(&read, tool, json!({})).await;
        assert!(text.contains("read-only"), "{tool}: {text}");
    }
    let issues = server
        .ok_as(&read, "list_issues", json!({"project": "TRK"}))
        .await;
    assert_eq!(issues["total"], 0);
}

#[tokio::test]
async fn an_agent_works_an_issue_through_tools_only() {
    let server = Server::start().await;
    server.project().await;
    let bot = server.agent("bot").await;
    let helper = server.agent("helper").await;
    let (_, key) = server.new_key(bot, "write").await;
    let before = server.rest("GET", "/events?limit=500", None).await["events"]
        .as_array()
        .unwrap()
        .last()
        .unwrap()["id"]
        .as_i64()
        .unwrap();

    let me = server.ok_as(&key, "get_current_user", json!({})).await;
    assert_eq!(me["user"]["name"], "bot");
    assert_eq!(me["role"], "agent");

    let projects = server.ok_as(&key, "list_projects", json!({})).await;
    assert_eq!(projects["projects"][0]["key"], "TRK");
    let project = server
        .ok_as(&key, "get_project", json!({"project": "TRK"}))
        .await;
    let states: Vec<&str> = project["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["state_type"].as_str().unwrap())
        .collect();
    assert!(
        states.contains(&"started") && states.contains(&"completed"),
        "{states:?}"
    );
    assert_eq!(project["issue_types"][0]["name"], "Task");
    server
        .rest("POST", "/projects/TRK/labels", Some(json!({"name": "bug"})))
        .await;

    let created = server
        .ok_as(
            &key,
            "create_issue",
            json!({"project": "TRK", "title": "Ship the MCP endpoint",
                   "description": "needle", "priority": "high", "labels": ["bug"]}),
        )
        .await;
    assert_eq!(created["identifier"], "TRK-1");
    let second = server
        .ok_as(
            &key,
            "create_issue",
            json!({"project": "TRK", "title": "Docs", "type": "task"}),
        )
        .await;
    assert_eq!(second["number"], 2);

    let updated = server
        .ok_as(
            &key,
            "update_issue",
            json!({"issue": "TRK-1", "title": "Ship MCP", "priority": null, "assignee": "helper"}),
        )
        .await;
    assert_eq!(updated["title"], "Ship MCP");
    assert_eq!(updated["priority"], Value::Null);
    assert_eq!(updated["assignee_id"], helper);
    assert_eq!(updated["description"], "needle");

    let moved = server
        .ok_as(
            &key,
            "move_issue",
            json!({"issue": "TRK-1", "state_type": "started"}),
        )
        .await;
    let issue = server.rest("GET", "/projects/TRK/issues/1", None).await;
    assert_eq!(moved["column_id"], issue["column_id"]);
    let by_name = server
        .ok_as(
            &key,
            "move_issue",
            json!({"project": "TRK", "number": 1, "column": "done"}),
        )
        .await;
    assert_ne!(by_name["column_id"], moved["column_id"]);

    let comment = server
        .ok_as(
            &key,
            "add_comment",
            json!({"issue": "TRK-1", "body": "ping @helper please review"}),
        )
        .await;
    assert_eq!(comment["mentions"][0]["name"], "helper");
    assert_eq!(comment["author"]["id"], bot);

    let linked = server
        .ok_as(
            &key,
            "link_issues",
            json!({"issue": "TRK-1", "to": "TRK-2", "kind": "blocks"}),
        )
        .await;
    assert_eq!(linked["link"]["kind"], "blocks");

    let found = server.ok_as(&key, "search", json!({"q": "needle"})).await;
    assert_eq!(found["hits"][0]["issue"]["identifier"], "TRK-1");
    let direct = server.ok_as(&key, "search", json!({"q": "TRK-2"})).await;
    assert_eq!(direct["hits"][0]["exact"], true);

    let detail = server
        .ok_as(&key, "get_issue", json!({"issue": "TRK-1"}))
        .await;
    assert_eq!(detail["links"]["blocks"][0]["identifier"], "TRK-2");
    assert_eq!(detail["comments_count"], 1);
    assert_eq!(detail["label_names"][0], "bug");
    let blocked = server
        .ok_as(&key, "get_issue", json!({"issue": "TRK-2"}))
        .await;
    // TRK-1 is in a completed column, so it no longer blocks.
    assert_eq!(blocked["blocked"], false);
    assert_eq!(blocked["links"]["blocked_by"][0]["identifier"], "TRK-1");

    let comments = server
        .ok_as(&key, "list_comments", json!({"issue": "TRK-1"}))
        .await;
    let id = comments["comments"][0]["id"].as_i64().unwrap();
    server
        .ok_as(
            &key,
            "edit_comment",
            json!({"issue": "TRK-1", "comment_id": id, "body": "done"}),
        )
        .await;
    server
        .ok_as(
            &key,
            "delete_comment",
            json!({"project": "TRK", "comment_id": id}),
        )
        .await;
    server
        .ok_as(
            &key,
            "unlink_issues",
            json!({"issue": "TRK-1", "link_id": linked["link"]["id"]}),
        )
        .await;

    let set = server
        .ok_as(
            &key,
            "set_issue_areas",
            json!({"issue": "TRK-1", "areas": ["./Crates\\x/", "@Store"]}),
        )
        .await;
    assert_eq!(set["areas"]["areas"], json!(["Crates/x", "@store"]));
    let got = server
        .ok_as(&key, "get_issue_areas", json!({"issue": "TRK-1"}))
        .await;
    assert_eq!(got["areas"]["areas"], json!(["Crates/x", "@store"]));
    assert_eq!(got["areas"]["state"], "unchecked");

    // The area map: anyone reads; it changes only through project contexts.
    let none = server
        .ok_as(&key, "get_area_map", json!({"project": "TRK"}))
        .await;
    assert_eq!(none["areas"], json!([]));

    let listed = server
        .ok_as(
            &key,
            "list_issues",
            json!({"project": "TRK", "state_type": "completed"}),
        )
        .await;
    assert_eq!(listed["issues"][0]["identifier"], "TRK-1");
    let archived = server
        .ok_as(&key, "archive_issue", json!({"issue": "TRK-1"}))
        .await;
    assert_eq!(archived["archived"], true);
    server
        .ok_as(&key, "unarchive_issue", json!({"issue": "TRK-1"}))
        .await;
    server
        .ok_as(&key, "archive_issue", json!({"issue": "TRK-1"}))
        .await;

    let events = server
        .rest("GET", &format!("/events?after={before}&limit=500"), None)
        .await;
    let events = events["events"].as_array().unwrap();
    let kinds: Vec<&str> = events.iter().map(|e| e["kind"].as_str().unwrap()).collect();
    for expected in [
        "issue.created",
        "issue.updated",
        "issue.moved",
        "comment.created",
        "comment.edited",
        "comment.deleted",
        "mention.created",
        "link.added",
        "link.removed",
        "issue.archived",
    ] {
        assert!(kinds.contains(&expected), "no {expected} in {kinds:?}");
    }
    for event in events {
        if event["kind"].as_str().unwrap().starts_with("label.") {
            continue; // the label was made over REST by the owner
        }
        assert_eq!(event["actor"], bot, "{event}");
    }
}

#[tokio::test]
async fn documents_and_initiatives_are_reachable() {
    let server = Server::start().await;
    server.project().await;
    server
        .rest(
            "POST",
            "/projects/TRK/initiatives",
            Some(json!({"name": "Launch", "status": "active"})),
        )
        .await;
    let user = server.agent("bot").await;
    let (_, key) = server.new_key(user, "write").await;

    let initiatives = server
        .ok_as(
            &key,
            "list_initiatives",
            json!({"project": "TRK", "status": "active"}),
        )
        .await;
    assert_eq!(initiatives["initiatives"][0]["name"], "Launch");
    let initiative = initiatives["initiatives"][0]["id"].as_i64().unwrap();
    let issue = server
        .ok_as(
            &key,
            "create_issue",
            json!({"project": "TRK", "title": "In launch", "initiative": initiative}),
        )
        .await;
    assert_eq!(issue["initiative_id"], initiative);
    let project = server
        .ok_as(&key, "get_project", json!({"project": "TRK"}))
        .await;
    assert_eq!(project["initiatives"][0]["progress"]["total"], 1);

    let doc = server
        .ok_as(
            &key,
            "create_document",
            json!({"project": "TRK", "title": "Plan", "body": "# Plan\nzebra"}),
        )
        .await;
    let id = doc["id"].as_i64().unwrap();
    let listed = server
        .ok_as(&key, "list_documents", json!({"project": "TRK"}))
        .await;
    assert_eq!(listed["documents"][0]["title"], "Plan");
    assert!(listed["documents"][0].get("body").is_none());
    let read = server
        .ok_as(&key, "get_document", json!({"project": "TRK", "id": id}))
        .await;
    assert_eq!(read["revision"], 1);
    let updated = server
        .ok_as(
            &key,
            "update_document",
            json!({"project": "TRK", "id": id, "body": "# Plan v2", "base_revision": 1}),
        )
        .await;
    assert_eq!(updated["revision"], 2);
    let text = server
        .err_as(
            &key,
            "update_document",
            json!({"project": "TRK", "id": id, "body": "stale", "base_revision": 1}),
        )
        .await;
    assert!(text.contains("conflict"), "{text}");
    let cut = server
        .ok_as(
            &key,
            "get_document",
            json!({"project": "TRK", "id": id, "max_body_chars": 4}),
        )
        .await;
    assert_eq!(cut["body"], "# Pl");
    assert_eq!(cut["body_truncated"], true);
}

#[tokio::test]
async fn tool_failures_are_results_that_say_what_to_fix() {
    let server = Server::start().await;
    server.project().await;
    let user = server.agent("bot").await;
    let (_, key) = server.new_key(user, "write").await;
    for title in ["a", "b"] {
        server
            .ok_as(
                &key,
                "create_issue",
                json!({"project": "TRK", "title": title}),
            )
            .await;
    }

    let text = server
        .err_as(&key, "get_issue", json!({"issue": "TRK-99"}))
        .await;
    assert!(text.contains("not found"), "{text}");
    let text = server
        .err_as(&key, "get_issue", json!({"issue": "garbage"}))
        .await;
    assert!(text.contains("TRK-12"), "{text}");
    let text = server.err_as(&key, "get_issue", json!({})).await;
    assert!(text.contains("`issue`"), "{text}");
    let text = server
        .err_as(&key, "get_project", json!({"project": "NOPE"}))
        .await;
    assert!(text.contains("not found"), "{text}");

    let text = server
        .err_as(
            &key,
            "move_issue",
            json!({"issue": "TRK-1", "column": "Nowhere"}),
        )
        .await;
    assert!(
        text.contains("its columns are") && text.contains("Backlog"),
        "{text}"
    );
    let text = server
        .err_as(
            &key,
            "move_issue",
            json!({"issue": "TRK-1", "column_id": 999999}),
        )
        .await;
    assert!(text.contains("columns"), "{text}");
    let text = server
        .err_as(&key, "move_issue", json!({"issue": "TRK-1"}))
        .await;
    assert!(text.contains("column_id, column or state_type"), "{text}");

    server
        .ok_as(
            &key,
            "link_issues",
            json!({"issue": "TRK-1", "to": 2, "kind": "blocks"}),
        )
        .await;
    let text = server
        .err_as(
            &key,
            "link_issues",
            json!({"issue": "TRK-2", "to": 1, "kind": "blocks"}),
        )
        .await;
    assert!(text.contains("cycle"), "{text}");
    let text = server
        .err_as(
            &key,
            "link_issues",
            json!({"issue": "TRK-1", "to": 1, "kind": "relates"}),
        )
        .await;
    assert!(text.starts_with("invalid"), "{text}");
    let text = server
        .err_as(
            &key,
            "link_issues",
            json!({"issue": "TRK-1", "to": 2, "kind": "sideways"}),
        )
        .await;
    assert!(
        text.contains("blocks, blocked_by, relates or duplicates"),
        "{text}"
    );

    let text = server
        .err_as(&key, "update_issue", json!({"issue": "TRK-1"}))
        .await;
    assert!(text.contains("nothing to change"), "{text}");
    let text = server
        .err_as(
            &key,
            "update_issue",
            json!({"issue": "TRK-1", "colour": "red"}),
        )
        .await;
    assert!(
        text.contains("unknown argument") && text.contains("colour"),
        "{text}"
    );
    let text = server
        .err_as(
            &key,
            "update_issue",
            json!({"issue": "TRK-1", "priority": "huge"}),
        )
        .await;
    assert!(text.contains("urgent, high, medium or low"), "{text}");
    let text = server
        .err_as(
            &key,
            "create_issue",
            json!({"project": "TRK", "title": "x", "labels": ["nope"]}),
        )
        .await;
    assert!(text.contains("no label"), "{text}");
    let text = server
        .err_as(&key, "create_issue", json!({"project": "TRK", "title": 5}))
        .await;
    assert!(text.contains("`title`"), "{text}");
    let text = server
        .err_as(&key, "add_comment", json!({"issue": "TRK-1", "body": ""}))
        .await;
    assert!(text.starts_with("invalid"), "{text}");
}

#[tokio::test]
async fn lists_are_bounded_and_paged() {
    let server = Server::start().await;
    server.project().await;
    let user = server.agent("bot").await;
    let (_, key) = server.new_key(user, "write").await;
    let long = "y".repeat(2000);
    for n in 0..3 {
        server
            .ok_as(
                &key,
                "create_issue",
                json!({"project": "TRK", "title": format!("issue {n}"), "description": long}),
            )
            .await;
    }
    let page = server
        .ok_as(&key, "list_issues", json!({"project": "TRK", "limit": 2}))
        .await;
    assert_eq!(page["issues"].as_array().unwrap().len(), 2);
    assert_eq!(page["total"], 3);
    assert_eq!(page["next_offset"], 2);
    assert_eq!(page["issues"][0]["description_truncated"], true);
    assert_eq!(
        page["issues"][0]["description"].as_str().unwrap().len(),
        300
    );
    let rest = server
        .ok_as(
            &key,
            "list_issues",
            json!({"project": "TRK", "limit": 2, "offset": 2}),
        )
        .await;
    assert_eq!(rest["issues"].as_array().unwrap().len(), 1);
    assert!(rest.get("next_offset").is_none());
    let full = server
        .ok_as(&key, "get_issue", json!({"issue": "TRK-1"}))
        .await;
    assert_eq!(full["description"].as_str().unwrap().len(), 2000);

    let result = server
        .call_as(&key, "list_issues", json!({"project": "TRK"}))
        .await;
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("TRK-1")
    );
    assert!(
        result["content"][1]["text"]
            .as_str()
            .unwrap()
            .starts_with('{')
    );
}

#[tokio::test]
async fn automation_tools_manage_rules_with_the_rights_of_the_api() {
    let server = Server::start().await;
    server.project().await;
    let key_of = |made: Value| made["key"].as_str().unwrap().to_string();
    let flagged = key_of(
        server
            .rest(
                "POST",
                "/agents",
                Some(
                    json!({"name": "flagged", "command": "x", "projects": ["TRK"],
                            "manage_automations": true, "create_key": true}),
                ),
            )
            .await,
    );
    let plain = key_of(
        server
            .rest(
                "POST",
                "/agents",
                Some(json!({"name": "plain", "command": "x", "projects": ["TRK"],
                            "create_key": true})),
            )
            .await,
    );
    let owner = server.owner.clone();
    let rule = |name: &str| {
        json!({"project": "TRK", "name": name, "trigger": "issue.created",
               "actions": [{"kind": "comment", "text": "hi {issue}"}]})
    };

    // Creating is safe to repeat with a request id.
    let mut with_id = rule("greet");
    with_id["request_id"] = json!("automation-create-0001");
    let made = server
        .ok_as(&owner, "create_automation", with_id.clone())
        .await;
    let again = server.ok_as(&owner, "create_automation", with_id).await;
    assert_eq!(made["id"], again["id"]);
    let id = made["id"].as_i64().unwrap();
    assert_eq!(made["enabled"], true);

    // Everyone with access reads; only the permitted write.
    let list = server
        .ok_as(&plain, "list_automations", json!({"project": "TRK"}))
        .await;
    assert_eq!(list["automations"].as_array().unwrap().len(), 1);
    let one = server
        .ok_as(
            &plain,
            "get_automation",
            json!({"project": "TRK", "id": id}),
        )
        .await;
    assert_eq!(one["name"], "greet");
    let why = server
        .err_as(&plain, "create_automation", rule("mine"))
        .await;
    assert!(why.contains("manage_automations"), "{why}");
    let why = server
        .err_as(
            &plain,
            "disable_automation",
            json!({"project": "TRK", "id": id}),
        )
        .await;
    assert!(why.contains("not allowed"), "{why}");

    // The flagged agent changes, turns off and on, reads the log and deletes.
    let renamed = server
        .ok_as(
            &flagged,
            "update_automation",
            json!({"project": "TRK", "id": id, "name": "welcome",
                   "condition": {"field": "title", "op": "contains", "value": "bug"}}),
        )
        .await;
    assert_eq!(renamed["name"], "welcome");
    let off = server
        .ok_as(
            &flagged,
            "disable_automation",
            json!({"project": "TRK", "id": id}),
        )
        .await;
    assert_eq!(off["enabled"], false);
    let on = server
        .ok_as(
            &flagged,
            "enable_automation",
            json!({"project": "TRK", "id": id}),
        )
        .await;
    assert_eq!(on["enabled"], true);
    let log = server
        .ok_as(
            &flagged,
            "list_automation_firings",
            json!({"project": "TRK"}),
        )
        .await;
    assert_eq!(log["firings"].as_array().unwrap().len(), 0);
    let why = server
        .err_as(
            &flagged,
            "update_automation",
            json!({"project": "TRK", "id": id}),
        )
        .await;
    assert!(why.contains("nothing to change"), "{why}");
    let mut bad = rule("bad");
    bad["trigger"] = json!("nope");
    let why = server.err_as(&flagged, "create_automation", bad).await;
    assert!(why.starts_with("invalid:"), "{why}");
    server
        .ok_as(
            &flagged,
            "delete_automation",
            json!({"project": "TRK", "id": id}),
        )
        .await;
    let list = server
        .ok_as(&owner, "list_automations", json!({"project": "TRK"}))
        .await;
    assert_eq!(list["automations"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn webhook_tools_follow_the_rights_of_the_api_and_show_the_secret_once() {
    use sha2::{Digest, Sha256};
    let server = Server::start().await;
    server.project().await;
    let member = "aur_mcp_member_not_a_secret".to_string();
    let hash = format!("{:x}", Sha256::digest(member.as_bytes()));
    server
        .store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (7, 'member', 'human', 'member')",
                [],
            )?;
            tx.execute(
                "INSERT INTO api_key (user_id, name, prefix, key_hash, scope, created)
                 VALUES (7, 'tests', 'aur_mcp_', ?1, 'write', 1)",
                [hash],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let made = server
        .rest(
            "POST",
            "/agents",
            Some(json!({"name": "bot", "command": "x", "projects": ["TRK"],
                        "manage_automations": true, "create_key": true})),
        )
        .await;
    let agent = made["key"].as_str().unwrap().to_string();
    let mut extension_keys = Vec::new();
    for (name, permissions) in [
        ("no-hooks", json!(["issues.read"])),
        ("hooks", json!(["webhooks.manage"])),
    ] {
        let made = server
            .rest(
                "POST",
                "/extensions",
                Some(json!({"name": name, "version": "1.0.0", "api_version": 1,
                            "permissions": permissions})),
            )
            .await;
        extension_keys.push(made["key"].as_str().unwrap().to_string());
    }
    let (without, with) = (extension_keys[0].clone(), extension_keys[1].clone());
    let owner = server.owner.clone();
    let hook = |name: &str| {
        json!({"project": "TRK", "name": name, "url": "https://hooks.example.com/a",
               "kinds": ["issue.*"]})
    };

    // The owner makes one; the secret comes once and a repeat does not show it.
    let mut with_id = hook("deploys");
    with_id["request_id"] = json!("webhook-create-0001");
    let made = server
        .ok_as(&owner, "create_webhook", with_id.clone())
        .await;
    let secret = made["secret"].as_str().unwrap().to_string();
    assert!(secret.starts_with("whsec_"), "{made}");
    let id = made["id"].as_i64().unwrap();
    assert_eq!(made["enabled"], true);
    let again = server.ok_as(&owner, "create_webhook", with_id).await;
    assert_eq!(again["id"], json!(id));
    assert_eq!(again["secret"], Value::Null);
    assert_eq!(again["secret_replayed"], true);
    assert!(!again.to_string().contains(&secret));

    // Reads never carry the secret.
    for (tool, arguments) in [
        ("list_webhooks", json!({"project": "TRK"})),
        ("get_webhook", json!({"project": "TRK", "id": id})),
        (
            "list_webhook_deliveries",
            json!({"project": "TRK", "id": id}),
        ),
    ] {
        let got = server.ok_as(&owner, tool, arguments).await;
        assert!(!got.to_string().contains("whsec_"), "{tool}");
    }
    let list = server
        .ok_as(&owner, "list_webhooks", json!({"project": "TRK"}))
        .await;
    assert_eq!(list["webhooks"].as_array().unwrap().len(), 1);
    let log = server
        .ok_as(
            &owner,
            "list_webhook_deliveries",
            json!({"project": "TRK", "id": id, "state": "failed", "limit": 5}),
        )
        .await;
    assert_eq!(log["deliveries"].as_array().unwrap().len(), 0);
    let why = server
        .err_as(
            &owner,
            "list_webhook_deliveries",
            json!({"project": "TRK", "id": id, "delivery": 999}),
        )
        .await;
    assert!(why.contains("not found"), "{why}");
    let why = server
        .err_as(
            &owner,
            "list_webhook_deliveries",
            json!({"project": "TRK", "id": id, "state": "nope"}),
        )
        .await;
    assert!(why.starts_with("invalid:"), "{why}");

    // A member reads the webhook and its log, and changes nothing.
    let seen = server
        .ok_as(&member, "list_webhooks", json!({"project": "TRK"}))
        .await;
    assert_eq!(seen["webhooks"].as_array().unwrap().len(), 1);
    server
        .ok_as(&member, "get_webhook", json!({"project": "TRK", "id": id}))
        .await;
    server
        .ok_as(
            &member,
            "list_webhook_deliveries",
            json!({"project": "TRK", "id": id}),
        )
        .await;
    for (tool, arguments) in [
        ("create_webhook", hook("by-member")),
        (
            "update_webhook",
            json!({"project": "TRK", "id": id, "name": "mine"}),
        ),
        ("enable_webhook", json!({"project": "TRK", "id": id})),
        ("disable_webhook", json!({"project": "TRK", "id": id})),
        ("delete_webhook", json!({"project": "TRK", "id": id})),
    ] {
        let why = server.err_as(&member, tool, arguments).await;
        assert!(why.contains("only the owner"), "{tool}: {why}");
    }

    // An agent cannot use webhooks at all, not even to read.
    for (tool, arguments) in [
        ("list_webhooks", json!({"project": "TRK"})),
        ("get_webhook", json!({"project": "TRK", "id": id})),
        (
            "list_webhook_deliveries",
            json!({"project": "TRK", "id": id}),
        ),
        ("create_webhook", hook("by-agent")),
        ("delete_webhook", json!({"project": "TRK", "id": id})),
    ] {
        let why = server.err_as(&agent, tool, arguments).await;
        assert!(why.contains("agents cannot use webhooks"), "{tool}: {why}");
    }

    // An extension sees and may call the tools only with webhooks.manage.
    let tools_of = |key: String| {
        let server = &server;
        async move {
            let raw = server
                .mcp_raw(
                    Some(&key),
                    &[],
                    &request(1, "tools/list", json!({})).to_string(),
                )
                .await;
            tool_names(&raw.json())
        }
    };
    assert!(
        !tools_of(without.clone())
            .await
            .iter()
            .any(|name| name.contains("webhook"))
    );
    let why = server
        .err_as(&without, "list_webhooks", json!({"project": "TRK"}))
        .await;
    assert!(why.contains("webhooks.manage"), "{why}");
    assert!(
        tools_of(with.clone())
            .await
            .iter()
            .any(|name| name == "list_webhooks")
    );
    let seen = server
        .ok_as(&with, "list_webhooks", json!({"project": "TRK"}))
        .await;
    assert_eq!(seen["webhooks"].as_array().unwrap().len(), 1);

    // The owner changes, switches and deletes; bad input is refused with a reason.
    let renamed = server
        .ok_as(
            &owner,
            "update_webhook",
            json!({"project": "TRK", "id": id, "name": "releases", "kinds": ["issue.moved"]}),
        )
        .await;
    assert_eq!(renamed["name"], "releases");
    assert_eq!(renamed["kinds"], json!(["issue.moved"]));
    let off = server
        .ok_as(
            &owner,
            "disable_webhook",
            json!({"project": "TRK", "id": id}),
        )
        .await;
    assert_eq!(off["enabled"], false);
    let on = server
        .ok_as(
            &owner,
            "enable_webhook",
            json!({"project": "TRK", "id": id}),
        )
        .await;
    assert_eq!(on["enabled"], true);
    let why = server
        .err_as(
            &owner,
            "update_webhook",
            json!({"project": "TRK", "id": id}),
        )
        .await;
    assert!(why.contains("nothing to change"), "{why}");
    let mut plain = hook("plain");
    plain["url"] = json!("http://hooks.example.com/a");
    let why = server.err_as(&owner, "create_webhook", plain).await;
    assert!(why.starts_with("invalid:"), "{why}");
    let mut none = hook("none");
    none.as_object_mut().unwrap().remove("kinds");
    let why = server.err_as(&owner, "create_webhook", none).await;
    assert!(why.contains("kinds"), "{why}");
    server
        .ok_as(
            &owner,
            "delete_webhook",
            json!({"project": "TRK", "id": id}),
        )
        .await;
    let list = server
        .ok_as(&owner, "list_webhooks", json!({"project": "TRK"}))
        .await;
    assert_eq!(list["webhooks"].as_array().unwrap().len(), 0);
    // The one-time secret was never written to the request log.
    let kept: i64 = server
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM request_log WHERE response_body LIKE '%whsec_%'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(kept, 0);
}

#[tokio::test]
async fn artifacts_can_be_listed_and_read() {
    use aurora_store::artifacts::{Content, NewArtifact, NewRevision, add_artifact};
    use aurora_store::auth::{Principal, Role, Scope};

    let server = Server::start().await;
    server.project().await;
    server
        .rest(
            "POST",
            "/projects/TRK/issues",
            Some(json!({"title": "one"})),
        )
        .await;
    let owner = Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    };
    server
        .store
        .write(move |tx| {
            add_artifact(
                tx,
                10,
                &owner,
                "TRK",
                1,
                NewArtifact {
                    name: "build".into(),
                    kind: None,
                    revision: NewRevision {
                        content: Content::External {
                            reference: "https://example.test/b/1".into(),
                        },
                        media_type: "application/zip".into(),
                        run_id: None,
                        source_revision: Some("abc".into()),
                    },
                },
            )
        })
        .await
        .unwrap();
    let key = server.owner.clone();
    let listed = server
        .ok_as(&key, "list_artifacts", json!({"issue": "TRK-1"}))
        .await;
    assert_eq!(listed["artifacts"][0]["name"], "build");
    assert_eq!(listed["artifacts"][0]["latest"]["number"], 1);
    let id = listed["artifacts"][0]["id"].as_i64().unwrap();
    let got = server
        .ok_as(
            &key,
            "get_artifact",
            json!({"project": "TRK", "artifact_id": id}),
        )
        .await;
    assert_eq!(got["revisions"][0]["source_revision"], "abc");
    assert_eq!(got["revisions"][0]["reference"], "https://example.test/b/1");
    assert!(got["download"].as_str().unwrap().contains("/artifacts/"));
}

/// A registered agent with a key and one running run on TRK-1, working in
/// `folder`; returns the run's key and id.
async fn running_agent(server: &Server, folder: &std::path::Path) -> (String, i64) {
    server.project().await;
    server
        .rest(
            "POST",
            "/projects/TRK/issues",
            Some(json!({"title": "one"})),
        )
        .await;
    let made = server
        .rest(
            "POST",
            "/agents",
            Some(
                json!({"name": "painter", "command": "x", "projects": ["TRK"],
                        "work_dir": folder.to_str().unwrap(), "create_key": true}),
            ),
        )
        .await;
    let key = made["key"].as_str().unwrap().to_string();
    let run = server
        .store
        .write(|tx| {
            let (agent, user): (i64, i64) =
                tx.query_row("SELECT id, user_id FROM agent", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
            let key_id: i64 =
                tx.query_row("SELECT id FROM api_key WHERE user_id = ?1", [user], |r| {
                    r.get(0)
                })?;
            tx.execute(
                "INSERT INTO run (agent_id, issue_id, project_id, reason, status, boot_id,
                                  message, created, key_id)
                 SELECT ?1, i.id, i.project_id, 'manual', 'running', 'b', 'm', 1, ?2
                 FROM issue i WHERE i.number = 1",
                [agent, key_id],
            )?;
            Ok(tx.last_insert_rowid())
        })
        .await
        .unwrap();
    (key, run)
}

#[tokio::test]
async fn an_agent_attaches_files_of_its_run_with_provenance_it_cannot_set() {
    let folder = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(folder.path().join("out")).unwrap();
    std::fs::write(folder.path().join("out/shot.png"), b"png-bytes").unwrap();
    std::fs::write(folder.path().join("out/shot2.png"), b"other-bytes").unwrap();
    let secret = folder.path().parent().unwrap().join("aurora-secret.txt");
    std::fs::write(&secret, b"no").unwrap();
    let server = Server::start().await;
    let (key, run) = running_agent(&server, folder.path()).await;

    let args = json!({"name": "shot", "media_type": "image/png", "path": "out/shot.png",
                      "note": "first try", "request_id": "attach-request-1"});
    let first = server.ok_as(&key, "attach_artifact", args.clone()).await;
    assert_eq!(first["run_id"], run);
    assert_eq!(first["agent"], "painter");
    let latest = &first["artifact"]["latest"];
    assert_eq!(latest["run_id"], run);
    assert_eq!(latest["size"], 9);
    assert_eq!(latest["note"], "first try");
    assert_eq!(first["artifact"]["kind"], "image");
    // The folder is not a git working copy: there is no source revision.
    assert!(latest["source_revision"].is_null(), "{latest}");

    // The same request id changes nothing.
    let again = server.ok_as(&key, "attach_artifact", args).await;
    assert_eq!(again["artifact"]["revision_count"], 1);
    let listed = server
        .ok_as(&key, "list_artifacts", json!({"issue": "TRK-1"}))
        .await;
    assert_eq!(listed["artifacts"].as_array().unwrap().len(), 1);
    assert_eq!(listed["artifacts"][0]["revision_count"], 1);

    // The same name adds a revision, content as base64 works too.
    let second = server
        .ok_as(
            &key,
            "attach_artifact",
            json!({"name": "shot", "media_type": "image/png", "path": "out/shot2.png"}),
        )
        .await;
    assert_eq!(second["artifact"]["revision_count"], 2);
    let third = server
        .ok_as(
            &key,
            "attach_artifact",
            json!({"name": "notes", "media_type": "text/plain", "content_base64": "aGVsbG8="}),
        )
        .await;
    assert_eq!(third["artifact"]["latest"]["size"], 5);

    // The run record lists what it attached, with links.
    let record = server.rest("GET", &format!("/runs/{run}"), None).await;
    let attached = record["run"]["artifacts"]
        .as_array()
        .or_else(|| record["artifacts"].as_array())
        .unwrap_or_else(|| panic!("{record}"));
    assert_eq!(attached.len(), 3, "{record}");
    assert!(
        attached[0]["link"]
            .as_str()
            .unwrap()
            .contains("/artifacts/")
    );
    let events = server
        .rest("GET", "/events?limit=500", None)
        .await
        .to_string();
    assert!(events.contains("run.artifact_attached"));

    // Nothing names a run, a card or a source revision.
    for forged in [
        json!({"run_id": run + 1}),
        json!({"source_revision": "deadbeef"}),
        json!({"issue": "TRK-2"}),
    ] {
        let mut args =
            json!({"name": "x", "media_type": "text/plain", "content_base64": "aGVsbG8="});
        args.as_object_mut()
            .unwrap()
            .extend(forged.as_object().unwrap().clone());
        server.err_as(&key, "attach_artifact", args).await;
    }
    assert_eq!(
        server
            .ok_as(&key, "list_artifacts", json!({"issue": "TRK-1"}))
            .await["artifacts"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    // Paths outside the working copy are refused, whichever way they point.
    for path in [
        "../aurora-secret.txt".to_string(),
        secret.to_str().unwrap().to_string(),
        "out/../../aurora-secret.txt".to_string(),
        "out".to_string(),
        "missing.png".to_string(),
    ] {
        let why = server
            .err_as(
                &key,
                "attach_artifact",
                json!({"name": "leak", "media_type": "text/plain", "path": path}),
            )
            .await;
        assert!(
            !why.contains("aurora-secret") || why.contains("outside"),
            "{why}"
        );
    }
    let leaked = server
        .ok_as(&key, "list_artifacts", json!({"issue": "TRK-1"}))
        .await;
    assert!(!leaked.to_string().contains("leak"));
    let _ = std::fs::remove_file(secret);
}

#[tokio::test]
async fn an_attachment_over_the_size_limit_is_refused_and_a_plain_key_cannot_attach() {
    let folder = tempfile::tempdir().unwrap();
    let server = Server::start().await;
    let (key, _) = running_agent(&server, folder.path()).await;
    server
        .rest(
            "PUT",
            "/settings/artifacts",
            Some(json!({"max_file_bytes": 10})),
        )
        .await;
    let why = server
        .err_as(
            &key,
            "attach_artifact",
            json!({"name": "big", "media_type": "text/plain",
                   "content_base64": "aGVsbG8gd29ybGQh"}),
        )
        .await;
    assert!(why.starts_with("too large"), "{why}");
    std::fs::write(folder.path().join("big.txt"), b"hello world!").unwrap();
    let why = server
        .err_as(
            &key,
            "attach_artifact",
            json!({"name": "big", "media_type": "text/plain", "path": "big.txt"}),
        )
        .await;
    assert!(why.starts_with("too large"), "{why}");
    let owner = server.owner.clone();
    let listed = server
        .ok_as(&owner, "list_artifacts", json!({"issue": "TRK-1"}))
        .await;
    assert_eq!(listed["artifacts"].as_array().unwrap().len(), 0);
    // A key that is not a running run's has no run to attach to.
    let why = server
        .err_as(
            &owner,
            "attach_artifact",
            json!({"name": "x", "media_type": "text/plain", "content_base64": "aGk="}),
        )
        .await;
    assert!(why.contains("running agent run"), "{why}");
}

#[tokio::test]
async fn an_idea_is_neither_started_nor_moved_out_by_an_agent() {
    let server = Server::start().await;
    server.project().await;
    let idea = server
        .rest(
            "POST",
            "/projects/TRK/columns",
            Some(json!({"name": "Idea", "state_type": "idea"})),
        )
        .await["id"]
        .as_i64()
        .unwrap();
    for issue in [
        json!({"title": "idea", "column_id": idea}),
        json!({"title": "task", "parent": 1}),
    ] {
        server
            .rest("POST", "/projects/TRK/issues", Some(issue))
            .await;
    }
    let bot = server
        .rest(
            "POST",
            "/agents",
            Some(json!({"name": "bot", "command": "x", "projects": ["TRK"],
                        "create_key": true})),
        )
        .await;
    let key = bot["key"].as_str().unwrap().to_string();

    let out = json!({"issue": "TRK-1", "state_type": "backlog"});
    let refused = server.err_as(&key, "move_issue", out).await;
    assert!(refused.contains("only a person"), "{refused}");
    let work = json!({"issue": "TRK-2", "state_type": "started"});
    let refused = server.err_as(&key, "move_issue", work).await;
    assert!(refused.contains("still an idea"), "{refused}");

    let done = server
        .rest("GET", "/projects/TRK/columns", None)
        .await
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["state_type"] == "started")
        .unwrap()["id"]
        .as_i64()
        .unwrap();
    let path = "/api/v1/projects/TRK/issues/2/move";
    let body = json!({"column_id": done}).to_string();
    let raw = server
        .http("POST", path, Some(&server.owner), &[], &body)
        .await;
    assert_eq!(raw.status, 409, "{}", raw.body);
    assert!(raw.body.contains("still an idea"), "{}", raw.body);
}
