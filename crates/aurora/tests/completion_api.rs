//! The completion policy over HTTP: what an agent must show before a card
//! reaches a completed column, and what a person may still do.
//!
//! The "build check" is the `fake_agent` example built next to the test
//! binaries: it exists on every platform and exits with the code it is given.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use aurora_store::Store;
use aurora_store::agents::{self, NewAgent};
use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::projects::{self, ProjectPatch};
use aurora_store::runs::{self, NewRun, RunReason};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;
use crate::common::change::{git, repository, seed, tip};

fn fake_agent() -> String {
    let bin = PathBuf::from(common::harness::BIN);
    let name = format!("fake_agent{}", std::env::consts::EXE_SUFFIX);
    let path = bin.parent().expect("a folder").join("examples").join(name);
    assert!(
        path.exists(),
        "build the examples first: {}",
        path.display()
    );
    path.display().to_string()
}

struct Reply {
    status: u16,
    head: String,
    body: Value,
}

impl Reply {
    fn replayed(&self) -> bool {
        self.head.contains("idempotent-replay: true")
    }
}

#[derive(Clone)]
struct Api {
    addr: std::net::SocketAddr,
    owner: String,
    agent: String,
}

impl Api {
    async fn call(
        &self,
        key: &str,
        method: &str,
        path: &str,
        body: Option<Value>,
        request_id: Option<&str>,
    ) -> Reply {
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let id = request_id.map_or(String::new(), |id| format!("Idempotency-Key: {id}\r\n"));
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {key}\r\n{id}\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).await.unwrap();
        let status = raw.split(' ').nth(1).unwrap().parse().unwrap();
        let (head, text) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
        let text = text.trim();
        let body = if text.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(text).unwrap_or_else(|_| panic!("not JSON: {raw}"))
        };
        Reply {
            status,
            head: head.to_ascii_lowercase(),
            body,
        }
    }

    async fn owner(&self, method: &str, path: &str, body: Option<Value>) -> Reply {
        self.call(&self.owner, method, path, body, None).await
    }

    async fn agent(&self, method: &str, path: &str, body: Option<Value>) -> Reply {
        self.call(&self.agent, method, path, body, None).await
    }

    async fn set_policy(&self, body: Value) {
        let reply = self
            .owner(
                "PATCH",
                "/api/v1/projects/TRK/completion-policy",
                Some(body),
            )
            .await;
        assert_eq!(reply.status, 200, "{}", reply.body);
    }

    async fn check_policy(&self, args: &[&str]) {
        let mut command = vec![fake_agent()];
        command.extend(args.iter().map(ToString::to_string));
        self.set_policy(json!({"require_check": true, "check_command": command}))
            .await;
    }

    async fn column(&self, state: &str) -> i64 {
        let columns = self
            .owner("GET", "/api/v1/projects/TRK/columns", None)
            .await
            .body;
        columns
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["state_type"] == state)
            .unwrap()["id"]
            .as_i64()
            .unwrap()
    }

    async fn move_to(&self, key: &str, number: i64, column: i64, id: Option<&str>) -> Reply {
        self.call(
            key,
            "POST",
            &format!("/api/v1/projects/TRK/issues/{number}/move"),
            Some(json!({ "column_id": column })),
            id,
        )
        .await
    }

    async fn column_of(&self, number: i64) -> i64 {
        self.owner(
            "GET",
            &format!("/api/v1/projects/TRK/issues/{number}"),
            None,
        )
        .await
        .body["column_id"]
            .as_i64()
            .unwrap()
    }

    async fn comments(&self, number: i64) -> Vec<Value> {
        let reply = self
            .owner(
                "GET",
                &format!("/api/v1/projects/TRK/issues/{number}/comments"),
                None,
            )
            .await;
        reply
            .body
            .as_array()
            .cloned()
            .or_else(|| reply.body["items"].as_array().cloned())
            .unwrap_or_default()
    }

    async fn events(&self, number: i64, kind: &str) -> Vec<Value> {
        let reply = self
            .owner(
                "GET",
                &format!("/api/v1/projects/TRK/issues/{number}/events"),
                None,
            )
            .await;
        let all = reply
            .body
            .as_array()
            .cloned()
            .or_else(|| reply.body["items"].as_array().cloned())
            .or_else(|| reply.body["events"].as_array().cloned())
            .unwrap_or_else(|| panic!("no event list in {}", reply.body));
        all.into_iter().filter(|e| e["kind"] == kind).collect()
    }
}

