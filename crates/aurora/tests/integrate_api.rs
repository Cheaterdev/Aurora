//! Integrating a task's change from the API, MCP and the Changes tab, on real
//! repositories in temporary folders (needs `git` on `PATH`): a clean
//! integration, a conflict and what it shows, the gate while the project's
//! setting is off, repeating a request, and who may ask.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;
use common::change::{git, repository, seed, tip};

const PASSWORD: &str = "Correct-Horse-Battery-9";
const ORIGIN: (&str, &str) = ("Origin", "http://localhost");
const INTEGRATE: &str = "/api/v1/projects/AA/issues/1/change/integrate";
const CHANGE: &str = "/api/v1/projects/AA/issues/1/change";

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

    fn json(&self) -> Value {
        serde_json::from_str(self.body.trim()).unwrap_or(Value::Null)
    }

    fn replayed(&self) -> bool {
        self.header("idempotent-replay") == Some("true")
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
    /// The owner's write key.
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
            .header("set-cookie")
            .unwrap()
            .split(';')
            .next()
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
        let (status, made) = server
            .by_cookie("POST", "/api/v1/keys", json!({"name": "owner key"}))
            .await;
        assert_eq!(status, 201, "{made}");
        server.owner = made["key"].as_str().unwrap().to_string();
        server
    }

    async fn by_cookie(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let resp = send(
            self.addr,
            method,
            path,
            &[
                ("Cookie", &self.cookie),
                ("X-Requested-With", "aurora"),
                ("Content-Type", "application/json"),
            ],
            &body.to_string(),
        )
        .await;
        (resp.status, resp.json())
    }

    /// A request with a key and, when given, a request id.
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

    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let resp = self.call(&self.owner, method, path, Some(body), None).await;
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

    async fn page(&self, key: &str, path: &str) -> Resp {
        let auth = format!("Bearer {key}");
        send(self.addr, "GET", path, &[("Authorization", &auth)], "").await
    }

    async fn post_form(&self, path: &str, form: &str) -> Resp {
        send(
            self.addr,
            "POST",
            path,
            &[
                ("Cookie", &self.cookie),
                ORIGIN,
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            form,
        )
        .await
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }

    /// A key with `scope` for a new person with the role member.
    async fn user_key(&self, name: &str, scope: &str) -> String {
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
        self.key_for(id, name, scope).await
    }

    /// A key for a new agent user that is in no agent registry entry.
    async fn bare_agent_key(&self, name: &str) -> String {
        let user = self
            .ok("POST", "/api/v1/users", json!({"name": name}))
            .await;
        let id = user["id"].as_i64().unwrap();
        self.key_for(id, name, "write").await
    }

    async fn key_for(&self, user_id: i64, name: &str, scope: &str) -> String {
        let key = self
            .ok(
                "POST",
                "/api/v1/keys",
                json!({"name": format!("{name} key"), "user_id": user_id, "scope": scope}),
            )
            .await;
        key["key"].as_str().unwrap().to_string()
    }

    /// A key of a new agent of AA with `role` (`worker` or `coordinator`).
    async fn agent_key(&self, name: &str, role: &str) -> String {
        let made = self
            .ok(
                "POST",
                "/api/v1/agents",
                json!({"name": name, "command": "x", "projects": ["AA"],
                       "role": role, "create_key": true}),
            )
            .await;
        made["key"].as_str().unwrap().to_string()
    }

    async fn allow(&self, on: bool) {
        self.ok(
            "PUT",
            "/api/v1/projects/AA/integration",
            json!({"allowed": on}),
        )
        .await;
        // These tests are about integration; review has its own.
        self.ok(
            "PUT",
            "/api/v1/projects/AA/review-requirement",
            json!({"required": false}),
        )
        .await;
    }
}

/// A server with project AA, task 1 and its change in a new repository
/// (`clash`: the change and `main` both change README.md).
async fn world(clash: bool) -> (Server, tempfile::TempDir, PathBuf) {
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
            json!({"title": "Change me"}),
        )
        .await;
    let dir = tempfile::tempdir().unwrap();
    let (repo, work) = repository(&dir.path().join("repo"), "aurora/AA-1-run1", clash);
    seed(&server.store, 1, "AA", 1, "builder", &repo, work).await;
    (server, dir, repo)
}

fn main_tip(repo: &Path) -> String {
    tip(repo)
}

