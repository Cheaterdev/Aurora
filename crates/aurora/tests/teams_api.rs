//! Teams over REST and MCP: made, given cards, mentioned and asked.

use aurora_store::Store;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;

const MEMBER_KEY: &str = "aur_member_key_for_tests_only_not_a_secret";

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
    /// An owner and a person `alice` (id 2, a member) with her own team, a
    /// project TRK with a context to own.
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let owner = common::owner_key(&store).await;
        store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO user (id, name, kind, role)
                     VALUES (2, 'alice', 'human', 'member')",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO api_key (user_id, name, prefix, key_hash, scope, created)
                     VALUES (2, 'tests', 'aur_memb', ?1, 'write', 1)",
                    [format!("{:x}", Sha256::digest(MEMBER_KEY.as_bytes()))],
                )?;
                // Accounts made through the store get their team with them.
                tx.execute(
                    "INSERT INTO user (id, name, kind, role)
                     VALUES (3, 'alice-team', 'agent', 'agent')",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO human_team (user_id, created, updated, personal_of)
                     VALUES (3, 1, 1, 2)",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO human_team_member (team_user_id, user_id) VALUES (3, 2)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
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
        let server = Server {
            addr,
            owner,
            store,
            _dir: dir,
            stop: Some(stop),
        };
        server
            .ok(
                "POST",
                "/projects",
                json!({"key": "TRK", "name": "Tracker"}),
            )
            .await;
        server
            .ok(
                "POST",
                "/projects/TRK/issue-types",
                json!({"name": "Chore"}),
            )
            .await;
        server
    }

    /// The project has several types, so a new card names one.
    async fn issue_type(&self) -> i64 {
        let types = self
            .ok("GET", "/projects/TRK/issue-types", Value::Null)
            .await;
        types[0]["id"].as_i64().unwrap()
    }

    async fn send(&self, key: &str, method: &str, path: &str, body: &str) -> (u16, Value) {
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {key}\r\nContent-Type: application/json\r\n\
             Accept: application/json, text/event-stream\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).await.unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (
            status,
            serde_json::from_str(body.trim()).unwrap_or(Value::Null),
        )
    }

    async fn api(&self, key: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        self.send(key, method, &format!("/api/v1{path}"), &body)
            .await
    }

    /// An owner call that must succeed.
    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, reply) = self.api(&self.owner, method, path, body).await;
        assert!(
            (200..300).contains(&status),
            "{method} {path}: {status} {reply}"
        );
        reply
    }

    async fn tool(&self, key: &str, name: &str, arguments: Value) -> Value {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}});
        let (status, reply) = self.send(key, "POST", "/mcp", &call.to_string()).await;
        assert_eq!(status, 200, "{name}: {reply}");
        reply["result"].clone()
    }

    async fn tool_ok(&self, name: &str, arguments: Value) -> Value {
        let result = self.tool(&self.owner, name, arguments).await;
        assert_eq!(result["isError"], false, "{name}: {result}");
        result["structuredContent"].clone()
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |c| Ok(c.query_row(sql, [], |row| row.get(0))?))
            .await
            .unwrap()
    }
}

const NOTICES: &str = "SELECT COUNT(*) FROM notification WHERE kind = 'mention' AND user_id = 2";
const RUNS: &str = "SELECT COUNT(*) FROM run";