struct Server {
    api: Api,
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

/// A project TRK with issues 1 and 2 started, an owner, and an agent user.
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
    let mut api = Api {
        addr,
        owner: owner.clone(),
        agent: String::new(),
    };
    let made = api
        .owner("POST", "/api/v1/users", Some(json!({"name": "bot"})))
        .await;
    assert_eq!(made.status, 201, "{}", made.body);
    let key = api
        .owner(
            "POST",
            "/api/v1/keys",
            Some(json!({"name": "bot", "scope": "write", "user_id": made.body["id"]})),
        )
        .await;
    assert_eq!(key.status, 201, "{}", key.body);
    api.agent = key.body["key"].as_str().unwrap().to_string();
    let made = api
        .owner(
            "POST",
            "/api/v1/projects",
            Some(json!({"key": "TRK", "name": "T"})),
        )
        .await;
    assert_eq!(made.status, 201);
    api.owner(
        "POST",
        "/api/v1/projects/TRK/issue-types",
        Some(json!({"name": "Task"})),
    )
    .await;
    let started = api.column("started").await;
    for title in ["one", "two"] {
        let made = api
            .owner(
                "POST",
                "/api/v1/projects/TRK/issues",
                Some(json!({"title": title, "column_id": started})),
            )
            .await;
        assert_eq!(made.status, 201, "{}", made.body);
    }
    Server {
        api,
        store,
        _dir: dir,
        stop: Some(stop),
    }
}

#[tokio::test]
async fn with_no_rule_an_agent_moves_a_card_as_before() {
    let server = start().await;
    let api = &server.api;
    let done = api.column("completed").await;
    let reply = api.move_to(&api.agent, 1, done, None).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(api.column_of(1).await, done);
    assert!(api.events(1, "issue.completion_refused").await.is_empty());
    let moved = api.events(1, "issue.moved").await;
    assert!(moved[0]["payload"].get("policy").is_none(), "{moved:?}");
}

#[tokio::test]
async fn the_policy_defaults_to_off_and_only_the_owner_sets_it() {
    let server = start().await;
    let api = &server.api;
    let read = api
        .owner("GET", "/api/v1/projects/TRK/completion-policy", None)
        .await;
    assert_eq!(read.status, 200);
    assert_eq!(read.body["require_blockers_done"], false);
    assert_eq!(read.body["require_check"], false);
    assert_eq!(read.body["check_timeout_seconds"], 600);

    let denied = api
        .agent(
            "PATCH",
            "/api/v1/projects/TRK/completion-policy",
            Some(json!({"require_blockers_done": true})),
        )
        .await;
    assert_eq!(denied.status, 403);

    let needs_command = api
        .owner(
            "PATCH",
            "/api/v1/projects/TRK/completion-policy",
            Some(json!({"require_check": true})),
        )
        .await;
    assert_eq!(needs_command.status, 422, "{}", needs_command.body);
    let too_long = api
        .owner(
            "PATCH",
            "/api/v1/projects/TRK/completion-policy",
            Some(json!({"check_timeout_seconds": 3601})),
        )
        .await;
    assert_eq!(too_long.status, 422);

    api.check_policy(&["--exit", "0"]).await;
    let for_owner = api
        .owner("GET", "/api/v1/projects/TRK/completion-policy", None)
        .await;
    assert_eq!(for_owner.body["require_check"], true);
    assert!(for_owner.body["check_command"].is_array());
    let for_agent = api
        .agent("GET", "/api/v1/projects/TRK/completion-policy", None)
        .await;
    assert_eq!(for_agent.body["require_check"], true);
    assert!(
        for_agent.body.get("check_command").is_none(),
        "an agent must not read the command: {}",
        for_agent.body
    );
    // The log says the command changed, never what it is.
    let logged = api
        .owner("GET", "/api/v1/projects/TRK/issues/1/events", None)
        .await;
    assert_eq!(logged.status, 200);
}

