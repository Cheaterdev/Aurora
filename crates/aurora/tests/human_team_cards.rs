//! A card of a human team: no run is started to do it, a member's own agent
//! reads its brief over MCP and finishes it, and a role team still reviews it.
//! The agents are the `fake_agent` example; no real agent is run.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use aurora::runner::{RunnerConfig, RunnerOptions};
use aurora_store::Store;
use aurora_store::workflow_engine::Settings;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;
use common::change::{repository, seed};

const MEMBER_KEY: &str = "aur_member_key_of_a_person_in_a_team_for_tests";
const NOTE: &str = "human team crew";

fn fake_agent() -> PathBuf {
    let bin = PathBuf::from(common::harness::BIN);
    let name = format!("fake_agent{}", std::env::consts::EXE_SUFFIX);
    let path = bin.parent().expect("a folder").join("examples").join(name);
    assert!(
        path.exists(),
        "build the examples first: {}",
        path.display()
    );
    path
}

struct World {
    addr: SocketAddr,
    owner: String,
    store: Store,
    dir: tempfile::TempDir,
    stop: Option<oneshot::Sender<()>>,
}

impl Drop for World {
    fn drop(&mut self) {
        self.store.close_blocking();
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl World {
    async fn call(&self, key: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {key}\r\nContent-Type: application/json\r\n\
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

    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, value) = self
            .call(&self.owner, method, &format!("/api/v1{path}"), body)
            .await;
        assert!(
            (200..300).contains(&status),
            "{method} {path}: {status} {value}"
        );
        value
    }

    async fn tool(&self, key: &str, name: &str, arguments: Value) -> Value {
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": arguments}});
        let (status, value) = self.call(key, "POST", "/mcp", call).await;
        assert_eq!(status, 200, "{name}: {value}");
        let result = value["result"].clone();
        assert_eq!(result["isError"], false, "{name}: {result}");
        result
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |c| Ok(c.query_row(sql, [], |row| row.get(0))?))
            .await
            .unwrap()
    }