#[tokio::test]
async fn the_api_integrates_once_and_get_change_shows_the_result() {
    let (s, _dir, repo) = world(false).await;
    let before = main_tip(&repo);

    // No request id: refused, nothing recorded.
    let bare = s.call(&s.owner, "POST", INTEGRATE, None, None).await;
    assert_eq!(bare.status, 422, "{}", bare.body);
    assert!(
        bare.json()["error"]
            .as_str()
            .unwrap()
            .contains("Idempotency-Key")
    );

    // The setting is off: the gate blocks it, and only its decision is kept.
    let blocked = s
        .call(&s.owner, "POST", INTEGRATE, None, Some("blocked-0001"))
        .await;
    assert_eq!(blocked.status, 409, "{}", blocked.body);
    let body = blocked.json();
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("integration is off"),
        "{body}"
    );
    assert_eq!(body["blocks"][0]["gate"], "integration_setting", "{body}");
    assert_eq!(s.count("SELECT COUNT(*) FROM change_integration").await, 0);
    let decided = "SELECT COUNT(*) FROM event WHERE kind = 'gate.decided'";
    let decisions = s.count(decided).await;
    assert_eq!(decisions, 1);
    let again = s
        .call(&s.owner, "POST", INTEGRATE, None, Some("blocked-0001"))
        .await;
    assert_eq!(again.status, 409);
    assert!(again.replayed(), "a blocked request repeats as it was");
    assert_eq!(again.body, blocked.body);
    assert_eq!(s.count(decided).await, decisions);
    assert_eq!(main_tip(&repo), before);

    let view = s.ok("GET", CHANGE, Value::Null).await;
    assert_eq!(view["integration"], Value::Null);
    assert_eq!(view["integration_allowed"], false);
    assert_eq!(view["change"]["state"], "open");

    // Only the owner changes the setting.
    let member = s.user_key("member", "write").await;
    let refused = s
        .call(
            &member,
            "PUT",
            "/api/v1/projects/AA/integration",
            Some(json!({"allowed": true})),
            None,
        )
        .await;
    assert_eq!(refused.status, 403, "{}", refused.body);
    s.allow(true).await;
    assert_eq!(
        s.ok("GET", "/api/v1/projects/AA/integration", Value::Null)
            .await,
        json!({"allowed": true})
    );

    // Who may not: a read key, an agent that is not a coordinator, an agent
    // user with no registry entry.
    let bare = s.bare_agent_key("bare-bot").await;
    let unregistered = s
        .call(&bare, "POST", INTEGRATE, None, Some("bare-00001"))
        .await;
    assert_eq!(unregistered.status, 403, "{}", unregistered.body);
    let reader = s.user_key("reader", "read").await;
    let read = s
        .call(&reader, "POST", INTEGRATE, None, Some("reader-0001"))
        .await;
    assert_eq!(read.status, 403, "{}", read.body);
    let worker = s.agent_key("worker", "worker").await;
    let agent = s
        .call(&worker, "POST", INTEGRATE, None, Some("worker-0001"))
        .await;
    assert_eq!(agent.status, 403, "{}", agent.body);
    assert!(
        agent.json()["error"]
            .as_str()
            .unwrap()
            .contains("coordinator")
    );
    assert_eq!(s.count("SELECT COUNT(*) FROM change_integration").await, 0);
    assert_eq!(main_tip(&repo), before);

    // A person: integrated.
    let done = s
        .call(&member, "POST", INTEGRATE, None, Some("member-0001"))
        .await;
    assert_eq!(done.status, 200, "{}", done.body);
    let attempt = done.json()["integration"].clone();
    assert_eq!(attempt["state"], "integrated", "{attempt}");
    assert_eq!(attempt["target"], "main");
    let after = main_tip(&repo);
    assert_ne!(after, before);
    assert_eq!(attempt["result"], after.as_str());

    // The same request again: the first answer, no second merge.
    let repeat = s
        .call(&member, "POST", INTEGRATE, None, Some("member-0001"))
        .await;
    assert_eq!(repeat.status, 200);
    assert!(repeat.replayed());
    assert_eq!(repeat.body, done.body);
    assert_eq!(main_tip(&repo), after);
    assert_eq!(s.count("SELECT COUNT(*) FROM change_integration").await, 1);
    assert_eq!(
        s.count("SELECT COUNT(*) FROM event WHERE kind = 'change.integrated'")
            .await,
        1
    );

    let view = s.ok("GET", CHANGE, Value::Null).await;
    assert_eq!(view["change"]["state"], "integrated");
    assert_eq!(view["integration"]["state"], "integrated");
    assert_eq!(view["integration"]["result"], after.as_str());
    assert_eq!(view["integration_allowed"], true);

    // A new request for a change already integrated is refused.
    let late = s
        .call(&s.owner, "POST", INTEGRATE, None, Some("late-00001"))
        .await;
    assert_eq!(late.status, 409, "{}", late.body);
}