#[tokio::test]
async fn the_blockers_rule_refuses_and_lists_the_open_blockers() {
    let server = start().await;
    let api = &server.api;
    api.set_policy(json!({"require_blockers_done": true})).await;
    let linked = api
        .owner(
            "POST",
            "/api/v1/projects/TRK/issues/1/links",
            Some(json!({"kind": "blocks", "to": 2})),
        )
        .await;
    assert_eq!(linked.status, 201);
    let done = api.column("completed").await;
    let started = api.column_of(2).await;

    let refused = api.move_to(&api.agent, 2, done, None).await;
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert_eq!(refused.body["refusal"]["rule"], "blockers_done");
    assert_eq!(
        refused.body["refusal"]["blockers"][0]["identifier"],
        "TRK-1"
    );
    assert!(refused.body["error"].as_str().unwrap().contains("TRK-1"));
    assert_eq!(api.column_of(2).await, started, "the card stays");
    let comments = api.comments(2).await;
    assert_eq!(comments.len(), 1, "{comments:?}");
    assert!(comments[0]["body"].as_str().unwrap().contains("TRK-1"));
    assert_eq!(api.events(2, "issue.completion_refused").await.len(), 1);

    // Once the blocker is done the card may follow.
    assert_eq!(api.move_to(&api.agent, 1, done, None).await.status, 200);
    assert_eq!(api.move_to(&api.agent, 2, done, None).await.status, 200);
    assert_eq!(api.column_of(2).await, done);
}

#[tokio::test]
async fn a_passing_check_lets_the_move_through() {
    let server = start().await;
    let api = &server.api;
    api.check_policy(&["--exit", "0"]).await;
    let done = api.column("completed").await;
    let moved = api.move_to(&api.agent, 1, done, None).await;
    assert_eq!(moved.status, 200, "{}", moved.body);
    assert_eq!(api.column_of(1).await, done);
    let events = api.events(1, "issue.moved").await;
    assert_eq!(events[0]["payload"]["policy"]["check"], "passed");
    assert!(api.comments(1).await.is_empty());
}

#[tokio::test]
async fn a_failing_check_keeps_the_card_and_says_why_once() {
    let server = start().await;
    let api = &server.api;
    api.check_policy(&["--say", "the-test-that-broke", "--exit", "3"])
        .await;
    let done = api.column("completed").await;
    let before = api.column_of(1).await;
    let refused = api.move_to(&api.agent, 1, done, None).await;
    assert_eq!(refused.status, 409, "{}", refused.body);
    let why = &refused.body["refusal"];
    assert_eq!(why["rule"], "check");
    assert_eq!(why["outcome"], "failed");
    assert_eq!(why["exit_code"], 3);
    assert!(
        why["output_tail"]
            .as_str()
            .unwrap()
            .contains("the-test-that-broke"),
        "{why}"
    );
    assert_eq!(api.column_of(1).await, before);
    let comments = api.comments(1).await;
    assert_eq!(comments.len(), 1, "{comments:?}");
    let text = comments[0]["body"].as_str().unwrap();
    assert!(text.contains("exit code 3") && text.contains("the-test-that-broke"));
    let events = api.events(1, "issue.completion_refused").await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0]["payload"]["exit_code"], 3);
    assert!(events[0]["payload"].get("output_tail").is_none());
    assert!(api.events(1, "issue.moved").await.is_empty());
}

/// Fails on any commit whose files differ from `base`, passes on `base`.
async fn require_unchanged(api: &Api, repo: &Path, base: &str) {
    api.set_policy(json!({
        "require_check": true,
        "check_command": ["git", "diff", "--quiet", base, "HEAD"],
        "check_dir": repo.display().to_string(),
    }))
    .await;
}

fn assert_refused_on(reply: &Reply, revision: &str) {
    assert_eq!(reply.status, 409, "{}", reply.body);
    assert_eq!(reply.body["refusal"]["outcome"], "failed", "{}", reply.body);
    let output = reply.body["refusal"]["output_tail"].as_str().unwrap();
    assert!(output.contains(revision), "{output}");
}