#[tokio::test]
async fn rest_makes_assigns_mentions_and_asks_teams() {
    let s = Server::start().await;
    let area = s
        .ok("POST", "/projects/TRK/contexts", json!({"name": "web"}))
        .await;

    let agent = s
        .ok(
            "POST",
            "/teams",
            json!({"sort": "agent", "name": "bot", "command": "no-such-program",
                   "projects": ["TRK"], "areas": [area["id"]]}),
        )
        .await;
    assert_eq!(agent["sort"], "agent");
    assert_eq!(agent["areas"][0]["name"], "web");
    let people = s
        .ok(
            "POST",
            "/teams",
            json!({"sort": "human", "name": "designers", "members": ["alice"]}),
        )
        .await;
    assert_eq!(people["members"], json!([{"user_id": 2, "name": "alice"}]));
    let changed = s
        .ok("PATCH", "/teams/designers", json!({"description": "Draws"}))
        .await;
    assert_eq!(changed["description"], "Draws");
    assert_eq!(s.ok("GET", "/teams/bot", Value::Null).await, agent);
    let all = s.ok("GET", "/teams", Value::Null).await;
    assert_eq!(all.as_array().unwrap().len(), 3);

    let card = s
        .ok(
            "POST",
            "/projects/TRK/issues",
            json!({"title": "Page", "assignee": "designers", "type_id": s.issue_type().await}),
        )
        .await;
    assert_eq!(card["team"]["name"], "designers");
    assert_eq!(card["team"]["sort"], "human");
    let card = s
        .ok(
            "PATCH",
            "/projects/TRK/issues/1",
            json!({"assignee_id": agent["user_id"]}),
        )
        .await;
    assert_eq!(card["team"]["sort"], "agent");
    assert_eq!(card["context_id"], area["id"]);

    // A person, by id or by name, means their own team.
    for given in [json!({"assignee_id": 2}), json!({"assignee": "alice"})] {
        s.ok("PATCH", "/projects/TRK/issues/1", json!({"assignee": null}))
            .await;
        let card = s.ok("PATCH", "/projects/TRK/issues/1", given).await;
        assert_eq!(card["assignee_id"], 3);
        assert_eq!(card["team"]["name"], "alice-team");
    }
    let (status, reply) = s
        .api(
            &s.owner,
            "PATCH",
            "/projects/TRK/issues/1",
            json!({"assignee": "bot", "assignee_id": 2}),
        )
        .await;
    assert_eq!(status, 422, "{reply}");

    let runs = s.count(RUNS).await;
    s.ok(
        "POST",
        "/projects/TRK/issues/1/comments",
        json!({"body": "@designers look"}),
    )
    .await;
    assert_eq!(s.count(NOTICES).await, 1);
    assert_eq!(s.count(RUNS).await, runs, "people start no run");
    let listed = s
        .api(MEMBER_KEY, "GET", "/notifications", Value::Null)
        .await;
    assert_eq!(listed.1["notifications"][0]["kind"], "mention");
    s.ok(
        "POST",
        "/projects/TRK/issues/1/comments",
        json!({"body": "@bot look"}),
    )
    .await;
    assert_eq!(s.count(NOTICES).await, 1);

    let asked = json!({"team": "designers", "title": "Draw it"});
    let made = s
        .ok("POST", "/projects/TRK/issues/1/follow-ups", asked.clone())
        .await;
    assert_eq!(made["issue"]["team"]["name"], "designers");
    let again = s
        .ok("POST", "/projects/TRK/issues/1/follow-ups", asked)
        .await;
    assert_eq!(again["created"], false);
    s.ok(
        "PATCH",
        "/projects/TRK/issues/1",
        json!({"assignee": "designers", "context_id": null}),
    )
    .await;
    let made = s
        .ok(
            "POST",
            "/projects/TRK/issues/1/follow-ups",
            json!({"team": "bot", "title": "Build it"}),
        )
        .await;
    assert_eq!(made["issue"]["team"]["name"], "bot");
    assert_eq!(made["issue"]["context_id"], area["id"]);

    // Only the owner writes teams.
    for (method, path, body) in [
        (
            "POST",
            "/teams",
            json!({"sort": "human", "name": "mine", "members": ["alice"]}),
        ),
        ("PATCH", "/teams/designers", json!({"members": []})),
        ("PATCH", "/teams/bot", json!({"description": "mine"})),
    ] {
        let (status, reply) = s.api(MEMBER_KEY, method, path, body).await;
        assert_eq!(status, 403, "{method} {path}: {reply}");
    }
    let (status, reply) = s
        .api(
            &s.owner,
            "PATCH",
            "/teams/alice-team",
            json!({"members": []}),
        )
        .await;
    assert_eq!(status, 422, "{reply}");
}