#[tokio::test]
async fn an_unreviewed_change_is_refused_until_the_owner_overrides_it() {
    let (s, _dir, repo) = world(false).await;
    s.allow(true).await;
    const REQUIREMENT: &str = "/api/v1/projects/AA/review-requirement";
    const OVERRIDE: &str = "/api/v1/projects/AA/issues/1/change/review-override";
    assert_eq!(
        s.ok("GET", REQUIREMENT, Value::Null).await,
        json!({"required": false})
    );
    assert_eq!(
        s.ok("PUT", REQUIREMENT, json!({"required": true})).await,
        json!({"required": true})
    );
    let before = main_tip(&repo);

    let blocked = s
        .call(&s.owner, "POST", INTEGRATE, None, Some("review-0001"))
        .await;
    assert_eq!(blocked.status, 409, "{}", blocked.body);
    let body = blocked.json();
    assert_eq!(body["blocks"][0]["gate"], "review_approval", "{body}");
    assert_eq!(body["blocks"][0]["owner"], "review", "{body}");
    assert!(
        body["error"]
            .as_str()
            .unwrap()
            .contains("not been reviewed"),
        "{body}"
    );
    assert_eq!(s.count("SELECT COUNT(*) FROM change_integration").await, 0);
    assert_eq!(main_tip(&repo), before);

    let member = s.user_key("member", "write").await;
    let refused = s
        .call(
            &member,
            "POST",
            OVERRIDE,
            Some(json!({"reason": "now"})),
            Some("override-0001"),
        )
        .await;
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert_eq!(
        s.count("SELECT COUNT(*) FROM event WHERE kind = 'gate.overridden'")
            .await,
        0
    );

    let done = s
        .call(
            &s.owner,
            "POST",
            OVERRIDE,
            Some(json!({"reason": "urgent fix"})),
            Some("override-0002"),
        )
        .await;
    assert_eq!(done.status, 200, "{}", done.body);
    assert_eq!(done.json(), json!({"overridden": true}));
    assert_eq!(
        s.count(
            "SELECT COUNT(*) FROM event WHERE kind = 'gate.overridden'              AND json_extract(payload_json, '$.reason') = 'urgent fix'"
        )
        .await,
        1
    );

    let integrated = s
        .call(&s.owner, "POST", INTEGRATE, None, Some("review-0002"))
        .await;
    assert_eq!(integrated.status, 200, "{}", integrated.body);
    assert_ne!(main_tip(&repo), before);
}

#[tokio::test]
async fn a_conflict_changes_nothing_and_shows_its_files() {
    let (s, _dir, repo) = world(true).await;
    let before = main_tip(&repo);
    s.allow(true).await;
    let boss = s.agent_key("boss", "coordinator").await;

    let answer = s
        .call(&boss, "POST", INTEGRATE, None, Some("boss-000001"))
        .await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let attempt = answer.json()["integration"].clone();
    assert_eq!(attempt["state"], "conflict", "{attempt}");
    assert_eq!(attempt["files"], json!(["README.md"]));
    assert_eq!(main_tip(&repo), before, "nothing merged");

    let view = s.ok("GET", CHANGE, Value::Null).await;
    assert_eq!(view["change"]["state"], "open");
    assert_eq!(view["integration"]["state"], "conflict");
    assert_eq!(view["integration"]["files"], json!(["README.md"]));

    let read = s
        .tool(&s.owner, "get_change", json!({"issue": "AA-1"}))
        .await;
    assert_eq!(read["isError"], false, "{read}");
    assert_eq!(
        read["structuredContent"]["integration"]["files"],
        json!(["README.md"])
    );

    let page = s.page(&s.owner, "/p/AA/1/changes").await;
    assert_eq!(page.status, 200);
    assert!(page.body.contains("Conflicting files"), "{}", page.body);
    assert!(page.body.contains("README.md"));
    assert!(page.body.contains("1 file(s) conflict"));
    // Still worked on, so it can be tried again after a fix.
    assert!(page.body.contains("/p/AA/1/changes/integrate"));
}

