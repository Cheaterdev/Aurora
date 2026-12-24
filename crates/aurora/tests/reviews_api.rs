//! Reviews of a task's change from the API and MCP: opening a review,
//! asking people and agents, recording decisions with the rules on who may,
//! a repeated request that records one decision, an agent's approval kept
//! apart from a person's, and a new revision that starts without approvals.

use std::net::SocketAddr;

use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;
use common::change::seed;

const PASSWORD: &str = "Correct-Horse-Battery-9";
const REVIEWS: &str = "/api/v1/projects/AA/issues/1/change/reviews";
const FIRST: &str = "1111111111111111111111111111111111111111";
const SECOND: &str = "2222222222222222222222222222222222222222";

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_str(self.body.trim()).unwrap_or(Value::Null)
    }

    fn replayed(&self) -> bool {
        self.headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("idempotent-replay") && v == "true")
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
    store: Store,
    cookie: String,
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
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .and_then(|(_, v)| v.split(';').next())
            .unwrap()
            .to_string();
        let mut server = Server {
            addr,
            store,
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

    async fn call(
        &self,
        key: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
        id: Option<&str>,
    ) -> Resp {
        let auth = format!("Bearer {key}");
        let mut headers = vec![
            ("Authorization", auth.as_str()),
            ("Content-Type", "application/json"),
        ];
        if let Some(id) = id {
            headers.push(("Idempotency-Key", id));
        }
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        send(self.addr, method, path, &headers, &body).await
    }

    async fn ok(&self, key: &str, method: &str, path: &str, body: Option<Value>) -> Value {
        let resp = self.call(key, method, path, body, None).await;
        assert!(
            (200..300).contains(&resp.status),
            "{method} {path}: {} {}",
            resp.status,
            resp.body
        );
        resp.json()
    }

    async fn tool(&self, key: &str, name: &str, arguments: Value) -> Value {
        let resp = self
            .call(
                key,
                "POST",
                "/mcp",
                Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                            "params": {"name": name, "arguments": arguments}})),
                None,
            )
            .await;
        assert_eq!(resp.status, 200, "{name}: {}", resp.body);
        resp.json()["result"].clone()
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }

    async fn user_id(&self, sql: &'static str) -> i64 {
        self.count(sql).await
    }

    /// A new person with the role member: its id and a key with `scope`.
    async fn member(&self, name: &str, scope: &str) -> (i64, String) {
        let owned = name.to_string();
        let id: i64 = self
            .store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO user (name, kind, role) VALUES (?1, 'human', 'member')",
                    [&owned],
                )?;
                Ok(tx.last_insert_rowid())
            })
            .await
            .unwrap();
        (id, self.key_for(id, name, scope).await)
    }

    async fn key_for(&self, user_id: i64, name: &str, scope: &str) -> String {
        let owner = self.owner.clone();
        let key = self
            .ok(
                &owner,
                "POST",
                "/api/v1/keys",
                Some(json!({"name": format!("{name} key"), "user_id": user_id, "scope": scope})),
            )
            .await;
        key["key"].as_str().unwrap().to_string()
    }

    /// A new agent of AA: its user id and a write key.
    async fn agent(&self, name: &str) -> (i64, String) {
        let owner = self.owner.clone();
        let made = self
            .ok(
                &owner,
                "POST",
                "/api/v1/agents",
                Some(json!({"name": name, "command": "x", "projects": ["AA"],
                            "create_key": true})),
            )
            .await;
        (
            made["agent"]["user_id"]
                .as_i64()
                .or_else(|| made["user_id"].as_i64())
                .unwrap(),
            made["key"].as_str().unwrap().to_string(),
        )
    }
}

/// A server with project AA and task 1 whose change has one revision made
/// by the agent `builder`. No git is run: reviews never ask the provider.
async fn world() -> (Server, tempfile::TempDir) {
    let server = Server::start().await;
    let owner = server.owner.clone();
    server
        .ok(
            &owner,
            "POST",
            "/api/v1/projects",
            Some(json!({"key": "AA", "name": "Alpha"})),
        )
        .await;
    server
        .ok(
            &owner,
            "POST",
            "/api/v1/projects/AA/issue-types",
            Some(json!({"name": "Task"})),
        )
        .await;
    server
        .ok(
            &owner,
            "POST",
            "/api/v1/projects/AA/issues",
            Some(json!({"title": "Review me"})),
        )
        .await;
    let dir = tempfile::tempdir().unwrap();
    seed(
        &server.store,
        1,
        "AA",
        1,
        "builder",
        &dir.path().join("repo"),
        FIRST.into(),
    )
    .await;
    (server, dir)
}