/// Starts a run of a new agent on card 1 and returns its key and working copy.
async fn running_run(server: &Server, repo: &Path) -> (String, PathBuf) {
    let owner = server.api.owner("GET", "/api/v1/auth/me", None).await.body["user"]["id"]
        .as_i64()
        .unwrap();
    let repo_text = repo.display().to_string();
    let (key, copy) = server
        .store
        .write(move |tx| {
            let owner = Principal {
                user_id: owner,
                role: Role::Owner,
                scope: Scope::Write,
            };
            let now = aurora_store::now_millis();
            let agent = agents::create_agent(
                tx,
                now,
                &owner,
                NewAgent {
                    name: Some("builder".into()),
                    command: "x".into(),
                    projects: vec!["TRK".into()],
                    ..NewAgent::default()
                },
            )?;
            projects::update_project(
                tx,
                now,
                &owner,
                "TRK",
                ProjectPatch {
                    repo_path: Some(Some(repo_text.clone())),
                    base_branch: Some(Some("main".into())),
                    ..ProjectPatch::default()
                },
            )?;
            let made = runs::create_run(
                tx,
                now,
                None,
                NewRun {
                    agent_id: agent.id,
                    project: "TRK".into(),
                    number: 1,
                    reason: RunReason::Manual,
                    trigger_event_id: None,
                    message: Some("hello".into()),
                    template_source: Some("inline".into()),
                    template_id: None,
                    edited: true,
                    boot_id: "boot-1".into(),
                    failed: None,
                    worktree_root: Some(format!("{repo_text}-worktrees")),
                    base_branch: None,
                    comment_id: None,
                    limits: None,
                },
            )?;
            runs::mark_running(tx, now, made.run.id, 5)?;
            Ok((made.key.unwrap(), made.run.worktree_path.unwrap()))
        })
        .await
        .unwrap();
    git(repo, &["worktree", "add", "-q", "-b", "run", &copy, "main"]);
    (key, PathBuf::from(copy))
}

#[tokio::test]
async fn the_check_judges_the_commit_of_the_run_that_asks() {
    let server = start().await;
    let api = &server.api;
    let dir = tempfile::tempdir().unwrap();
    let (repo, _) = repository(&dir.path().join("repo"), "work", false);
    let base = tip(&repo);
    let (key, copy) = running_run(&server, &repo).await;
    require_unchanged(api, &repo, &base).await;
    // The configured folder, where the base branch is, passes.
    git(&repo, &["diff", "--quiet", &base, "HEAD"]);
    std::fs::write(copy.join("broken.txt"), "broken\n").unwrap();
    git(&copy, &["add", "-A"]);
    git(&copy, &["commit", "-q", "-m", "break it"]);
    let broken = git(&copy, &["rev-parse", "HEAD"]);
    let done = api.column("completed").await;
    let before = api.column_of(1).await;

    assert_refused_on(&api.move_to(&key, 1, done, None).await, &broken);
    assert_eq!(api.column_of(1).await, before);

    git(&copy, &["rm", "-q", "broken.txt"]);
    git(&copy, &["commit", "-q", "-m", "fix it"]);
    let moved = api.move_to(&key, 1, done, None).await;
    assert_eq!(moved.status, 200, "{}", moved.body);
    let left = std::fs::read_dir(server._dir.path().join("checks"))
        .unwrap()
        .count();
    assert_eq!(left, 0, "the copy was not removed");
}

#[tokio::test]
async fn without_a_run_the_check_judges_the_recorded_revision_of_the_card() {
    let server = start().await;
    let api = &server.api;
    let dir = tempfile::tempdir().unwrap();
    let (repo, work) = repository(&dir.path().join("repo"), "work", false);
    let base = tip(&repo);
    let owner = api.owner("GET", "/api/v1/auth/me", None).await.body["user"]["id"]
        .as_i64()
        .unwrap();
    seed(
        &server.store,
        owner,
        "TRK",
        1,
        "builder",
        &repo,
        work.clone(),
    )
    .await;
    require_unchanged(api, &repo, &base).await;
    let done = api.column("completed").await;
    assert_refused_on(&api.move_to(&api.agent, 1, done, None).await, &work);
    // A card with no work of its own is checked in the configured folder.
    let moved = api.move_to(&api.agent, 2, done, None).await;
    assert_eq!(moved.status, 200, "{}", moved.body);
}

#[tokio::test]
async fn a_check_that_cannot_start_is_a_failure_with_the_reason() {
    let server = start().await;
    let api = &server.api;
    api.set_policy(json!({
        "require_check": true,
        "check_command": ["no-such-program-for-aurora-tests"]
    }))
    .await;
    let done = api.column("completed").await;
    let refused = api.move_to(&api.agent, 1, done, None).await;
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert_eq!(refused.body["refusal"]["outcome"], "not_started");
    assert!(refused.body["refusal"]["detail"].is_string());
}