fn tool_text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[tokio::test]
async fn mcp_integrates_for_a_coordinator_only_and_repeats_safely() {
    let (s, _dir, repo) = world(false).await;
    let before = main_tip(&repo);
    let boss = s.agent_key("boss", "coordinator").await;
    let worker = s.agent_key("worker", "worker").await;

    let tools = s
        .call(
            &boss,
            "POST",
            "/mcp",
            Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})),
            None,
        )
        .await
        .json();
    let spec = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "integrate_change")
        .cloned()
        .expect("the tool is listed");
    assert_eq!(spec["annotations"]["readOnlyHint"], false);
    assert!(
        spec["inputSchema"]["required"]
            .as_array()
            .unwrap()
            .contains(&json!("request_id"))
    );

    let bare = s
        .tool(&boss, "integrate_change", json!({"issue": "AA-1"}))
        .await;
    assert_eq!(bare["isError"], true, "{bare}");
    assert!(tool_text(&bare).contains("request_id"), "{bare}");

    // Off: an error with the gate's reason, the same again on a repeat.
    let call = json!({"issue": "AA-1", "request_id": "mcp-off-0001"});
    let off = s.tool(&boss, "integrate_change", call.clone()).await;
    assert_eq!(off["isError"], true, "{off}");
    assert!(tool_text(&off).contains("integration is off"), "{off}");
    let off_again = s.tool(&boss, "integrate_change", call).await;
    assert_eq!(off_again["isError"], true);
    assert_eq!(tool_text(&off_again), tool_text(&off));

    s.allow(true).await;
    let refused = s
        .tool(
            &worker,
            "integrate_change",
            json!({"issue": "AA-1", "request_id": "mcp-worker-01"}),
        )
        .await;
    assert_eq!(refused["isError"], true, "{refused}");
    assert!(tool_text(&refused).contains("coordinator"), "{refused}");
    assert_eq!(main_tip(&repo), before);

    let call = json!({"issue": "AA-1", "request_id": "mcp-boss-0001"});
    let done = s.tool(&boss, "integrate_change", call.clone()).await;
    assert_eq!(done["isError"], false, "{done}");
    let after = main_tip(&repo);
    assert_ne!(after, before);
    assert_eq!(
        done["structuredContent"]["integration"]["result"],
        after.as_str()
    );
    assert!(
        tool_text(&done).starts_with("Integrated into main"),
        "{done}"
    );

    let again = s.tool(&boss, "integrate_change", call).await;
    assert_eq!(again["isError"], false);
    assert_eq!(again["_meta"]["idempotent_replay"], true, "{again}");
    assert_eq!(again["structuredContent"], done["structuredContent"]);
    assert_eq!(main_tip(&repo), after);

    let read = s
        .tool(&worker, "get_change", json!({"issue": "AA-1"}))
        .await;
    assert_eq!(
        read["structuredContent"]["integration"]["state"],
        "integrated"
    );
    assert_eq!(read["structuredContent"]["change"]["state"], "integrated");
}

#[tokio::test]
async fn the_agent_approvals_setting_is_the_owners_and_is_on_the_settings_sheet() {
    let (s, _dir, _repo) = world(false).await;
    const PATH: &str = "/api/v1/projects/AA/agent-approvals";
    assert_eq!(
        s.ok("GET", PATH, Value::Null).await,
        json!({"counts": false})
    );

    let member = s.user_key("member", "write").await;
    let refused = s
        .call(&member, "PUT", PATH, Some(json!({"counts": true})), None)
        .await;
    assert_eq!(refused.status, 403, "{}", refused.body);
    let reader = s.user_key("reader", "read").await;
    let read = s
        .call(&reader, "PUT", PATH, Some(json!({"counts": true})), None)
        .await;
    assert!(read.status == 403, "{}", read.body);
    assert_eq!(
        s.ok("GET", PATH, Value::Null).await,
        json!({"counts": false})
    );

    let settings = "/p/AA/settings/integration";
    let shown = s.page(&s.owner, settings).await;
    assert!(
        shown.body.contains("data-setting=\"/agent-approvals\""),
        "{}",
        shown.body
    );
    assert_eq!(s.page(&member, settings).await.status, 404);

    assert_eq!(
        s.ok("PUT", PATH, json!({"counts": true})).await,
        json!({"counts": true})
    );
    assert_eq!(
        s.ok("GET", PATH, Value::Null).await,
        json!({"counts": true})
    );
}

#[tokio::test]
async fn a_checked_out_base_branch_is_warned_of_before_the_first_attempt() {
    let (s, _dir, repo) = world(false).await;
    const WARNING: &str = "the base branch main is checked out";
    let settings = "/p/AA/settings/integration";
    let changes = "/p/AA/1/changes";

    let page = s.page(&s.owner, settings).await;
    assert!(!page.body.contains(WARNING), "{}", page.body);
    git(&repo, &["checkout", "-q", "main"]);
    // Before the switch is turned on, so turning it on is warned of.
    let page = s.page(&s.owner, settings).await;
    assert!(page.body.contains(WARNING), "{}", page.body);
    let page = s.page(&s.owner, changes).await;
    assert!(!page.body.contains(WARNING), "integration is off");

    s.allow(true).await;
    let page = s.page(&s.owner, changes).await;
    assert!(page.body.contains(WARNING), "{}", page.body);
    assert_eq!(s.count("SELECT COUNT(*) FROM change_integration").await, 0);

    git(&repo, &["checkout", "-q", "--detach"]);
    for path in [settings, changes] {
        let page = s.page(&s.owner, path).await;
        assert!(!page.body.contains(WARNING), "{}", page.body);
    }
}

