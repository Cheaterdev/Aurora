//! A person asks an agent to review a change: the runner starts it with the
//! reviewer prompt, it comments and decides through the review tools, and it
//! cannot act on a change it was not asked to review. The agent is the
//! `fake_agent` example; no real agent is run.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use aurora::runner::{RunnerConfig, RunnerOptions};
use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;
use common::change::{repository, seed};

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
    async fn call(&self, key: &str, method: &str, path: &str, body: Option<Value>) -> (u16, Value) {
        let body = body.map(|b| b.to_string()).unwrap_or_default();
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

    async fn ok(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, value) = self.call(&self.owner, method, path, body).await;
        assert!(
            (200..300).contains(&status),
            "{method} {path}: {status} {value}"
        );
        value
    }

    async fn tool(&self, key: &str, name: &str, arguments: Value) -> Value {
        let (status, value) = self
            .call(
                key,
                "POST",
                "/mcp",
                Some(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                            "params": {"name": name, "arguments": arguments}})),
            )
            .await;
        assert_eq!(status, 200, "{name}: {value}");
        value["result"].clone()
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
    let world = World {
        addr,
        owner,
        store,
        dir,
        stop: Some(stop),
    };
    world
        .ok(
            "POST",
            "/api/v1/projects",
            Some(json!({"key": "AA", "name": "Alpha"})),
        )
        .await;
    world
        .ok(
            "POST",
            "/api/v1/projects/AA/issue-types",
            Some(json!({"name": "Task"})),
        )
        .await;
    for title in ["Review me", "Not asked"] {
        world
            .ok(
                "POST",
                "/api/v1/projects/AA/issues",
                Some(json!({"title": title})),
            )
            .await;
    }
    let (repo, work) = repository(&world.dir.path().join("repo"), "aurora/AA-1-run1", false);
    for (number, agent) in [(1, "builder"), (2, "builder2")] {
        seed(&world.store, 1, "AA", number, agent, &repo, work.clone()).await;
    }
    world
}

#[tokio::test]
async fn an_agent_asked_to_review_is_started_comments_and_decides_and_only_there() {
    let w = world().await;
    let calls = w.dir.path().join("calls");
    std::fs::create_dir(&calls).unwrap();
    let made = w
        .ok(
            "POST",
            "/api/v1/agents",
            Some(
                json!({"name": "rex", "command": fake_agent().display().to_string(),
                        "args": ["--calls", calls.display().to_string()],
                        "projects": ["AA"], "create_key": true}),
            ),
        )
        .await;
    let rex = made["agent"]["user_id"].as_i64().unwrap();
    let rex_key = made["key"].as_str().unwrap().to_string();

    let mut ids = Vec::new();
    for number in [1, 2] {
        let path = format!("/api/v1/projects/AA/issues/{number}/change/reviews");
        let review = w.ok("POST", &path, Some(json!({}))).await["review"].clone();
        ids.push(review["id"].as_i64().unwrap());
    }
    std::fs::write(
        calls.join("AA-1.json"),
        json!([
            {"tool": "add_review_comment",
             "arguments": {"review": ids[0], "body": "please rename this"}},
            {"tool": "decide_review",
             "arguments": {"review": ids[0], "decision": "request_changes", "note": "rename"}},
            {"tool": "decide_review",
             "arguments": {"review": ids[1], "decision": "approve"}},
        ])
        .to_string(),
    )
    .unwrap();

    // Asking the agent for the first review starts its run.
    let first = format!(
        "/api/v1/projects/AA/issues/1/change/reviews/{}/reviewers",
        ids[0]
    );
    w.ok("POST", &first, Some(json!({"user_id": rex}))).await;
    let started = Instant::now();
    let run = loop {
        let runs = w.ok("GET", "/api/v1/runs", None).await;
        let found = runs
            .as_array()
            .unwrap()
            .iter()
            .find(|r| {
                r["agent"] == "rex"
                    && !matches!(
                        r["status"].as_str(),
                        Some("queued" | "starting" | "running")
                    )
            })
            .cloned();
        if let Some(run) = found {
            break run;
        }
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "the review run never ended"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(run["status"], "succeeded", "{run}");
    let detail = w
        .ok("GET", &format!("/api/v1/runs/{}", run["id"]), None)
        .await;
    let prompt = detail.to_string();
    assert!(prompt.contains("Act only on review"), "{prompt}");

    let listed = w
        .tool(&w.owner, "list_reviews", json!({"issue": "AA-1"}))
        .await;
    let review = &listed["structuredContent"]["reviews"][0];
    assert_eq!(review["state"], "changes_requested", "{review}");
    assert_eq!(review["decisions"][0]["actor_kind"], "agent");
    let threads = w
        .tool(
            &w.owner,
            "list_review_comments",
            json!({"issue": "AA-1", "review": ids[0]}),
        )
        .await;
    assert_eq!(
        threads["structuredContent"]["threads"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    // The same agent was not asked about the second change: its call from the
    // run was refused, and so are the same calls made directly.
    let other = w
        .tool(&w.owner, "list_reviews", json!({"issue": "AA-2"}))
        .await;
    assert_eq!(
        other["structuredContent"]["reviews"][0]["decisions"],
        json!([])
    );
    for (name, args) in [
        (
            "decide_review",
            json!({"issue": "AA-2", "review": ids[1], "decision": "approve"}),
        ),
        (
            "add_review_comment",
            json!({"issue": "AA-2", "review": ids[1], "body": "hi"}),
        ),
    ] {
        let refused = w.tool(&rex_key, name, args).await;
        assert_eq!(refused["isError"], true, "{name}: {refused}");
    }
}