#[tokio::test]
async fn a_check_that_runs_too_long_is_stopped_and_counts_as_a_failure() {
    let server = start().await;
    let api = &server.api;
    api.set_policy(json!({"check_timeout_seconds": 1})).await;
    api.check_policy(&["--sleep", "60"]).await;
    let done = api.column("completed").await;
    let began = Instant::now();
    let refused = api.move_to(&api.agent, 1, done, None).await;
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert_eq!(refused.body["refusal"]["outcome"], "timed_out");
    assert!(
        began.elapsed() < Duration::from_secs(30),
        "the check was not stopped at its limit"
    );
    assert_ne!(api.column_of(1).await, done);
}

#[tokio::test]
async fn a_person_can_always_move_a_card_and_the_move_says_the_rules_were_bypassed() {
    let server = start().await;
    let api = &server.api;
    api.check_policy(&["--exit", "9"]).await;
    api.set_policy(json!({"require_blockers_done": true})).await;
    let done = api.column("completed").await;
    let moved = api.move_to(&api.owner, 1, done, None).await;
    assert_eq!(moved.status, 200, "{}", moved.body);
    let events = api.events(1, "issue.moved").await;
    assert_eq!(events[0]["payload"]["policy"]["bypassed"], true);
    assert!(api.events(1, "issue.completion_refused").await.is_empty());
}

#[tokio::test]
async fn a_second_move_while_a_check_runs_is_a_conflict() {
    let server = start().await;
    let api = server.api.clone();
    api.check_policy(&["--sleep", "3"]).await;
    let done = api.column("completed").await;
    let first = tokio::spawn({
        let api = api.clone();
        async move { api.move_to(&api.agent, 1, done, None).await }
    });
    tokio::time::sleep(Duration::from_millis(800)).await;
    let second = api.move_to(&api.agent, 1, done, None).await;
    assert_eq!(second.status, 409, "{}", second.body);
    assert!(
        second.body["error"]
            .as_str()
            .unwrap()
            .contains("already running"),
        "{}",
        second.body
    );
    assert!(second.body.get("refusal").is_none());
    let first = first.await.unwrap();
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(api.column_of(1).await, done);
    assert!(api.comments(1).await.is_empty(), "a conflict adds nothing");
}

#[tokio::test]
async fn a_repeated_request_does_not_run_the_check_again_or_double_the_comment() {
    let server = start().await;
    let api = &server.api;
    // The check writes a marker before it sleeps and the move waits for the
    // check, so a marker present after the repeat means the check ran again.
    let marks = tempfile::tempdir().unwrap();
    let marker = marks.path().join("check-ran");
    let marker_arg = marker.display().to_string();
    api.check_policy(&["--touch", &marker_arg, "--sleep", "1", "--exit", "1"])
        .await;
    let done = api.column("completed").await;
    let first = api
        .move_to(&api.agent, 1, done, Some("completion-repeat-1"))
        .await;
    assert_eq!(first.status, 409, "{}", first.body);
    assert!(marker.exists(), "the first request did not run the check");
    std::fs::remove_file(&marker).unwrap();
    let second = api
        .move_to(&api.agent, 1, done, Some("completion-repeat-1"))
        .await;
    assert!(!marker.exists(), "the repeat ran the check again");
    assert_eq!(second.status, 409);
    assert!(second.replayed(), "{}", second.head);
    assert_eq!(second.body, first.body);
    assert_eq!(api.comments(1).await.len(), 1);
    assert_eq!(api.events(1, "issue.completion_refused").await.len(), 1);

    // A success repeats the same way.
    api.check_policy(&["--exit", "0"]).await;
    let ok = api
        .move_to(&api.agent, 2, done, Some("completion-repeat-2"))
        .await;
    assert_eq!(ok.status, 200, "{}", ok.body);
    let again = api
        .move_to(&api.agent, 2, done, Some("completion-repeat-2"))
        .await;
    assert!(again.replayed());
    assert_eq!(again.body, ok.body);
    assert_eq!(api.events(2, "issue.moved").await.len(), 1);
}