fn decisions(review: &Value) -> &Vec<Value> {
    review["decisions"].as_array().unwrap()
}

#[tokio::test]
async fn the_api_opens_asks_and_records_decisions_by_the_rules() {
    let (s, dir) = world().await;
    let owner = s.owner.clone();
    let (mia, mia_key) = s.member("Mia", "write").await;
    let (_, ned_key) = s.member("Ned", "write").await;
    let (_, reader) = s.member("Reader", "read").await;
    let (rex, rex_key) = s.agent("rex").await;
    let builder = s
        .user_id("SELECT id FROM user WHERE name = 'builder'")
        .await;
    let builder_key = s.key_for(builder, "builder", "write").await;

    assert_eq!(
        s.ok(&owner, "GET", REVIEWS, None).await["reviews"],
        json!([])
    );
    let review = s.ok(&owner, "POST", REVIEWS, Some(json!({}))).await["review"].clone();
    assert_eq!(review["state"], "open");
    assert_eq!(review["revision"], FIRST);
    assert_eq!(review["current"], true);
    let id = review["id"].as_i64().unwrap();
    let path = format!("{REVIEWS}/{id}");
    // Opening again answers the same review.
    let again = s
        .ok(&mia_key, "POST", REVIEWS, Some(json!({"revision": FIRST})))
        .await;
    assert_eq!(again["review"]["id"], id);

    for user in [mia, rex, builder] {
        s.ok(
            &owner,
            "POST",
            &format!("{path}/reviewers"),
            Some(json!({"user_id": user})),
        )
        .await;
    }
    let read = s.ok(&reader, "GET", &path, None).await["review"].clone();
    let kinds: Vec<&str> = read["reviewers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["person", "agent", "agent"]);

    let decide = |key: String, decision: &'static str, request: Option<&'static str>| {
        let s = &s;
        let path = format!("{path}/decisions");
        async move {
            s.call(
                &key,
                "POST",
                &path,
                Some(json!({"decision": decision, "note": "looked at it"})),
                request,
            )
            .await
        }
    };

    // Refused: not asked, an agent rejecting, the run's own agent approving,
    // a read-only key.
    assert_eq!(decide(ned_key.clone(), "approve", None).await.status, 403);
    assert_eq!(decide(rex_key.clone(), "reject", None).await.status, 403);
    let own = decide(builder_key.clone(), "approve", None).await;
    assert_eq!(own.status, 403, "{}", own.body);
    assert!(own.body.contains("own work"), "{}", own.body);
    assert_eq!(decide(reader.clone(), "approve", None).await.status, 403);
    assert_eq!(s.count("SELECT COUNT(*) FROM review_decision").await, 0);

    // An agent's approval is an agent's and approves nothing.
    let rexed = decide(rex_key.clone(), "approve", None).await;
    assert_eq!(rexed.status, 200, "{}", rexed.body);
    let r = rexed.json()["review"].clone();
    assert_eq!(r["state"], "open");
    assert_eq!(
        (
            r["agent_approvals"].as_i64(),
            r["person_approvals"].as_i64()
        ),
        (Some(1), Some(0))
    );
    assert_eq!(decisions(&r)[0]["actor_kind"], "agent");

    // A person's approval, sent twice under one request id, is one decision.
    let first = decide(mia_key.clone(), "approve", Some("approve-mia-0001")).await;
    assert_eq!(first.status, 200, "{}", first.body);
    let repeat = decide(mia_key.clone(), "approve", Some("approve-mia-0001")).await;
    assert_eq!(repeat.status, 200);
    assert!(repeat.replayed());
    assert_eq!(s.count("SELECT COUNT(*) FROM review_decision").await, 2);
    let r = s.ok(&owner, "GET", &path, None).await["review"].clone();
    assert_eq!(r["state"], "approved");
    assert_eq!(decisions(&r)[1]["actor_kind"], "person");
    assert_eq!(decisions(&r)[1]["note"], "looked at it");
    assert_eq!(
        s.count("SELECT COUNT(*) FROM event WHERE kind = 'review.decision_recorded'")
            .await,
        2
    );

    // A new revision starts a new review with the same reviewers and no
    // decisions; the old one takes no more.
    seed(
        &s.store,
        1,
        "AA",
        1,
        "builder2",
        &dir.path().join("repo"),
        SECOND.into(),
    )
    .await;
    let all = s.ok(&owner, "GET", REVIEWS, None).await["reviews"].clone();
    let all = all.as_array().unwrap();
    assert_eq!(all.len(), 2);
    assert_eq!(all[0]["current"], false);
    assert_eq!(all[1]["revision"], SECOND);
    assert_eq!(all[1]["state"], "open");
    assert_eq!(all[1]["opened_by"], Value::Null);
    assert_eq!(decisions(&all[1]).len(), 0);
    assert_eq!(all[1]["reviewers"].as_array().unwrap().len(), 3);
    assert_eq!(decide(mia_key.clone(), "approve", None).await.status, 409);

    // The owner may reject; after that nobody decides.
    let new_path = format!("{REVIEWS}/{}/decisions", all[1]["id"]);
    let rejected = s
        .call(
            &owner,
            "POST",
            &new_path,
            Some(json!({"decision": "reject"})),
            None,
        )
        .await;
    assert_eq!(rejected.status, 200, "{}", rejected.body);
    assert_eq!(rejected.json()["review"]["state"], "rejected");
    let late = s
        .call(
            &mia_key,
            "POST",
            &new_path,
            Some(json!({"decision": "approve"})),
            None,
        )
        .await;
    assert_eq!(late.status, 409);
    let bad = s
        .call(
            &owner,
            "POST",
            &new_path,
            Some(json!({"decision": "maybe"})),
            None,
        )
        .await;
    assert_eq!(bad.status, 422);
    let missing = s
        .call(&owner, "GET", &format!("{REVIEWS}/9999"), None, None)
        .await;
    assert_eq!(missing.status, 404);
}

fn tool_text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn mcp_reviews_match_the_api_and_repeat_safely() {
    let (s, _dir) = world().await;
    let owner = s.owner.clone();
    let (mia, mia_key) = s.member("Mia", "write").await;
    let (rex, rex_key) = s.agent("rex").await;

    let listed = s
        .tool(&owner, "list_reviews", json!({"issue": "AA-1"}))
        .await;
    assert_eq!(listed["isError"], false, "{listed}");
    assert_eq!(listed["structuredContent"]["reviews"], json!([]));

    let opened = s
        .tool(
            &owner,
            "open_review",
            json!({"issue": "AA-1", "request_id": "open-0000001"}),
        )
        .await;
    assert_eq!(opened["isError"], false, "{opened}");
    let id = opened["structuredContent"]["review"]["id"]
        .as_i64()
        .unwrap();
    for user in [mia, rex] {
        let asked = s
            .tool(
                &owner,
                "request_reviewer",
                json!({"issue": "AA-1", "review": id, "user_id": user}),
            )
            .await;
        assert_eq!(asked["isError"], false, "{asked}");
    }

    let rejected = s
        .tool(
            &rex_key,
            "decide_review",
            json!({"issue": "AA-1", "review": id, "decision": "reject"}),
        )
        .await;
    assert_eq!(rejected["isError"], true);
    assert!(tool_text(&rejected).contains("reject"), "{rejected}");

    let by_agent = s
        .tool(
            &rex_key,
            "decide_review",
            json!({"issue": "AA-1", "review": id, "decision": "approve"}),
        )
        .await;
    assert_eq!(by_agent["isError"], false, "{by_agent}");
    assert_eq!(by_agent["structuredContent"]["review"]["state"], "open");

    let args = json!({"issue": "AA-1", "review": id, "decision": "approve",
                      "note": "fine", "request_id": "mia-approve-01"});
    let first = s.tool(&mia_key, "decide_review", args.clone()).await;
    assert_eq!(first["isError"], false, "{first}");
    let again = s.tool(&mia_key, "decide_review", args).await;
    assert_eq!(again["_meta"]["idempotent_replay"], true, "{again}");
    assert_eq!(s.count("SELECT COUNT(*) FROM review_decision").await, 2);

    let read = s
        .tool(&owner, "get_review", json!({"issue": "AA-1", "review": id}))
        .await;
    let review = &read["structuredContent"]["review"];
    assert_eq!(review["state"], "approved");
    assert_eq!(review["person_approvals"], 1);
    assert_eq!(review["agent_approvals"], 1);
    let api = s.ok(&owner, "GET", &format!("{REVIEWS}/{id}"), None).await;
    assert_eq!(&api["review"], review, "MCP and REST answer the same");
}

#[tokio::test]
async fn a_review_without_a_change_is_not_found() {
    let s = Server::start().await;
    let owner = s.owner.clone();
    s.ok(
        &owner,
        "POST",
        "/api/v1/projects",
        Some(json!({"key": "AA", "name": "A"})),
    )
    .await;
    s.ok(
        &owner,
        "POST",
        "/api/v1/projects/AA/issue-types",
        Some(json!({"name": "Task"})),
    )
    .await;
    s.ok(
        &owner,
        "POST",
        "/api/v1/projects/AA/issues",
        Some(json!({"title": "x"})),
    )
    .await;
    let resp = s.call(&owner, "POST", REVIEWS, Some(json!({})), None).await;
    assert_eq!(resp.status, 404, "{}", resp.body);
    assert_eq!(
        s.ok(&owner, "GET", REVIEWS, None).await["reviews"],
        json!([])
    );
}

#[tokio::test]
async fn review_comments_thread_resolve_and_notify_over_the_api() {
    let (s, _dir) = world().await;
    let owner = s.owner.clone();
    let (mia, mia_key) = s.member("Mia", "write").await;
    let (_, ned_key) = s.member("Ned", "write").await;
    let (_, reader) = s.member("Reader", "read").await;
    let id = s.ok(&owner, "POST", REVIEWS, Some(json!({}))).await["review"]["id"]
        .as_i64()
        .unwrap();
    s.ok(
        &owner,
        "POST",
        &format!("{REVIEWS}/{id}/reviewers"),
        Some(json!({"user_id": mia})),
    )
    .await;
    let comments = format!("{REVIEWS}/{id}/comments");

    let general = s
        .call(
            &owner,
            "POST",
            &comments,
            Some(json!({"body": "Overall fine"})),
            None,
        )
        .await;
    assert_eq!(general.status, 201, "{}", general.body);
    assert_eq!(general.json()["thread"]["anchor"], Value::Null);
    let line = s
        .ok(
            &owner,
            "POST",
            &comments,
            Some(json!({"body": "Off by one", "path": "src/a.rs", "side": "new", "line": 7})),
        )
        .await["thread"]
        .clone();
    assert_eq!(
        line["anchor"],
        json!({"path": "src/a.rs", "side": "new", "line": 7})
    );
    let root = line["comment"]["id"].as_i64().unwrap();

    // The reviewer was told; the writer was not.
    let inbox = s.ok(&mia_key, "GET", "/api/v1/notifications", None).await;
    let kinds: Vec<&str> = inbox["notifications"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, vec!["review_comment", "review_comment"]);
    let mine = s.ok(&owner, "GET", "/api/v1/notifications", None).await;
    assert_eq!(mine["notifications"], json!([]));

    // A reply, sent twice with one request id, is written once and tells the
    // thread's author.
    for _ in 0..2 {
        let resp = s
            .call(
                &mia_key,
                "POST",
                &comments,
                Some(json!({"body": "Fixed", "parent": root})),
                Some("reply-00000001"),
            )
            .await;
        assert_eq!(resp.status, 201, "{}", resp.body);
    }
    assert_eq!(
        s.count("SELECT COUNT(*) FROM comment WHERE parent_id IS NOT NULL")
            .await,
        1
    );
    let mine = s.ok(&owner, "GET", "/api/v1/notifications", None).await;
    assert_eq!(mine["notifications"][0]["kind"], "review_comment");
    assert!(
        mine["notifications"][0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("Mia replied in the review on src/a.rs line 7"),
        "{mine}"
    );

    // Bad anchors and read-only keys are refused.
    let half = s
        .call(
            &owner,
            "POST",
            &comments,
            Some(json!({"body": "x", "path": "a.rs"})),
            None,
        )
        .await;
    assert_eq!(half.status, 422, "{}", half.body);
    let read_only = s
        .call(&reader, "POST", &comments, Some(json!({"body": "x"})), None)
        .await;
    assert_eq!(read_only.status, 403, "{}", read_only.body);

    // Editing someone else's comment is refused; one's own is fine.
    let edit = format!("{comments}/{root}");
    let other = s
        .call(
            &mia_key,
            "PATCH",
            &edit,
            Some(json!({"body": "mine"})),
            None,
        )
        .await;
    assert_eq!(other.status, 403, "{}", other.body);
    let edited = s
        .ok(&owner, "PATCH", &edit, Some(json!({"body": "Off by two"})))
        .await;
    assert_eq!(edited["thread"]["comment"]["body"], "Off by two");

    // Ned is neither reviewer nor author: he may not resolve; Mia may.
    let refused = s
        .call(&ned_key, "POST", &format!("{edit}/resolve"), None, None)
        .await;
    assert_eq!(refused.status, 403, "{}", refused.body);
    let resolved = s
        .ok(&mia_key, "POST", &format!("{edit}/resolve"), None)
        .await;
    assert_eq!(resolved["thread"]["resolved_by"], mia);
    let listed = s.ok(&reader, "GET", &comments, None).await;
    assert_eq!(listed["threads"].as_array().unwrap().len(), 2);
    assert_eq!(listed["open"], 1);
    s.ok(&owner, "POST", &format!("{edit}/reopen"), None).await;
    assert_eq!(s.ok(&reader, "GET", &comments, None).await["open"], 2);

    // The task's own discussion leaves them out.
    let own = s
        .ok(&owner, "GET", "/api/v1/projects/AA/issues/1/comments", None)
        .await;
    assert_eq!(own.as_array().map(Vec::len).unwrap_or(0), 0, "{own}");
}

#[tokio::test]
async fn mcp_review_comments_match_the_api() {
    let (s, _dir) = world().await;
    let owner = s.owner.clone();
    let (mia, mia_key) = s.member("Mia", "write").await;
    let id = s.ok(&owner, "POST", REVIEWS, Some(json!({}))).await["review"]["id"]
        .as_i64()
        .unwrap();
    s.ok(
        &owner,
        "POST",
        &format!("{REVIEWS}/{id}/reviewers"),
        Some(json!({"user_id": mia})),
    )
    .await;

    let bad = s
        .tool(
            &owner,
            "add_review_comment",
            json!({"issue": "AA-1", "review": id, "body": "x", "side": "left"}),
        )
        .await;
    assert_eq!(bad["isError"], true, "{bad}");
    let added = s
        .tool(
            &owner,
            "add_review_comment",
            json!({"issue": "AA-1", "review": id, "body": "Why?", "path": "src/a.rs",
                   "side": "old", "line": 2, "request_id": "comment-0000001"}),
        )
        .await;
    assert_eq!(added["isError"], false, "{added}");
    let root = added["structuredContent"]["thread"]["comment"]["id"]
        .as_i64()
        .unwrap();
    let replied = s
        .tool(
            &mia_key,
            "add_review_comment",
            json!({"issue": "AA-1", "review": id, "body": "Because", "parent": root}),
        )
        .await;
    assert_eq!(replied["isError"], false, "{replied}");
    let edited = s
        .tool(
            &owner,
            "edit_review_comment",
            json!({"issue": "AA-1", "review": id, "comment": root, "body": "Why so?"}),
        )
        .await;
    assert_eq!(edited["isError"], false, "{edited}");
    let resolved = s
        .tool(
            &mia_key,
            "resolve_review_thread",
            json!({"issue": "AA-1", "review": id, "comment": root, "resolved": true}),
        )
        .await;
    assert_eq!(resolved["isError"], false, "{resolved}");
    assert!(tool_text(&resolved).contains("resolved"), "{resolved}");

    let listed = s
        .tool(
            &owner,
            "list_review_comments",
            json!({"issue": "AA-1", "review": id}),
        )
        .await;
    assert_eq!(listed["isError"], false, "{listed}");
    let api = s
        .ok(&owner, "GET", &format!("{REVIEWS}/{id}/comments"), None)
        .await;
    assert_eq!(
        listed["structuredContent"], api,
        "MCP and REST answer the same"
    );
    assert_eq!(api["open"], 0);
    assert_eq!(
        api["threads"][0]["comment"]["replies"][0]["body"],
        "Because"
    );
}