#[tokio::test]
async fn an_agent_team_writes_its_area_and_a_person_approves() {
    const TEAM_KEY: &str = "aur_team_key_for_tests_only_not_a_secret";
    let s = Server::start().await;
    let area = s
        .ok(
            "POST",
            "/projects/TRK/contexts",
            json!({"name": "web", "instructions": "first"}),
        )
        .await;
    let area = format!("/projects/TRK/contexts/{}", area["id"]);
    let id: i64 = area.rsplit('/').next().unwrap().parse().unwrap();
    let team = s
        .ok(
            "POST",
            "/teams",
            json!({"sort": "agent", "name": "bot", "command": "no-such-program",
                   "projects": ["TRK"], "areas": [id], "manage_contexts": true}),
        )
        .await;
    let user = team["user_id"].as_i64().unwrap();
    s.store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO api_key (user_id, name, prefix, key_hash, scope, created)
                 VALUES (?1, 'tests', 'aur_team', ?2, 'write', 1)",
                (user, format!("{:x}", Sha256::digest(TEAM_KEY.as_bytes()))),
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let written = s
        .tool(
            TEAM_KEY,
            "save_project_context",
            json!({"project": "TRK", "context_id": id, "name": "web", "instructions": "second"}),
        )
        .await;
    assert_eq!(written["isError"], false, "{written}");
    let listed = s.ok("GET", "/projects/TRK/contexts", Value::Null).await;
    assert_eq!(listed[0]["instructions"], "first");
    assert_eq!(listed[0]["pending_version"], 2);

    let approve = format!("{area}/approve");
    for key in [TEAM_KEY, MEMBER_KEY] {
        let (status, reply) = s.api(key, "POST", &approve, json!({"version": 2})).await;
        assert_eq!(status, 403, "{reply}");
    }
    let versions = s.ok("GET", &format!("{area}/versions"), Value::Null).await;
    assert_eq!(versions[0]["state"], "waiting");
    assert_eq!(versions[0]["by"], "bot");
    assert_eq!(versions[1]["state"], "in_force");
    let approved = s.ok("POST", &approve, json!({"version": 2})).await;
    assert_eq!(approved["instructions"], "second");
    assert_eq!(approved["pending_version"], Value::Null);
}

#[tokio::test]
async fn mcp_makes_assigns_mentions_and_asks_teams() {
    let s = Server::start().await;
    let agent = s
        .tool_ok(
            "save_team",
            json!({"sort": "agent", "name": "bot", "command": "no-such-program",
                   "projects": ["TRK"]}),
        )
        .await;
    assert!(agent.get("command").is_none());
    s.tool_ok(
        "save_team",
        json!({"sort": "human", "name": "designers", "members": [2]}),
    )
    .await;
    let changed = s
        .tool_ok("save_team", json!({"team": "designers", "duty": "role"}))
        .await;
    assert_eq!(changed["duty"], "role");
    let got = s.tool_ok("get_team", json!({"team": "designers"})).await;
    assert_eq!(got["members"][0]["name"], "alice");
    let all = s.tool_ok("list_teams", json!({})).await;
    assert_eq!(all["teams"].as_array().unwrap().len(), 3);

    let card = s
        .tool_ok(
            "create_issue",
            json!({"project": "TRK", "title": "Page", "assignee": "bot", "type_id": s.issue_type().await}),
        )
        .await;
    assert_eq!(card["team"]["sort"], "agent");
    let card = s
        .tool_ok(
            "update_issue",
            json!({"issue": "TRK-1", "assignee": "designers"}),
        )
        .await;
    assert_eq!(card["team"]["sort"], "human");
    let card = s
        .tool_ok("update_issue", json!({"issue": "TRK-1", "assignee_id": 2}))
        .await;
    assert_eq!(card["team"]["name"], "alice-team");
    let read = s.tool_ok("get_issue", json!({"issue": "TRK-1"})).await;
    assert_eq!(read["team"]["name"], "alice-team");

    s.tool_ok(
        "add_comment",
        json!({"issue": "TRK-1", "body": "@designers and @bot"}),
    )
    .await;
    assert_eq!(s.count(NOTICES).await, 1);

    let made = s
        .tool_ok(
            "create_follow_up",
            json!({"issue": "TRK-1", "team": "designers", "title": "Draw it"}),
        )
        .await;
    assert_eq!(made["issue"]["team"]["name"], "designers");

    let refused = s
        .tool(
            MEMBER_KEY,
            "save_team",
            json!({"team": "designers", "members": []}),
        )
        .await;
    assert_eq!(refused["isError"], true, "{refused}");
}