#[tokio::test]
async fn an_agent_cannot_create_a_card_directly_in_a_completed_column_under_a_check() {
    let server = start().await;
    let api = &server.api;
    let done = api.column("completed").await;
    let open = api
        .agent(
            "POST",
            "/api/v1/projects/TRK/issues",
            Some(json!({"title": "free", "column_id": done})),
        )
        .await;
    assert_eq!(open.status, 201, "{}", open.body);
    api.check_policy(&["--exit", "0"]).await;
    let refused = api
        .agent(
            "POST",
            "/api/v1/projects/TRK/issues",
            Some(json!({"title": "sneaky", "column_id": done})),
        )
        .await;
    assert_eq!(refused.status, 409, "{}", refused.body);
    let owner = api
        .owner(
            "POST",
            "/api/v1/projects/TRK/issues",
            Some(json!({"title": "by a person", "column_id": done})),
        )
        .await;
    assert_eq!(owner.status, 201);
}

async fn mcp(api: &Api, name: &str, arguments: Value) -> Value {
    let body = json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": { "name": name, "arguments": arguments }
    })
    .to_string();
    let mut stream = TcpStream::connect(api.addr).await.unwrap();
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Authorization: Bearer {}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        api.agent,
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let text = raw.split("\r\n\r\n").nth(1).unwrap_or("").trim();
    serde_json::from_str::<Value>(text).unwrap_or_else(|_| panic!("not JSON: {raw}"))["result"]
        .clone()
}

#[tokio::test]
async fn the_mcp_move_tool_obeys_the_same_rules() {
    let server = start().await;
    let api = &server.api;
    api.check_policy(&["--exit", "4"]).await;
    let refused = mcp(
        api,
        "move_issue",
        json!({"issue": "TRK-1", "state_type": "completed"}),
    )
    .await;
    assert_eq!(refused["isError"], true, "{refused}");
    let text = refused["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("refused") && text.contains("exit code 4"),
        "{text}"
    );
    assert_ne!(api.column_of(1).await, api.column("completed").await);

    api.check_policy(&["--exit", "0"]).await;
    let moved = mcp(
        api,
        "move_issue",
        json!({"issue": "TRK-1", "state_type": "completed"}),
    )
    .await;
    assert_ne!(moved["isError"], true, "{moved}");
    assert_eq!(api.column_of(1).await, api.column("completed").await);
}

// ---- human confirmation ----

impl Api {
    async fn mark(&self, number: i64, required: bool) -> Reply {
        self.owner(
            "PUT",
            &format!("/api/v1/projects/TRK/issues/{number}/confirmation"),
            Some(json!({ "required": required })),
        )
        .await
    }

    async fn confirmation(&self, number: i64) -> Value {
        self.owner(
            "GET",
            &format!("/api/v1/projects/TRK/issues/{number}/confirmation"),
            None,
        )
        .await
        .body
    }

    async fn finish_with_note(&self, number: i64, note: Option<&str>) -> Reply {
        let done = self.column("completed").await;
        let mut body = json!({ "column_id": done });
        if let Some(note) = note {
            body["note"] = json!(note);
        }
        self.agent(
            "POST",
            &format!("/api/v1/projects/TRK/issues/{number}/move"),
            Some(body),
        )
        .await
    }
}

#[tokio::test]
async fn an_unmarked_card_is_not_held_for_confirmation() {
    let server = start().await;
    let api = &server.api;
    assert_eq!(api.confirmation(1).await["state"], "none");
    let reply = api.finish_with_note(1, Some("ignored")).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
}