    /// Waits until the count of `sql` is `want`.
    async fn until(&self, sql: &'static str, want: i64) {
        let started = Instant::now();
        while self.count(sql).await != want {
            assert!(
                started.elapsed() < Duration::from_secs(60),
                "never {want}: {sql}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let owner = common::owner_key(&store).await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let options = RunnerOptions {
        poll_every: Duration::from_millis(100),
        timeout_override: None,
        schedule_every: Duration::from_millis(100),
        ..RunnerOptions::default()
    };
    let config = RunnerConfig::for_server(&store, addr, options);
    let runner = aurora::Runner::start(store.clone(), config).await.unwrap();
    // It ends by itself when the store closes.
    aurora::workflow_engine::spawn(store.clone(), runner.clone(), Settings::default())
        .await
        .unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    tokio::spawn(aurora::serve_with(
        listener,
        store.clone(),
        async {
            let _ = stopped.await;
        },
        aurora::ShutdownHooks::new(),
        Some(runner),
    ));
    World {
        addr,
        owner,
        store,
        dir,
        stop: Some(stop),
    }
}

#[tokio::test]
async fn a_card_of_a_human_team_starts_nothing_and_is_finished_by_a_member() {
    let w = world().await;
    w.ok("POST", "/projects", json!({"key": "AA", "name": "Alpha"}))
        .await;
    w.ok("POST", "/projects/AA/issue-types", json!({"name": "Task"}))
        .await;
    for title in ["Draw the logo", "Blocked one", "Blocker"] {
        w.ok(
            "POST",
            "/projects/AA/issues",
            json!({"title": title, "description": "Make it blue."}),
        )
        .await;
    }
    let (repo, work) = repository(&w.dir.path().join("repo"), "aurora/AA-1-run1", false);
    seed(&w.store, 1, "AA", 1, "builder", &repo, work).await;
    w.ok(
        "PATCH",
        "/projects/AA",
        json!({"rules": "Write it in plain words."}),
    )
    .await;

    w.store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (90, 'alice', 'human', 'member')",
                [],
            )?;
            tx.execute(
                "INSERT INTO api_key (user_id, name, prefix, key_hash, scope, created)
                 VALUES (90, 'tests', 'aur_memb', ?1, 'write', 1)",
                [format!("{:x}", Sha256::digest(MEMBER_KEY.as_bytes()))],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let area = w
        .ok(
            "POST",
            "/projects/AA/contexts",
            json!({"name": "brand", "instructions": "Ask before changing colours."}),
        )
        .await;
    w.ok(
        "POST",
        "/teams",
        json!({"sort": "human", "name": "crew", "members": ["alice"], "areas": [area["id"]]}),
    )
    .await;

    let calls = w.dir.path().join("calls");
    std::fs::create_dir(&calls).unwrap();
    let mut agents = Vec::new();
    for name in ["bot", "rex"] {
        let made = w
            .ok(
                "POST",
                "/agents",
                json!({"name": name, "command": fake_agent().display().to_string(),
                       "args": ["--calls", calls.display().to_string()],
                       "projects": ["AA"], "create_key": true}),
            )
            .await;
        agents.push(made["agent"].clone());
    }
    let (bot, rex) = (&agents[0], &agents[1]);
    w.tool(
        &w.owner,
        "save_team",
        json!({"team": "rex", "duty": "role"}),
    )
    .await;

    // A queued run of an agent team ends when the card is given to people.
    w.ok(
        "POST",
        "/projects/AA/issues/3/links",
        json!({"kind": "blocks", "to": 2}),
    )
    .await;
    w.ok("PATCH", "/projects/AA/issues/2", json!({"assignee": "bot"}))
        .await;
    w.until("SELECT COUNT(*) FROM run WHERE status = 'queued'", 1)
        .await;
    w.ok(
        "PATCH",
        "/projects/AA/issues/2",
        json!({"assignee": "crew"}),
    )
    .await;
    w.until(
        "SELECT COUNT(*) FROM run
         WHERE status = 'canceled' AND error LIKE '%human team crew%'",
        1,
    )
    .await;

    // The card has no run of its own yet but the seeded one.
    const RUNS_ON_CARD: &str = "SELECT COUNT(*) FROM run r JOIN issue i ON i.id = r.issue_id
                                WHERE i.number = 1";
    assert_eq!(w.count(RUNS_ON_CARD).await, 1);

    let given = w
        .ok(
            "PATCH",
            "/projects/AA/issues/1",
            json!({"assignee": "crew"}),
        )
        .await;
    assert!(given["no_run"].as_str().unwrap().contains(NOTE), "{given}");
    let comment = w
        .ok(
            "POST",
            "/projects/AA/issues/1/comments",
            json!({"body": "@crew this one is yours"}),
        )
        .await;
    assert!(
        comment["notices"][0].as_str().unwrap().contains("no run"),
        "{comment}"
    );
    let (status, refused) = w
        .call(
            &w.owner,
            "POST",
            &format!("/api/v1/agents/{}/runs", bot["id"]),
            json!({"issue": "AA-1"}),
        )
        .await;
    assert_eq!(status, 409, "{refused}");
    assert!(refused.to_string().contains(NOTE), "{refused}");

    // An automation and a workflow step, both fired by the member's first move.
    let rule = w
        .ok(
            "POST",
            "/projects/AA/automations",
            json!({"name": "go", "trigger": {"event": "issue.moved"},
                   "actions": [{"kind": "start_agent", "agent": "bot"}]}),
        )
        .await;
    w.ok(
        "POST",
        "/projects/AA/workflows",
        json!({"definition": {
            "name": "chain",
            "budget": {"max_runs_per_day": 20},
            "nodes": [{"key": "a", "role": "build", "agent": "bot"}],
            "links": [{"key": "start", "on": "issue.moved", "action": {"kind": "start_node"},
                       "to": "a", "settle_seconds": 0}],
        }}),
    )
    .await;
    w.ok("POST", "/projects/AA/workflows/chain/enable", Value::Null)
        .await;

    let brief = w
        .tool(MEMBER_KEY, "get_brief", json!({"issue": "AA-1"}))
        .await;
    let text = brief["structuredContent"]["brief"].as_str().unwrap();
    for part in [
        "Draw the logo",
        "Make it blue.",
        NOTE,
        "context \"brand\"",
        "Ask before changing colours.",
        "Write it in plain words.",
        "this one is yours",
        "handoff",
    ] {
        assert!(text.contains(part), "no {part:?} in: {text}");
    }

    w.tool(
        MEMBER_KEY,
        "move_issue",
        json!({"issue": "AA-1", "state_type": "started"}),
    )
    .await;
    // Both say why they started nothing.
    w.until(
        "SELECT COUNT(*) FROM workflow_firing
         WHERE state = 'refused' AND reason LIKE '%human team crew%'",
        2,
    )
    .await;
    let firings = w
        .ok(
            "GET",
            &format!("/projects/AA/automation-firings?rule={}", rule["id"]),
            Value::Null,
        )
        .await;
    assert!(firings.to_string().contains(NOTE), "{firings}");

    w.tool(
        MEMBER_KEY,
        "add_comment",
        json!({"issue": "AA-1", "body": "Handoff: the logo is drawn and checked by eye."}),
    )
    .await;
    w.tool(
        MEMBER_KEY,
        "move_issue",
        json!({"issue": "AA-1", "state_type": "completed"}),
    )
    .await;
    assert_eq!(w.count(RUNS_ON_CARD).await, 1);

    let review = w
        .ok("POST", "/projects/AA/issues/1/change/reviews", json!({}))
        .await["review"]["id"]
        .as_i64()
        .unwrap();
    std::fs::write(
        calls.join("AA-1.json"),
        json!([{"tool": "decide_review",
                "arguments": {"review": review, "decision": "approve"}}])
        .to_string(),
    )
    .unwrap();
    w.ok(
        "POST",
        &format!("/projects/AA/issues/1/change/reviews/{review}/reviewers"),
        json!({"user_id": rex["user_id"]}),
    )
    .await;
    w.until(
        "SELECT COUNT(*) FROM run r JOIN agent a ON a.id = r.agent_id
         JOIN user u ON u.id = a.user_id
         WHERE u.name = 'rex' AND r.status = 'succeeded'",
        1,
    )
    .await;
    let listed = w
        .tool(&w.owner, "list_reviews", json!({"issue": "AA-1"}))
        .await;
    let found = &listed["structuredContent"]["reviews"][0];
    assert_eq!(found["decisions"][0]["actor_name"], "rex", "{found}");
    assert_eq!(found["decisions"][0]["decision"], "approve", "{found}");

    // A role team acts on anyone's work, so a person may start it here too.
    w.ok(
        "POST",
        &format!("/agents/{}/runs", rex["id"]),
        json!({"issue": "AA-1"}),
    )
    .await;
}