fn request_id_of(page: &str) -> String {
    let at = page
        .find("name=\"request_id\" value=\"")
        .expect("the form carries a request id");
    let rest = &page[at + "name=\"request_id\" value=\"".len()..];
    rest[..rest.find('"').unwrap()].to_string()
}

#[tokio::test]
async fn the_changes_tab_integrates_with_a_plain_form_and_the_setting_is_in_the_project_settings() {
    let (s, _dir, repo) = world(false).await;
    let before = main_tip(&repo);
    let member = s.user_key("member", "write").await;
    let reader = s.user_key("reader", "read").await;

    // The setting is in the owner's project settings only.
    let settings = "/p/AA/settings/integration";
    let shown = s.page(&s.owner, settings).await;
    assert!(shown.body.contains("Allow integration"), "{}", shown.body);
    assert!(shown.body.contains("data-setting=\"/integration\""));
    assert_eq!(s.page(&member, settings).await.status, 404);

    // Off: no button, and the tab says why.
    let page = s.page(&s.owner, "/p/AA/1/changes").await;
    assert!(!page.body.contains("/changes/integrate"), "{}", page.body);
    assert!(page.body.contains("Integration is off for this project"));

    // A press while it is off (a page drawn before it was turned off).
    let off = s
        .post_form("/p/AA/1/changes/integrate", "request_id=form-off-000001")
        .await;
    assert_eq!(off.status, 409, "{}", off.body);
    assert!(off.body.contains("Not integrated: integration is off"));
    assert_eq!(main_tip(&repo), before);

    s.allow(true).await;
    // A read key does not get the button; a person with write does.
    let page = s.page(&reader, "/p/AA/1/changes").await;
    assert!(!page.body.contains("/changes/integrate"));
    let page = s.page(&member, "/p/AA/1/changes").await;
    assert!(page.body.contains("action=\"/p/AA/1/changes/integrate\""));
    let page = s.page(&s.owner, "/p/AA/1/changes").await;
    let id = request_id_of(&page.body);

    let pressed = s
        .post_form("/p/AA/1/changes/integrate", &format!("request_id={id}"))
        .await;
    assert_eq!(pressed.status, 303, "{}", pressed.body);
    assert_eq!(pressed.header("location"), Some("/p/AA/1/changes"));
    let after = main_tip(&repo);
    assert_ne!(after, before);

    // Pressed twice (the same page): one integration.
    let twice = s
        .post_form("/p/AA/1/changes/integrate", &format!("request_id={id}"))
        .await;
    assert_eq!(twice.status, 303, "{}", twice.body);
    assert_eq!(main_tip(&repo), after);
    assert_eq!(s.count("SELECT COUNT(*) FROM change_integration").await, 1);

    let page = s.page(&s.owner, "/p/AA/1/changes").await;
    assert!(
        page.body.contains("data-state=\"integrated\""),
        "{}",
        page.body
    );
    assert!(page.body.contains(&after[..10]));
    assert!(
        !page.body.contains("/changes/integrate"),
        "no button once integrated"
    );

    // A form from another site is refused.
    let forged = send(
        s.addr,
        "POST",
        "/p/AA/1/changes/integrate",
        &[
            ("Cookie", &s.cookie),
            ("Origin", "http://evil.example"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        "request_id=form-evil-000001",
    )
    .await;
    assert_eq!(forged.status, 403);
}

/// At 390px the attempt's text and the conflicting paths wrap instead of
/// widening the page: nothing in their rules depends on the width.
#[test]
fn the_integration_part_wraps_at_phone_width() {
    let css = include_str!("../assets/app.css").replace('\r', "");
    let rule = |marker: &str| {
        let at = css.find(marker).unwrap_or_else(|| panic!("{marker}"));
        css[at..at + css[at..].find('}').expect("closes")].to_string()
    };
    assert!(rule("\n.change-attempt > p {").contains("overflow-wrap: anywhere"));
    assert!(rule("\n.change-subject,\n.diff-path {").contains("overflow-wrap: anywhere"));
    assert!(rule("\n.change-conflicts {").contains("display: grid"));
}