#[tokio::test]
async fn an_agent_finishing_a_marked_card_makes_it_ready_with_a_note_and_the_card_stays() {
    let server = start().await;
    let api = &server.api;
    let started = api.column_of(1).await;
    assert_eq!(api.mark(1, true).await.status, 200);
    assert_eq!(api.confirmation(1).await["state"], "required");
    api.mark(1, true).await;
    assert_eq!(api.events(1, "issue.confirmation_required").await.len(), 1);

    let none = api.finish_with_note(1, None).await;
    assert_eq!(none.status, 422, "{}", none.body);
    let blank = api.finish_with_note(1, Some("   ")).await;
    assert_eq!(blank.status, 422, "{}", blank.body);
    assert_eq!(api.confirmation(1).await["state"], "required");

    let note = "Open the board and check the new column header is not clipped";
    let refused = api.finish_with_note(1, Some(note)).await;
    assert_eq!(refused.status, 409, "{}", refused.body);
    assert_eq!(refused.body["refusal"]["rule"], "confirmation");
    assert_eq!(refused.body["refusal"]["note"], note);
    assert_eq!(api.column_of(1).await, started);
    let state = api.confirmation(1).await;
    assert_eq!(state["state"], "ready");
    assert_eq!(state["note"], note);
    let comments = api.comments(1).await;
    assert_eq!(comments.len(), 1);
    assert!(comments[0]["body"].as_str().unwrap().contains(note));
    assert_eq!(api.events(1, "issue.ready_for_confirmation").await.len(), 1);
    assert!(api.events(1, "issue.completion_refused").await.is_empty());
    let again = api.finish_with_note(1, Some(note)).await;
    assert_eq!(again.status, 409);
    assert_eq!(api.column_of(1).await, started);
}

#[tokio::test]
async fn only_a_person_marks_confirms_or_sends_back() {
    let server = start().await;
    let api = &server.api;
    let base = "/api/v1/projects/TRK/issues/1/confirmation";
    api.mark(1, true).await;
    api.finish_with_note(1, Some("look")).await;
    for (method, path, body) in [
        ("PUT", base.to_string(), json!({"required": false})),
        ("POST", format!("{base}/confirm"), json!({})),
        ("POST", format!("{base}/send-back"), json!({"reason": "no"})),
    ] {
        let reply = api.agent(method, &path, Some(body)).await;
        assert_eq!(reply.status, 403, "{method} {path}: {}", reply.body);
    }
    assert_eq!(api.confirmation(1).await["state"], "ready");
}

#[tokio::test]
async fn a_person_confirms_and_the_card_is_done() {
    let server = start().await;
    let api = &server.api;
    let base = "/api/v1/projects/TRK/issues/1/confirmation";
    let early = api
        .owner("POST", &format!("{base}/confirm"), Some(json!({})))
        .await;
    assert_eq!(early.status, 409, "{}", early.body);
    api.mark(1, true).await;
    api.finish_with_note(1, Some("look")).await;
    let done = api.column("completed").await;
    let confirmed = api
        .owner("POST", &format!("{base}/confirm"), Some(json!({})))
        .await;
    assert_eq!(confirmed.status, 200, "{}", confirmed.body);
    assert_eq!(api.column_of(1).await, done);
    assert_eq!(api.confirmation(1).await["state"], "confirmed");
    assert_eq!(api.events(1, "issue.confirmed").await.len(), 1);
}

#[tokio::test]
async fn a_person_sends_a_card_back_with_a_reason_and_it_waits_again() {
    let server = start().await;
    let api = &server.api;
    let base = "/api/v1/projects/TRK/issues/1/confirmation";
    let started = api.column_of(1).await;
    api.mark(1, true).await;
    api.finish_with_note(1, Some("look")).await;
    let back = api
        .owner(
            "POST",
            &format!("{base}/send-back"),
            Some(json!({"reason": "The header is still clipped on a narrow window"})),
        )
        .await;
    assert_eq!(back.status, 200, "{}", back.body);
    assert_eq!(back.body["state"], "required");
    assert_eq!(api.column_of(1).await, started);
    let comments = api.comments(1).await;
    let last = comments.last().unwrap()["body"].as_str().unwrap();
    assert!(last.contains("still clipped"), "{last}");
    assert_eq!(api.events(1, "issue.sent_back").await.len(), 1);
    let twice = api
        .owner(
            "POST",
            &format!("{base}/send-back"),
            Some(json!({"reason": "x"})),
        )
        .await;
    assert_eq!(twice.status, 409);
    let refused = api.finish_with_note(1, Some("fixed, look again")).await;
    assert_eq!(refused.status, 409);
    assert_eq!(api.confirmation(1).await["state"], "ready");
}

#[tokio::test]
async fn a_person_moving_the_card_to_done_by_hand_confirms_it() {
    let server = start().await;
    let api = &server.api;
    api.mark(1, true).await;
    let done = api.column("completed").await;
    let moved = api.move_to(&api.owner, 1, done, None).await;
    assert_eq!(moved.status, 200, "{}", moved.body);
    assert_eq!(api.confirmation(1).await["state"], "confirmed");
    let events = api.events(1, "issue.moved").await;
    assert_eq!(events[0]["payload"]["policy"]["confirmed"], true);
}

#[tokio::test]
async fn removing_the_mark_lets_the_agent_finish() {
    let server = start().await;
    let api = &server.api;
    api.mark(1, true).await;
    assert_eq!(api.mark(1, false).await.status, 200);
    assert_eq!(api.confirmation(1).await["state"], "none");
    let reply = api.finish_with_note(1, None).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
}

#[tokio::test]
async fn the_build_check_runs_before_a_person_is_asked() {
    let server = start().await;
    let api = &server.api;
    api.mark(1, true).await;
    api.check_policy(&["--exit", "3"]).await;
    let failed = api.finish_with_note(1, Some("look")).await;
    assert_eq!(failed.body["refusal"]["rule"], "check", "{}", failed.body);
    assert_eq!(api.confirmation(1).await["state"], "required");

    api.check_policy(&["--exit", "0"]).await;
    let held = api.finish_with_note(1, Some("look")).await;
    assert_eq!(held.status, 409);
    assert_eq!(
        held.body["refusal"]["rule"], "confirmation",
        "{}",
        held.body
    );
    assert_eq!(api.confirmation(1).await["state"], "ready");
}

#[tokio::test]
async fn a_repeated_request_does_not_double_the_note_comment() {
    let server = start().await;
    let api = &server.api;
    api.mark(1, true).await;
    let done = api.column("completed").await;
    let send = || {
        api.call(
            &api.agent,
            "POST",
            "/api/v1/projects/TRK/issues/1/move",
            Some(json!({"column_id": done, "note": "look"})),
            Some("confirm-once"),
        )
    };
    let first = send().await;
    let second = send().await;
    assert_eq!(first.status, 409);
    assert_eq!(second.status, 409);
    assert!(second.replayed());
    assert_eq!(api.comments(1).await.len(), 1);
}

#[tokio::test]
async fn the_mcp_move_tool_takes_the_note() {
    let server = start().await;
    let api = &server.api;
    api.mark(1, true).await;
    let missing = mcp(
        api,
        "move_issue",
        json!({"issue": "TRK-1", "state_type": "completed"}),
    )
    .await;
    assert_eq!(missing["isError"], true, "{missing}");
    let held = mcp(
        api,
        "move_issue",
        json!({"issue": "TRK-1", "state_type": "completed", "note": "Check the label colour"}),
    )
    .await;
    assert_eq!(held["isError"], true, "{held}");
    let text = held["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("ready for confirmation"), "{text}");
    assert_eq!(api.confirmation(1).await["state"], "ready");
}

#[tokio::test]
async fn why_blocked_names_the_assigned_agents_move_that_waits_for_a_person() {
    let server = start().await;
    let api = &server.api;
    let blocks = || async {
        let reply = api
            .owner("GET", "/api/v1/projects/TRK/issues/1/blocks", None)
            .await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        reply.body["blocks"].as_array().unwrap().clone()
    };
    let bot = api.agent("GET", "/api/v1/auth/me", None).await.body["user"]["id"]
        .as_i64()
        .unwrap();
    let assigned = api
        .owner(
            "PATCH",
            "/api/v1/projects/TRK/issues/1",
            Some(json!({ "assignee_id": bot })),
        )
        .await;
    assert_eq!(assigned.status, 200, "{}", assigned.body);
    assert!(blocks().await.is_empty());

    assert_eq!(api.mark(1, true).await.status, 200);
    let list = blocks().await;
    assert_eq!(list.len(), 1, "{list:?}");
    assert_eq!(list[0]["operation"], "move_card");
    assert_eq!(list[0]["gate"], "confirmation");
    assert_eq!(list[0]["owner"], "completion");
    assert_eq!(list[0]["lasting"], "permanent");
    assert_eq!(list[0]["about"]["kind"], "move");
    assert_eq!(list[0]["about"]["column_id"], api.column("completed").await);
    assert_eq!(list[0]["about"]["agent_id"], bot);
    // The agent asks too, through MCP.
    let asked = mcp(api, "get_blocks", json!({"issue": "TRK-1"})).await;
    assert_eq!(asked["structuredContent"]["blocks"], json!(list), "{asked}");
}
