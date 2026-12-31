//! Runs that continue an agent context, over HTTP, with the `fake_agent`
//! example (which keeps "sessions" as files in a folder): resume on the second
//! run, the stable folder, one run at a time per context, a failed resume that
//! starts fresh, what the first message says, approval of instructions, and a
//! kill of the real server during a run.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use aurora::runner::{RunnerConfig, RunnerOptions};
use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;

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

struct Reply {
    status: u16,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(self.body.trim())
            .unwrap_or_else(|_| panic!("not JSON: {} {}", self.status, self.body))
    }
}

struct Server {
    addr: std::net::SocketAddr,
    owner: String,
    db: PathBuf,
    data: PathBuf,
    sessions: tempfile::TempDir,
    _dir: tempfile::TempDir,
    stop: Option<oneshot::Sender<()>>,
    done: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
    engine: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

fn options() -> RunnerOptions {
    RunnerOptions {
        poll_every: Duration::from_millis(50),
        schedule_every: Duration::from_millis(100),
        ..RunnerOptions::default()
    }
}

impl Server {
    async fn boot() -> Server {
        Server::boot_with(options()).await
    }

    async fn boot_with(options: RunnerOptions) -> Server {
        Server::boot_as(options, false).await
    }

    /// `engine`: workflows act, as in the real server.
    async fn boot_as(options: RunnerOptions, engine: bool) -> Server {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.db");
        let store = Store::open(&db).unwrap();
        let owner = common::owner_key(&store).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let config = RunnerConfig::for_server(&store, addr, options);
        let data = config.data_dir.clone();
        let runner = aurora::Runner::start(store.clone(), config).await.unwrap();
        let engine = if engine {
            let settings = Default::default();
            let spawned = aurora::workflow_engine::spawn(store.clone(), runner.clone(), settings);
            Some(spawned.await.unwrap())
        } else {
            None
        };
        let (stop, stopped) = oneshot::channel::<()>();
        let done = tokio::spawn(aurora::serve_with(
            listener,
            store,
            async {
                let _ = stopped.await;
            },
            aurora::ShutdownHooks::new(),
            Some(runner),
        ));
        let server = Server {
            addr,
            owner,
            db,
            data,
            sessions: tempfile::tempdir().unwrap(),
            _dir: dir,
            stop: Some(stop),
            done: Some(done),
            engine,
        };
        server
            .owner(
                "POST",
                "/projects",
                Some(json!({"key": "AA", "name": "Project AA"})),
            )
            .await;
        server
            .owner(
                "POST",
                "/projects/AA/issue-types",
                Some(json!({"name": "Task"})),
            )
            .await;
        for n in 1..=4 {
            server
                .owner(
                    "POST",
                    "/projects/AA/issues",
                    Some(json!({"title": format!("Issue {n}")})),
                )
                .await;
        }
        server
    }

    async fn shutdown(&mut self) {
        if let Some(engine) = self.engine.take() {
            engine.abort();
            let _ = engine.await;
        }
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(done) = self.done.take() {
            tokio::time::timeout(Duration::from_secs(30), done)
                .await
                .expect("shutdown must not hang")
                .unwrap()
                .unwrap();
        }
    }

    async fn api(&self, method: &str, path: &str, key: &str, body: Option<Value>) -> Reply {
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let request = format!(
            "{method} /api/v1{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {key}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).await.unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        Reply {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            body: body.to_string(),
        }
    }

    async fn owner(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let reply = self.api(method, path, &self.owner, body).await;
        assert!(
            (200..300).contains(&reply.status),
            "{method} {path}: {} {}",
            reply.status,
            reply.body
        );
        serde_json::from_str(reply.body.trim()).unwrap_or(Value::Null)
    }

    /// A page, or a part of one, as the owner's browser asks for it.
    async fn page(&self, path: &str) -> String {
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {}\r\nX-Requested-With: aurora\r\n\r\n",
            self.owner
        );
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).await.unwrap();
        assert!(text.starts_with("HTTP/1.1 200"), "{path}: {text}");
        text
    }

    fn sessions(&self) -> String {
        self.sessions.path().display().to_string()
    }

    /// Registers the fake agent; `extra` follow the session store flags.
    /// Returns (agent id, its key).
    async fn agent(&self, name: &str, extra: &[&str], more: Value) -> (i64, String) {
        let mut args = vec![
            "--session-store".to_string(),
            self.sessions(),
            "--output-format".to_string(),
            "stream-json".to_string(),
        ];
        args.extend(extra.iter().map(|a| a.to_string()));
        let mut body = json!({
            "name": name,
            "command": fake_agent().display().to_string(),
            "args": args,
            "projects": ["AA"],
            "max_concurrent": 3,
            "create_key": true,
        });
        for (key, value) in more.as_object().cloned().unwrap_or_default() {
            body[key] = value;
        }
        let made = self.owner("POST", "/agents", Some(body)).await;
        (
            made["agent"]["id"].as_i64().unwrap(),
            made["key"].as_str().unwrap().to_string(),
        )
    }

    async fn context(&self, agent: i64, name: &str, instructions: Option<&str>) -> i64 {
        let mut body = json!({ "name": name });
        if let Some(text) = instructions {
            body["instructions"] = json!(text);
        }
        self.owner("POST", &format!("/agents/{agent}/contexts"), Some(body))
            .await["id"]
            .as_i64()
            .unwrap()
    }

    async fn get_context(&self, id: i64) -> Value {
        self.owner("GET", &format!("/contexts/{id}"), None).await
    }

    /// Starts a run on AA-`number`; `context` is optional. Returns the run.
    async fn start(&self, agent: i64, number: i64, context: Option<i64>) -> Value {
        let mut body = json!({ "issue": format!("AA-{number}") });
        if let Some(context) = context {
            body["context_id"] = json!(context);
        }
        self.owner("POST", &format!("/agents/{agent}/runs"), Some(body))
            .await
    }

    /// Starts a run and waits for it to succeed; returns the finished run.
    async fn run_through(&self, agent: i64, number: i64, context: Option<i64>) -> Value {
        let run = self.start(agent, number, context).await;
        self.wait_status(run["id"].as_i64().unwrap(), "succeeded")
            .await
    }

    async fn run(&self, id: i64) -> Value {
        self.owner("GET", &format!("/runs/{id}"), None).await
    }

    async fn wait_status(&self, id: i64, want: &str) -> Value {
        let started = Instant::now();
        loop {
            let run = self.run(id).await;
            if run["status"] == want {
                return run;
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "run {id} never became {want}: {run}"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    fn sql<T: aurora_store::rusqlite::types::FromSql>(&self, sql: &str) -> T {
        let conn = aurora_store::rusqlite::Connection::open(&self.db).unwrap();
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }
}

fn session_of(run: i64) -> String {
    format!("fake-session-{run}")
}

fn id_of(value: &Value) -> i64 {
    value["id"].as_i64().unwrap()
}

fn text<'a>(value: &'a Value, field: &str) -> &'a str {
    value[field].as_str().unwrap_or_default()
}

// ---- resume, the folder, the record ----

#[tokio::test]
async fn the_second_run_resumes_the_saved_session_in_the_stable_folder_of_its_context() {
    let mut server = Server::boot().await;
    let (agent, _) = server.agent("bot", &[], json!({})).await;
    let backend = server.context(agent, "backend", None).await;
    let frontend = server.context(agent, "frontend", None).await;

    let first = server.run_through(agent, 1, Some(backend)).await;
    let r1 = id_of(&first);
    assert_eq!(first["context_id"], backend, "the run records its context");
    assert_eq!(first["context_resumed"], false);
    assert!(
        !text(&first, "message").contains("Earlier work"),
        "{}",
        first["message"]
    );
    let saved = server.get_context(backend).await;
    assert_eq!(saved["session_ref"], session_of(r1).as_str());
    assert_eq!(saved["last_run_id"], r1);
    assert!(
        !text(&first, "output_tail").contains("--resume"),
        "a fresh start has no resume argument"
    );

    let second = server.run_through(agent, 1, Some(backend)).await;
    let r2 = id_of(&second);
    assert_eq!(second["context_resumed"], true);
    let tail = text(&second, "output_tail");
    assert!(
        tail.contains(&format!("--resume|{}", session_of(r1))),
        "{tail}"
    );
    let message = text(&second, "message");
    assert!(
        message.contains("Earlier work in this context exists") && message.contains("stale"),
        "{message}"
    );
    // The standing part went to the session once.
    assert!(text(&first, "message").contains("## How to work"));
    assert!(!message.contains("## How to work"), "{message}");
    let saved = server.get_context(backend).await;
    assert_eq!(saved["last_run_id"], r2);
    assert_eq!(saved["has_session"], true);

    // Each context has a folder of its own, under the data folder.
    let sep = std::path::MAIN_SEPARATOR;
    let other = server.run_through(agent, 1, Some(frontend)).await;
    let folder = |run: &Value, context: i64| {
        let tail = text(run, "output_tail");
        let wanted = format!("contexts{sep}{context}");
        tail.lines()
            .find(|line| line.starts_with("CWD: "))
            .map(|line| line.contains(&wanted))
            .unwrap_or(false)
    };
    assert!(folder(&first, backend), "{}", first["output_tail"]);
    assert!(folder(&second, backend));
    assert!(folder(&other, frontend));
    assert!(!folder(&other, backend), "never shared between contexts");
    assert!(
        server
            .data
            .join("contexts")
            .join(backend.to_string())
            .is_dir()
    );

    // A run without a chosen context is in the team's own thread on the card.
    let own = server.run_through(agent, 1, None).await;
    assert_eq!(own["context_resumed"], false, "{own}");
    assert_eq!(own["thread_first_run"], own["id"]);
    assert_eq!(own["context_name"], Value::Null);
    server.shutdown().await;
}

#[tokio::test]
async fn the_folder_is_a_setting_with_a_safe_default() {
    let mut server = Server::boot_with(RunnerOptions {
        context_folders: false,
        ..options()
    })
    .await;
    let (agent, _) = server.agent("bot", &[], json!({})).await;
    let context = server.context(agent, "backend", None).await;
    let run = server.run_through(agent, 1, Some(context)).await;
    let tail = text(&run, "output_tail");
    assert!(!tail.contains("contexts"), "{tail}");
    assert_eq!(
        server.get_context(context).await["session_ref"],
        session_of(id_of(&run)).as_str(),
        "the session is saved all the same"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn a_run_names_only_its_own_active_contexts() {
    let mut server = Server::boot().await;
    let (agent, _) = server.agent("bot", &[], json!({})).await;
    let (other, _) = server.agent("other", &[], json!({})).await;
    let theirs = server.context(other, "theirs", None).await;
    let mine = server.context(agent, "mine", None).await;
    let refused = server
        .api(
            "POST",
            &format!("/agents/{agent}/runs"),
            &server.owner,
            Some(json!({"issue": "AA-1", "context_id": theirs})),
        )
        .await;
    assert_eq!(refused.status, 422, "{}", refused.body);
    server
        .owner("POST", &format!("/contexts/{mine}/archive"), None)
        .await;
    let archived = server
        .api(
            "POST",
            &format!("/agents/{agent}/runs"),
            &server.owner,
            Some(json!({"issue": "AA-1", "context_id": mine})),
        )
        .await;
    assert_eq!(archived.status, 409, "{}", archived.body);
    assert_eq!(server.sql::<i64>("SELECT COUNT(*) FROM run"), 0);
    server.shutdown().await;
}

#[tokio::test]
async fn a_single_context_agent_uses_its_one_context_without_being_told() {
    let mut server = Server::boot().await;
    let (agent, _) = server
        .agent("coordinator", &[], json!({"context_mode": "single"}))
        .await;
    let first = server.run_through(agent, 1, None).await;
    let context = first["context_id"].as_i64().expect("a context was used");
    let second = server.run_through(agent, 1, None).await;
    assert_eq!(second["context_id"], context);
    assert_eq!(second["context_resumed"], true);
    let list = server
        .owner("GET", &format!("/agents/{agent}/contexts"), None)
        .await;
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["name"], "main");
    server.shutdown().await;
}

// ---- one run at a time per context ----

#[tokio::test]
async fn a_second_run_for_a_busy_context_waits_and_starts_when_the_first_ends() {
    let mut server = Server::boot().await;
    let (agent, _) = server.agent("bot", &["--sleep", "30"], json!({})).await;
    let context = server.context(agent, "backend", None).await;
    let first = server.start(agent, 1, Some(context)).await;
    let r1 = id_of(&first);
    server.wait_status(r1, "running").await;
    let second = server.start(agent, 2, Some(context)).await;
    let r2 = id_of(&second);
    assert_eq!(second["status"], "queued");
    assert_eq!(second["context_id"], context);
    // Another run of the same agent without that context goes at once.
    let free = server.start(agent, 3, None).await;
    server.wait_status(id_of(&free), "running").await;

    let queue = server.owner("GET", "/queue", None).await;
    let entries = queue["queued"].as_array().unwrap();
    assert_eq!(entries.len(), 1, "{queue}");
    assert_eq!(entries[0]["run_id"], r2);
    assert_eq!(entries[0]["waiting_on"], "context");
    assert_eq!(entries[0]["reason"], "context busy");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(server.run(r2).await["status"], "queued", "still waiting");

    server
        .owner("POST", &format!("/runs/{r1}/cancel"), None)
        .await;
    server.wait_status(r2, "running").await;
    assert_eq!(server.run(r2).await["context_id"], context);
    server.shutdown().await;
}

// ---- a resume that fails ----

#[tokio::test]
async fn a_failed_resume_starts_fresh_says_so_and_marks_the_context_restarted() {
    let mut server = Server::boot().await;
    let (agent, _) = server.agent("bot", &[], json!({})).await;
    let context = server.context(agent, "backend", None).await;
    let first = server.run_through(agent, 1, Some(context)).await;
    let r1 = id_of(&first);
    // The agent program lost the session.
    std::fs::remove_file(Path::new(&server.sessions()).join(session_of(r1))).unwrap();

    let second = server.run_through(agent, 1, Some(context)).await;
    let r2 = id_of(&second);
    assert_eq!(second["context_resumed"], false, "{second}");
    assert!(
        text(&second, "context_note").contains("fresh session"),
        "{second}"
    );
    assert!(
        !text(&second, "message").contains("Earlier work"),
        "the message matches a fresh session"
    );
    let tail = text(&second, "output_tail");
    assert!(tail.contains("No conversation found"), "{tail}");
    assert!(
        tail.contains(&session_of(r2)),
        "the fresh start reported its session"
    );
    let saved = server.get_context(context).await;
    assert_eq!(saved["restarts"], 1);
    assert_eq!(saved["session_ref"], session_of(r2).as_str());
    assert_eq!(saved["last_run_id"], r2);
    assert_eq!(
        server.sql::<i64>("SELECT COUNT(*) FROM event WHERE kind = 'agent_context.restarted'"),
        1
    );
    assert_eq!(
        server.sql::<i64>(
            "SELECT COUNT(*) FROM comment WHERE body LIKE '[Aurora] Run %' AND body LIKE '%fresh session%'"
        ),
        1,
        "one comment on the task"
    );
    // Once only: the next run resumes the new session.
    let third = server.run_through(agent, 1, Some(context)).await;
    assert_eq!(third["context_resumed"], true);
    assert_eq!(server.get_context(context).await["restarts"], 1);
    server.shutdown().await;

    let conn = aurora_store::rusqlite::Connection::open(&server.db).unwrap();
    let report = aurora_store::invariants::check(&conn);
    assert!(report.ok(), "{:#?}", report.failed());
}

// ---- what the first message says ----

#[tokio::test]
async fn instructions_are_sent_fresh_and_after_an_edit_and_an_agents_wait_for_a_person() {
    let mut server = Server::boot().await;
    let (agent, agent_key) = server
        .agent("bot", &[], json!({"manage_contexts": true}))
        .await;
    let context = server.context(agent, "backend", Some("Use tabs.")).await;
    let message = |run: &Value| text(run, "message").to_string();

    let first = server.run_through(agent, 1, Some(context)).await;
    assert!(message(&first).contains("Use tabs."), "{}", message(&first));
    let second = server.run_through(agent, 1, Some(context)).await;
    assert!(
        !message(&second).contains("Use tabs."),
        "not repeated for an unchanged resumed session"
    );
    assert!(message(&second).contains("Earlier work"));

    server
        .owner(
            "PATCH",
            &format!("/contexts/{context}"),
            Some(json!({"instructions": "Use spaces."})),
        )
        .await;
    let third = server.run_through(agent, 1, Some(context)).await;
    assert!(message(&third).contains("Use spaces."));
    assert!(message(&third).contains("Earlier work"), "still a resume");
    let fourth = server.run_through(agent, 1, Some(context)).await;
    assert!(!message(&fourth).contains("Use spaces."));

    // The agent rewrites its own instructions: they wait for a person.
    let edited = server
        .api(
            "PATCH",
            &format!("/contexts/{context}"),
            &agent_key,
            Some(json!({"instructions": "Agent wrote this."})),
        )
        .await;
    assert_eq!(edited.status, 200, "{}", edited.body);
    let version = edited.json()["instructions_version"].as_i64().unwrap();
    assert_eq!(edited.json()["instructions_approved"], false);
    let fifth = server.run_through(agent, 1, Some(context)).await;
    assert!(!message(&fifth).contains("Agent wrote this."));
    assert!(
        text(&fifth, "context_note").contains("approval"),
        "the run says they were skipped: {fifth}"
    );

    // An agent cannot approve, a person must name the version they read.
    let path = format!("/contexts/{context}/approve-instructions");
    let by_agent = server
        .api("POST", &path, &agent_key, Some(json!({"version": version})))
        .await;
    assert_eq!(by_agent.status, 403, "{}", by_agent.body);
    let stale = server
        .api(
            "POST",
            &path,
            &server.owner,
            Some(json!({"version": version - 1})),
        )
        .await;
    assert_eq!(stale.status, 409, "{}", stale.body);
    let approved = server
        .owner("POST", &path, Some(json!({"version": version})))
        .await;
    assert_eq!(approved["instructions_approved"], true);
    assert_eq!(
        server.sql::<i64>(
            "SELECT COUNT(*) FROM event WHERE kind = 'agent_context.instructions_approved'"
        ),
        1
    );
    let sixth = server.run_through(agent, 1, Some(context)).await;
    assert!(message(&sixth).contains("Agent wrote this."));
    assert!(sixth["context_note"].is_null(), "{sixth}");
    let seventh = server.run_through(agent, 1, Some(context)).await;
    assert!(!message(&seventh).contains("Agent wrote this."));
    server.shutdown().await;

    let conn = aurora_store::rusqlite::Connection::open(&server.db).unwrap();
    let report = aurora_store::invariants::check(&conn);
    assert!(report.ok(), "{:#?}", report.failed());
}

// ---- choosing the context ----

impl Server {
    /// The id of the registered agent's user.
    async fn user_of(&self, agent: i64) -> i64 {
        self.owner("GET", &format!("/agents/{agent}"), None).await["user_id"]
            .as_i64()
            .unwrap()
    }

    /// Waits for the one run of `AA-number` that is not in `seen` to succeed.
    async fn next_run_of(&self, number: i64, seen: &[i64]) -> Value {
        let started = Instant::now();
        loop {
            let runs = self
                .owner("GET", &format!("/runs?issue=AA-{number}"), None)
                .await;
            let fresh = runs
                .as_array()
                .unwrap()
                .iter()
                .find(|run| !seen.contains(&id_of(run)));
            if let Some(run) = fresh {
                return self.wait_status(id_of(run), "succeeded").await;
            }
            assert!(started.elapsed() < Duration::from_secs(30), "no run yet");
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }

    async fn assign(&self, number: i64, user: i64) {
        self.owner(
            "PATCH",
            &format!("/projects/AA/issues/{number}"),
            Some(json!({ "assignee_id": user })),
        )
        .await;
    }

    async fn label(&self, name: &str) -> i64 {
        self.owner("POST", "/projects/AA/labels", Some(json!({ "name": name })))
            .await["id"]
            .as_i64()
            .unwrap()
    }

    async fn issue_with_labels(&self, title: &str, labels: &[i64]) -> i64 {
        self.owner(
            "POST",
            "/projects/AA/issues",
            Some(json!({ "title": title, "labels": labels })),
        )
        .await["number"]
            .as_i64()
            .unwrap()
    }
}

#[tokio::test]
async fn assigned_runs_pick_their_context_by_rule_and_keep_the_instructions_behaviour() {
    let mut server = Server::boot().await;
    let (agent, _) = server.agent("bot", &[], json!({"on_assign": true})).await;
    let user = server.user_of(agent).await;
    let ui = server.label("ui").await;
    let styled = server.issue_with_labels("Styled", &[ui]).await;
    let plain = server.issue_with_labels("Plain", &[]).await;
    let general = server.context(agent, "General", Some("Be general.")).await;
    let rules = server
        .owner(
            "PUT",
            &format!("/agents/{agent}/context-rules"),
            Some(json!({
                "rules": [{"kind": "label", "value": "UI", "context": "Interface"}],
                "default_context": "general",
            })),
        )
        .await;
    assert_eq!(rules["rules"][0]["context"], "Interface");
    let read = server
        .owner("GET", &format!("/agents/{agent}/context-rules"), None)
        .await;
    assert_eq!(read, rules);

    // A label rule: the context did not exist, so the run made it, empty.
    server.assign(styled, user).await;
    let first = server.next_run_of(styled, &[]).await;
    assert_eq!(first["reason"], "assigned");
    assert_eq!(first["context_name"], "Interface");
    assert_eq!(
        text(&first, "context_reason"),
        "rule 1 (label \"UI\"); context created by the rule"
    );
    let interface = first["context_id"].as_i64().unwrap();
    let made = server.get_context(interface).await;
    assert_eq!(
        (
            made["created_by_rule"].clone(),
            made["instructions"].clone()
        ),
        (json!(true), json!(""))
    );
    assert!(
        text(&first, "message").contains("Interface"),
        "the message names the context"
    );

    // No rule matches: the default (matched without regard to case).
    server.assign(plain, user).await;
    let general_run = server.next_run_of(plain, &[]).await;
    assert_eq!(general_run["context_id"], general);
    assert_eq!(text(&general_run, "context_reason"), "default context");
    assert!(text(&general_run, "message").contains("Be general."));

    // The same rule path: not repeated for an unchanged resumed session, sent
    // again after an edit.
    let again = server.run_through(agent, plain, None).await;
    assert_eq!(again["context_id"], general);
    assert_eq!(again["context_resumed"], true);
    assert!(!text(&again, "message").contains("Be general."));
    server
        .owner(
            "PATCH",
            &format!("/contexts/{general}"),
            Some(json!({"instructions": "Be precise."})),
        )
        .await;
    let edited = server.run_through(agent, plain, None).await;
    assert!(text(&edited, "message").contains("Be precise."));

    // The run's own page of data shows the choice, and the run list too.
    let listed = server
        .owner("GET", &format!("/runs?issue=AA-{plain}"), None)
        .await;
    assert!(
        listed
            .as_array()
            .unwrap()
            .iter()
            .all(|run| run["context_name"] == "General")
    );

    // A person's choice wins over the rules, by id or by name (made if new).
    let by_name = server
        .owner(
            "POST",
            &format!("/agents/{agent}/runs"),
            Some(json!({"issue": format!("AA-{styled}"), "context_name": "Scratch"})),
        )
        .await;
    assert_eq!(by_name["context_name"], "Scratch");
    assert_eq!(
        text(&by_name, "context_reason"),
        "chosen by hand; context created"
    );
    server.wait_status(id_of(&by_name), "succeeded").await;
    let by_id = server
        .owner(
            "POST",
            &format!("/agents/{agent}/runs"),
            Some(json!({"issue": format!("AA-{styled}"), "context_id": general})),
        )
        .await;
    assert_eq!(by_id["context_id"], general);
    assert_eq!(text(&by_id, "context_reason"), "chosen by hand");
    server.wait_status(id_of(&by_id), "succeeded").await;
    let both = server
        .api(
            "POST",
            &format!("/agents/{agent}/runs"),
            &server.owner,
            Some(json!({"issue": "AA-1", "context_id": general, "context_name": "x"})),
        )
        .await;
    assert_eq!(both.status, 422, "{}", both.body);

    // A rule that names an archived context: a clear error, no process, one
    // comment on the task.
    server
        .owner("POST", &format!("/contexts/{interface}/archive"), None)
        .await;
    let comments_before = server.sql::<i64>("SELECT COUNT(*) FROM comment");
    let refused = server
        .owner(
            "POST",
            &format!("/agents/{agent}/runs"),
            Some(json!({"issue": format!("AA-{styled}")})),
        )
        .await;
    assert_eq!(refused["status"], "failed");
    assert!(refused["context_id"].is_null());
    assert!(text(&refused, "error").contains("archived"), "{refused}");
    assert_eq!(
        server.sql::<i64>("SELECT COUNT(*) FROM comment"),
        comments_before + 1
    );
    assert_eq!(
        server.sql::<i64>("SELECT COUNT(*) FROM run WHERE status = 'failed' AND pid IS NOT NULL"),
        0
    );
    server.shutdown().await;

    let conn = aurora_store::rusqlite::Connection::open(&server.db).unwrap();
    let report = aurora_store::invariants::check(&conn);
    assert!(report.ok(), "{:#?}", report.failed());
}

#[tokio::test]
async fn rules_are_written_by_people_or_by_an_agent_with_the_flag_for_itself_only() {
    let mut server = Server::boot().await;
    let (builder, builder_key) = server
        .agent("builder", &[], json!({"manage_contexts": true}))
        .await;
    let (plain, plain_key) = server.agent("plain", &[], json!({})).await;
    let rules = json!({"rules": [{"kind": "issue_type", "value": "Task", "context": "Core"}]});
    let path = |agent: i64| format!("/agents/{agent}/context-rules");

    let own = server
        .api("PUT", &path(builder), &builder_key, Some(rules.clone()))
        .await;
    assert_eq!(own.status, 200, "{}", own.body);
    let events =
        server.sql::<i64>("SELECT COUNT(*) FROM event WHERE kind = 'agent.context_rules_changed'");
    let repeat = server
        .api("PUT", &path(builder), &builder_key, Some(rules.clone()))
        .await;
    assert_eq!(repeat.status, 200);
    assert_eq!(
        server.sql::<i64>("SELECT COUNT(*) FROM event WHERE kind = 'agent.context_rules_changed'"),
        events,
        "writing the same rules logs nothing"
    );
    for refused in [
        server
            .api("PUT", &path(plain), &plain_key, Some(rules.clone()))
            .await,
        server
            .api("PUT", &path(plain), &builder_key, Some(rules.clone()))
            .await,
        server.api("GET", &path(builder), &plain_key, None).await,
    ] {
        assert_eq!(refused.status, 403, "{}", refused.body);
    }
    let bad = server
        .api(
            "PUT",
            &path(builder),
            &server.owner,
            Some(json!({"rules": [{"kind": "area", "value": "x", "context": "y"}]})),
        )
        .await;
    assert_eq!(bad.status, 422, "{}", bad.body);
    server.shutdown().await;
}

// ---- a crash ----

mod crash {
    use super::*;
    use common::harness::{Server, assert_checks_green, bootstrap, count, request};

    fn ok(addr: &str, key: &str, method: &str, path: &str, body: Option<Value>) -> Value {
        let reply = request(addr, key, method, path, body.as_ref(), None).expect("answered");
        assert!(
            reply.is_success(),
            "{method} {path}: {} {}",
            reply.status,
            reply.body
        );
        serde_json::from_str(reply.body.trim()).unwrap_or(Value::Null)
    }

    fn wait_for(what: &str, db: &Path, sql: &str, want: i64) {
        let started = Instant::now();
        loop {
            if count(db, sql) == want {
                return;
            }
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "{what}: `{sql}` never became {want} (is {})",
                count(db, sql)
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn text_of(db: &Path, sql: &str) -> String {
        let conn = aurora_store::rusqlite::Connection::open(db).unwrap();
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    #[test]
    fn killing_the_server_during_two_runs_of_one_team_leaves_both_threads_usable() {
        let dir = tempfile::tempdir().expect("temp dir");
        let sessions = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("aurora.db");
        let key = bootstrap(&db);
        let ready = Duration::from_secs(60);

        let mut first = Server::spawn(&db, None);
        first.wait_ready(ready).expect("the server starts");
        let a = first.addr.clone();
        let post = |addr: &str, path: &str, body: Value| {
            ok(addr, &key, "POST", &format!("/api/v1{path}"), Some(body))
        };
        post(&a, "/projects", json!({"key": "AA", "name": "A"}));
        post(&a, "/projects/AA/issue-types", json!({"name": "Task"}));
        for title in ["one", "two"] {
            post(&a, "/projects/AA/issues", json!({ "title": title }));
        }
        let made = post(
            &a,
            "/agents",
            json!({
                "name": "bot",
                "command": super::fake_agent().display().to_string(),
                "args": ["--session-store", sessions.path().display().to_string(),
                         "--sleep", "6"],
                "projects": ["AA"],
                "max_concurrent": 2,
            }),
        );
        let runs = format!("/agents/{}/runs", made["id"].as_i64().expect("an agent"));
        post(&a, &runs, json!({"issue": "AA-1"}));
        post(&a, &runs, json!({"issue": "AA-2"}));
        wait_for(
            "both running with a saved session",
            &db,
            "SELECT COUNT(*) FROM run r JOIN agent_context c ON c.id = r.context_id
             WHERE r.status = 'running' AND c.session_ref IS NOT NULL",
            2,
        );
        first.kill();
        drop(first);

        let mut second = Server::spawn(&db, None);
        second.wait_ready(ready).expect("the restart works");
        wait_for(
            "interrupted",
            &db,
            "SELECT COUNT(*) FROM run WHERE status = 'interrupted'",
            2,
        );
        assert_checks_green(&db, "after the restart");

        let b = second.addr.clone();
        post(&b, &runs, json!({"issue": "AA-1"}));
        post(&b, &runs, json!({"issue": "AA-2"}));
        wait_for(
            "both threads resumed and ended",
            &db,
            "SELECT COUNT(*) FROM run r WHERE r.id > 2 AND r.status = 'succeeded'
               AND r.context_resumed = 1
               AND r.context_id IN (SELECT context_id FROM run o
                                    WHERE o.issue_id = r.issue_id AND o.id <= 2)",
            2,
        );
        assert_eq!(
            count(
                &db,
                "SELECT COUNT(DISTINCT build_slot) FROM run WHERE id > 2"
            ),
            2,
            "the killed runs hold no folder, and the new ones do not share one"
        );
    }

    #[test]
    fn killing_the_server_during_a_run_keeps_the_saved_session_and_never_restarts_the_run() {
        let dir = tempfile::tempdir().expect("temp dir");
        let sessions = tempfile::tempdir().expect("temp dir");
        let db = dir.path().join("aurora.db");
        let key = bootstrap(&db);
        let ready = Duration::from_secs(60);

        let mut first = Server::spawn(&db, None);
        first.wait_ready(ready).expect("the server starts");
        let a = first.addr.clone();
        ok(
            &a,
            &key,
            "POST",
            "/api/v1/projects",
            Some(json!({"key": "AA", "name": "A"})),
        );
        ok(
            &a,
            &key,
            "POST",
            "/api/v1/projects/AA/issue-types",
            Some(json!({"name": "Task"})),
        );
        ok(
            &a,
            &key,
            "POST",
            "/api/v1/projects/AA/issues",
            Some(json!({"title": "Crash me"})),
        );
        let made = ok(
            &a,
            &key,
            "POST",
            "/api/v1/agents",
            Some(json!({
                "name": "bot",
                "command": super::fake_agent().display().to_string(),
                "args": ["--session-store", sessions.path().display().to_string(),
                         "--sleep", "6"],
                "projects": ["AA"],
            })),
        );
        let agent = made["id"].as_i64().expect("an agent");
        let context = ok(
            &a,
            &key,
            "POST",
            &format!("/api/v1/agents/{agent}/contexts"),
            Some(json!({"name": "backend"})),
        )["id"]
            .as_i64()
            .expect("a context");
        ok(
            &a,
            &key,
            "POST",
            &format!("/api/v1/agents/{agent}/runs"),
            Some(json!({"issue": "AA-1", "context_id": context})),
        );

        // The session is on the context while the run is still going.
        wait_for(
            "saved while running",
            &db,
            "SELECT COUNT(*) FROM agent_context WHERE session_ref IS NOT NULL",
            1,
        );
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM run WHERE status = 'running'"),
            1
        );
        let saved = text_of(&db, "SELECT session_ref FROM agent_context");
        first.kill();
        drop(first);

        let mut second = Server::spawn(&db, None);
        second.wait_ready(ready).expect("the restart works");
        wait_for(
            "interrupted",
            &db,
            "SELECT COUNT(*) FROM run WHERE status = 'interrupted'",
            1,
        );
        std::thread::sleep(Duration::from_millis(1500));
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM run"),
            1,
            "nothing restarted it"
        );
        assert_eq!(
            text_of(&db, "SELECT session_ref FROM agent_context"),
            saved,
            "the context kept its session"
        );
        assert_checks_green(&db, "after the restart");

        // The next run a person starts resumes it.
        let b = second.addr.clone();
        ok(
            &b,
            &key,
            "POST",
            &format!("/api/v1/agents/{agent}/runs"),
            Some(json!({"issue": "AA-1", "context_id": context})),
        );
        wait_for(
            "the next run resumed",
            &db,
            "SELECT COUNT(*) FROM run WHERE id = 2 AND context_resumed = 1",
            1,
        );
        wait_for(
            "the next run ended",
            &db,
            "SELECT COUNT(*) FROM run WHERE id = 2 AND status = 'succeeded'",
            1,
        );
    }
}

// ---- a review ----

#[tokio::test]
async fn a_review_after_a_build_has_its_own_session_and_sent_back_resumes_the_builds() {
    let mut server = Server::boot_as(options(), true).await;
    let (agent, _) = server.agent("bot", &[], json!({})).await;
    let context = server.context(agent, "backend", None).await;
    let columns = server.owner("GET", "/projects/AA/columns", None).await;
    let column = |state: &str| {
        columns
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["state_type"] == state)
            .map(id_of)
            .unwrap()
    };
    let block = |key: &str, state: &str, message: &str| {
        json!({"key": key, "on": "issue.moved", "settle_seconds": 0,
               "condition": {"field": "to_state_type", "op": "eq", "value": state},
               "action": {"kind": "start_agent", "agent": "bot", "context": "backend",
                          "message": message}})
    };
    server
        .owner(
            "POST",
            "/projects/AA/workflows",
            Some(json!({"definition": {
                "name": "loop",
                "budget": {"max_runs_per_day": 10},
                "links": [
                    block("build", "unstarted", "Build it."),
                    block("review", "started", "Review it."),
                ],
            }})),
        )
        .await;
    // Out of the column the build is started from, before anything listens.
    server
        .owner(
            "POST",
            "/projects/AA/issues/1/move",
            Some(json!({"column_id": column("completed")})),
        )
        .await;
    server
        .owner("POST", "/projects/AA/workflows/loop/enable", None)
        .await;

    let mut runs = Vec::new();
    for (n, state) in ["unstarted", "started", "unstarted"].iter().enumerate() {
        server
            .owner(
                "POST",
                "/projects/AA/issues/1/move",
                Some(json!({"column_id": column(state)})),
            )
            .await;
        let started = Instant::now();
        while server.sql::<i64>("SELECT COUNT(*) FROM run WHERE status = 'succeeded'") <= n as i64 {
            assert!(started.elapsed() < Duration::from_secs(30), "run {n}");
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        runs.push(
            server
                .run(server.sql::<i64>("SELECT MAX(id) FROM run"))
                .await,
        );
        if n == 1 {
            assert_eq!(
                server.get_context(context).await["session_ref"],
                session_of(id_of(&runs[0])).as_str(),
                "the review's session is not saved"
            );
        }
    }
    let build = session_of(id_of(&runs[0]));
    let review = &runs[1];
    assert_eq!(review["context_resumed"], false, "{review}");
    let tail = text(review, "output_tail");
    assert!(!tail.contains("--resume"), "{tail}");
    assert!(tail.contains(&session_of(id_of(review))), "{tail}");
    assert_eq!(runs[2]["context_resumed"], true);
    let tail = text(&runs[2], "output_tail");
    assert!(tail.contains(&format!("--resume|{build}")), "{tail}");
    server.shutdown().await;
}

// ---- agent teams ----

#[tokio::test]
async fn a_run_takes_its_area_from_the_team_and_a_new_engine_gets_the_handoffs() {
    let mut server = Server::boot().await;
    let (agent, key) = server.agent("ui", &[], json!({"on_assign": true})).await;
    let team = server.user_of(agent).await;
    let area = |name: &str, paths: &str| json!({"name": name, "instructions": format!("Rules of {name}."), "paths": [paths]});
    let ui = id_of(
        &server
            .owner("POST", "/projects/AA/contexts", Some(area("UI", "web")))
            .await,
    );
    let storage = id_of(
        &server
            .owner("POST", "/projects/AA/contexts", Some(area("Storage", "db")))
            .await,
    );
    // The team owns the area without an agent link to it.
    aurora_store::rusqlite::Connection::open(&server.db)
        .unwrap()
        .execute(
            "UPDATE project_context SET team_user_id = ?1 WHERE id = ?2",
            [team, ui],
        )
        .unwrap();

    server.assign(1, team).await;
    let first = server.next_run_of(1, &[]).await;
    assert_eq!(first["project_context_id"], ui, "{first}");
    assert!(text(&first, "message").contains("Rules of UI."), "{first}");

    server
        .api(
            "POST",
            "/projects/AA/issues/1/comments",
            &key,
            Some(json!({"body": "Handoff: the button is half done."})),
        )
        .await;
    server
        .owner(
            "PATCH",
            &format!("/agents/{agent}"),
            Some(json!({"model": "newer"})),
        )
        .await;
    let card = server.owner("GET", "/projects/AA/issues/1", None).await;
    let second = server.run_through(agent, 1, None).await;
    assert_eq!(second["context_resumed"], false, "{second}");
    assert!(
        text(&second, "context_note").contains("engine changed"),
        "{second}"
    );
    let message = text(&second, "message");
    assert!(message.contains("## Handoffs on this card"), "{message}");
    assert!(message.contains("the button is half done"), "{message}");
    let after = server.owner("GET", "/projects/AA/issues/1", None).await;
    assert_eq!(after["context_id"], card["context_id"]);
    assert_eq!(after["assignee_id"], card["assignee_id"]);

    // A card of another area: the team still works from its own.
    server
        .owner(
            "PATCH",
            "/projects/AA/issues/2",
            Some(json!({"context_id": storage})),
        )
        .await;
    let third = server.run_through(agent, 2, None).await;
    assert_eq!(third["project_context_id"], ui, "{third}");
    let message = text(&third, "message");
    // Another card is another thread, told the area from the start.
    assert_eq!(third["context_resumed"], false, "{third}");
    assert!(message.contains("Rules of UI."), "{message}");
    assert!(
        message.contains("belongs to the context \"UI\""),
        "{message}"
    );
    assert!(!message.contains("Rules of Storage."), "{message}");
    assert!(!message.contains("- UI (context_id"), "{message}");
    assert_eq!(
        server.sql::<String>(&format!(
            "SELECT write_limit FROM run WHERE id = {}",
            id_of(&third)
        )),
        r#"{"paths":["web"],"shared":[]}"#
    );
    server.shutdown().await;
}

// ---- runs of one team at once ----

#[tokio::test]
async fn a_team_runs_as_many_cards_at_once_as_its_limit_each_in_its_own_build_folder() {
    let mut server = Server::boot().await;
    let gates = tempfile::tempdir().unwrap();
    let gate = gates.path().join("go").display().to_string();
    let (agent, _) = server
        .agent("bot", &["--wait-file", &gate], json!({"max_concurrent": 2}))
        .await;

    let first = id_of(&server.start(agent, 1, None).await);
    let second = id_of(&server.start(agent, 2, None).await);
    let one = server.wait_status(first, "running").await;
    let two = server.wait_status(second, "running").await;
    assert_ne!(one["context_id"], two["context_id"]);
    let folders: Vec<PathBuf> = {
        let conn = aurora_store::rusqlite::Connection::open(&server.db).unwrap();
        [(&one, 0), (&two, 1)]
            .iter()
            .map(|(run, slot)| {
                let context = run["context_id"].as_i64().unwrap();
                let key = aurora_store::threads::build_key(&conn, context).unwrap();
                assert_eq!(
                    aurora_store::threads::build_slot(&conn, id_of(run)).unwrap(),
                    *slot
                );
                aurora_exec::build::slot_folder(&server.data, key, "AA", *slot)
            })
            .collect()
    };
    assert_ne!(folders[0], folders[1]);
    assert_eq!(
        folders[0].parent(),
        folders[1].parent(),
        "one team's folder"
    );
    std::fs::write(&gate, "").unwrap();
    server.wait_status(first, "succeeded").await;
    server.wait_status(second, "succeeded").await;
    for folder in &folders {
        assert!(folder.is_dir(), "{}", folder.display());
    }

    std::fs::remove_file(&gate).unwrap();
    server
        .owner(
            "PATCH",
            &format!("/agents/{agent}"),
            Some(json!({"max_concurrent": 1})),
        )
        .await;
    let third = id_of(&server.start(agent, 3, None).await);
    let fourth = id_of(&server.start(agent, 4, None).await);
    server.wait_status(third, "running").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(server.run(fourth).await["status"], "queued");
    std::fs::write(&gate, "").unwrap();
    server.wait_status(third, "succeeded").await;
    server.wait_status(fourth, "succeeded").await;
    assert_eq!(
        server.sql::<i64>("SELECT MAX(build_slot) FROM run WHERE id > 2"),
        0,
        "one at a time uses the first folder"
    );
    server.shutdown().await;
}

// ---- a thread per card and team ----

#[tokio::test]
async fn every_team_on_a_card_keeps_a_thread_of_its_own() {
    let mut server = Server::boot_as(options(), true).await;
    server.agent("bot", &[], json!({})).await;
    server.agent("checker", &[], json!({})).await;
    let columns = server.owner("GET", "/projects/AA/columns", None).await;
    let column = |state: &str| {
        columns
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["state_type"] == state)
            .map(id_of)
            .unwrap()
    };
    let block = |key: &str, state: &str, agent: &str, message: &str| {
        json!({"key": key, "on": "issue.moved", "settle_seconds": 0,
               "condition": {"field": "to_state_type", "op": "eq", "value": state},
               "action": {"kind": "start_agent", "agent": agent, "message": message}})
    };
    server
        .owner(
            "POST",
            "/projects/AA/workflows",
            Some(json!({"definition": {
                "name": "loop",
                "budget": {"max_runs_per_day": 10},
                "links": [
                    block("build", "unstarted", "bot", "Build it."),
                    block("review", "started", "checker", "Review it."),
                ],
            }})),
        )
        .await;
    server
        .owner(
            "POST",
            "/projects/AA/issues/1/move",
            Some(json!({"column_id": column("completed")})),
        )
        .await;
    server
        .owner("POST", "/projects/AA/workflows/loop/enable", None)
        .await;

    let mut runs = Vec::new();
    for (n, state) in ["unstarted", "started", "unstarted", "started"]
        .iter()
        .enumerate()
    {
        server
            .owner(
                "POST",
                "/projects/AA/issues/1/move",
                Some(json!({"column_id": column(state)})),
            )
            .await;
        let started = Instant::now();
        while server.sql::<i64>("SELECT COUNT(*) FROM run WHERE status = 'succeeded'") <= n as i64 {
            assert!(started.elapsed() < Duration::from_secs(30), "run {n}");
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        runs.push(
            server
                .run(server.sql::<i64>("SELECT MAX(id) FROM run"))
                .await,
        );
    }
    let (build, review, rework, again) = (&runs[0], &runs[1], &runs[2], &runs[3]);
    assert_ne!(build["context_id"], review["context_id"], "{review}");
    assert_eq!(review["context_resumed"], false, "{review}");
    assert_eq!(review["thread_first_run"], review["id"]);
    for (later, first) in [(rework, build), (again, review)] {
        assert_eq!(later["context_id"], first["context_id"], "{later}");
        assert_eq!(later["context_resumed"], true, "{later}");
        assert_eq!(later["thread_first_run"], first["id"]);
        assert_eq!(later["context_name"], Value::Null, "{later}");
        let tail = text(later, "output_tail");
        assert!(
            tail.contains(&format!("--resume|{}", session_of(id_of(first)))),
            "{tail}"
        );
    }

    // Another card is another thread.
    let other = server.run_through(1, 2, None).await;
    assert_eq!(other["context_resumed"], false, "{other}");
    assert_ne!(other["context_id"], build["context_id"]);

    // A thread that cannot be resumed is replaced, and the run says so.
    std::fs::remove_file(server.sessions.path().join(session_of(id_of(build)))).unwrap();
    server
        .owner(
            "POST",
            "/projects/AA/issues/1/move",
            Some(json!({"column_id": column("completed")})),
        )
        .await;
    server
        .owner("POST", "/projects/AA/workflows/loop/disable", None)
        .await;
    let lost = server.run_through(1, 1, None).await;
    assert_eq!(lost["context_resumed"], false, "{lost}");
    assert!(
        text(&lost, "context_note").contains("resuming the saved session failed"),
        "{lost}"
    );
    server
        .owner("PATCH", "/agents/1", Some(json!({"model": "newer"})))
        .await;
    let changed = server.run_through(1, 1, None).await;
    assert_eq!(changed["context_resumed"], false, "{changed}");
    assert_ne!(changed["context_id"], build["context_id"]);
    assert!(
        text(&changed, "context_note").contains("engine changed"),
        "{changed}"
    );
    server.shutdown().await;
}

// ---- questions ----

#[tokio::test]
async fn a_team_that_worked_on_a_card_answers_a_question_from_its_thread() {
    let mut server = Server::boot_as(options(), true).await;
    let said =
        |text: &str| json!({"type": "result", "subtype": "success", "result": text}).to_string();
    let (bot, checker) = (said("the builder's reason"), said("the reviewer's reason"));
    server.agent("bot", &["--say", &bot], json!({})).await;
    server
        .agent("checker", &["--say", &checker], json!({}))
        .await;
    let columns = server.owner("GET", "/projects/AA/columns", None).await;
    let column = |state: &str| {
        columns
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["state_type"] == state)
            .map(id_of)
            .unwrap()
    };
    let block = |key: &str, state: &str, agent: &str, message: &str| {
        json!({"key": key, "on": "issue.moved", "settle_seconds": 0,
               "condition": {"field": "to_state_type", "op": "eq", "value": state},
               "action": {"kind": "start_agent", "agent": agent, "message": message}})
    };
    server
        .owner(
            "POST",
            "/projects/AA/workflows",
            Some(json!({"definition": {
                "name": "loop",
                "budget": {"max_runs_per_day": 10},
                "links": [
                    block("build", "unstarted", "bot", "Build it."),
                    block("review", "started", "checker", "Review it."),
                    {"key": "note", "on": "run.finished", "settle_seconds": 0,
                     "action": {"kind": "comment", "text": "a run ended"}},
                ],
            }})),
        )
        .await;
    server
        .owner(
            "POST",
            "/projects/AA/issues/1/move",
            Some(json!({"column_id": column("completed")})),
        )
        .await;
    server
        .owner("POST", "/projects/AA/workflows/loop/enable", None)
        .await;
    let wait = async |sql: &str, want: i64| {
        let started = Instant::now();
        while server.sql::<i64>(sql) < want {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "never {want}: {sql}"
            );
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    };
    let succeeded = "SELECT COUNT(*) FROM run WHERE status = 'succeeded'";
    let noted = "SELECT COUNT(*) FROM comment WHERE body = 'a run ended'";
    for (n, state) in (1..).zip(["unstarted", "started"]) {
        server
            .owner(
                "POST",
                "/projects/AA/issues/1/move",
                Some(json!({"column_id": column(state)})),
            )
            .await;
        wait(succeeded, n).await;
        wait(noted, n).await;
    }
    let build: i64 = server.sql("SELECT MIN(id) FROM run");
    let review: i64 = server.sql("SELECT MAX(id) FROM run");
    let card = server.owner("GET", "/projects/AA/issues/1", None).await;

    let asked = server
        .owner(
            "POST",
            "/projects/AA/issues/1/comments",
            Some(json!({"body": "@bot @checker why is it so?"})),
        )
        .await;
    wait(succeeded, 4).await;
    let answer = |agent: &str| {
        format!(
            "SELECT c.body FROM comment c JOIN user u ON u.id = c.author_id
             WHERE u.name = '{agent}' AND c.parent_id = {} ORDER BY c.id DESC",
            id_of(&asked)
        )
    };
    assert_eq!(server.sql::<String>(&answer("bot")), "the builder's reason");
    assert_eq!(
        server.sql::<String>(&answer("checker")),
        "the reviewer's reason"
    );
    for (name, first) in [("bot", build), ("checker", review)] {
        let id: i64 = server.sql(&format!(
            "SELECT r.id FROM run r JOIN agent a ON a.id = r.agent_id
             JOIN user u ON u.id = a.user_id
             WHERE u.name = '{name}' AND r.question_id IS NOT NULL"
        ));
        let run = server.run(id).await;
        assert_eq!(run["thread_first_run"], first, "{run}");
        let tail = text(&run, "output_tail");
        assert!(
            tail.contains(&format!("--resume|{}", session_of(first))),
            "{tail}"
        );
        assert!(tail.contains("--disallowedTools|Edit|Write"), "{tail}");
        assert!(
            text(&run, "message").contains("why is it so?"),
            "{}",
            run["message"]
        );
    }

    // A reply to what a team wrote asks that team, without a mention.
    server
        .owner(
            "POST",
            "/projects/AA/issues/1/comments",
            Some(json!({"body": "and why is that?", "parent": id_of(&asked)})),
        )
        .await;
    wait(succeeded, 5).await;

    // Nothing but the answers: no action of the workflow, no card change.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(server.sql::<i64>("SELECT COUNT(*) FROM run"), 5);
    assert_eq!(server.sql::<i64>(noted), 2);
    let after = server.owner("GET", "/projects/AA/issues/1", None).await;
    for field in ["column_id", "assignee_id", "title", "description"] {
        assert_eq!(after[field], card[field], "{field}");
    }
    assert_eq!(server.sql::<i64>("SELECT COUNT(*) FROM change_revision"), 0);
    server.shutdown().await;
}

#[tokio::test]
async fn a_workflow_summons_a_team_that_only_answers_and_proposes() {
    let mut server = Server::boot_as(options(), true).await;
    let said = "Looks sound.\nPROPOSE: Cover it | No test does. | A test fails without it.";
    let said = json!({"type": "result", "subtype": "success", "result": said}).to_string();
    server.agent("checker", &["--say", &said], json!({})).await;
    server
        .owner(
            "POST",
            "/projects/AA/workflows",
            Some(json!({"definition": {
                "name": "advice",
                "budget": {"max_runs_per_day": 10},
                "links": [{"key": "ask", "on": "issue.updated", "settle_seconds": 0,
                           "condition": {"field": "actor_id", "op": "eq", "value": 1},
                           "action": {"kind": "ask_team", "agent": "checker",
                                      "question": "Is this sound?"}}],
            }})),
        )
        .await;
    server
        .owner("POST", "/projects/AA/workflows/advice/enable", None)
        .await;
    let card = server
        .owner(
            "PATCH",
            "/projects/AA/issues/1",
            Some(json!({"title": "renamed"})),
        )
        .await;

    let answers = "SELECT COUNT(*) FROM comment WHERE parent_id IS NOT NULL";
    let started = Instant::now();
    while server.sql::<i64>(answers) < 1 {
        assert!(started.elapsed() < Duration::from_secs(30), "no answer");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;

    let answer: String = server.sql("SELECT body FROM comment WHERE parent_id IS NOT NULL");
    assert!(
        answer.starts_with("Looks sound.")
            && !answer.contains("Summoned for advice")
            && answer.contains("Not proposed, checker has no right to create tasks: Cover it")
            && answer.contains("[Give the team the right](/settings/teams?team="),
        "{answer}"
    );
    // The mark is read from the run the comment was written by.
    let marked: i64 = server.sql("SELECT answer_run_id FROM comment WHERE parent_id IS NOT NULL");
    assert_eq!(marked, server.sql::<i64>("SELECT MIN(id) FROM run"));
    assert_eq!(server.sql::<i64>("SELECT COUNT(*) FROM issue"), 4);
    let run = server.run(server.sql("SELECT MIN(id) FROM run")).await;
    let message = text(&run, "message");
    assert!(
        message.contains("A workflow summoned your team") && message.contains("Is this sound?"),
        "{message}"
    );
    assert_eq!(server.sql::<i64>("SELECT COUNT(*) FROM run"), 1);
    assert_eq!(server.sql::<i64>("SELECT COUNT(*) FROM comment"), 2);
    let after = server.owner("GET", "/projects/AA/issues/1", None).await;
    for field in ["column_id", "assignee_id", "title", "description"] {
        assert_eq!(after[field], card[field], "{field}");
    }
    server.shutdown().await;
}

#[tokio::test]
async fn a_team_that_did_not_work_on_a_card_is_summoned_and_only_proposes() {
    let mut server = Server::boot_as(options(), true).await;
    let said = "Looks sound.\n- PROPOSE: Add a dark theme | The card ships light only. | \
                Done when: the pages follow the system theme.\n- PROPOSE: Tidy up | It is messy.";
    let said = json!({"type": "result", "subtype": "success", "result": said}).to_string();
    let (checker, _) = server.agent("checker", &["--say", &said], json!({})).await;
    server
        .owner(
            "PATCH",
            &format!("/agents/{checker}"),
            Some(json!({"creates_tasks": true})),
        )
        .await;
    server
        .owner(
            "POST",
            "/projects/AA/workflows",
            Some(json!({"definition": {
                "name": "loop",
                "budget": {"max_runs_per_day": 10},
                "links": [{"key": "new", "on": "issue.created", "settle_seconds": 0,
                           "action": {"kind": "comment", "text": "a card was made"}}],
            }})),
        )
        .await;
    server
        .owner("POST", "/projects/AA/workflows/loop/enable", None)
        .await;
    let card = server.owner("GET", "/projects/AA/issues/1", None).await;
    let cards = "SELECT COUNT(*) FROM issue";
    let before: i64 = server.sql(cards);

    // Asked twice: the second time without a mention, and nothing is proposed
    // a second time.
    let asked = server
        .owner(
            "POST",
            "/projects/AA/issues/1/comments",
            Some(json!({"body": "@checker what do you think?"})),
        )
        .await;
    for (runs, body) in [(1, None), (2, Some("anything else?"))] {
        if let Some(body) = body {
            server
                .owner(
                    "POST",
                    "/projects/AA/issues/1/comments",
                    Some(json!({"body": body, "parent": id_of(&asked)})),
                )
                .await;
        }
        let answers = format!(
            "SELECT COUNT(*) FROM comment c JOIN user u ON u.id = c.author_id
             WHERE u.name = 'checker' AND c.parent_id = {}",
            id_of(&asked)
        );
        let started = Instant::now();
        while server.sql::<i64>(&answers) < runs {
            assert!(started.elapsed() < Duration::from_secs(30), "no answer");
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }
    tokio::time::sleep(Duration::from_millis(500)).await;

    let answer: String = server.sql("SELECT body FROM comment ORDER BY id LIMIT 1 OFFSET 1");
    assert!(answer.starts_with("Looks sound."), "{answer}");
    let made: i64 = server.sql("SELECT MAX(number) FROM issue");
    assert!(
        answer.contains(&format!(
            "Proposed task AA-{made} (checker): Add a dark theme"
        )),
        "{answer}"
    );
    let run = server.run(server.sql("SELECT MIN(id) FROM run")).await;
    let message = text(&run, "message");
    assert!(message.contains("did not work on this card"), "{message}");
    assert!(message.contains("## The change"), "{message}");

    assert_eq!(server.sql::<i64>(cards), before + 1);
    let proposed = server
        .owner("GET", &format!("/projects/AA/issues/{made}"), None)
        .await;
    assert_eq!(proposed["team"]["name"], "checker", "{proposed}");
    let description = text(&proposed, "description");
    assert!(
        description.contains("Proposed from AA-1 by checker")
            && description.contains("Done when: the pages follow the system theme."),
        "{proposed}"
    );
    assert_eq!(
        proposed["links"]["blocked_by"][0]["number"], 1,
        "{proposed}"
    );
    assert!(
        answer.contains("Not proposed") && answer.contains("Tidy up"),
        "{answer}"
    );
    let after = server.owner("GET", "/projects/AA/issues/1", None).await;
    for field in ["column_id", "assignee_id", "title", "description"] {
        assert_eq!(after[field], card[field], "{field}");
    }
    assert_eq!(server.sql::<i64>("SELECT COUNT(*) FROM run"), 2);
    let workflow_spoke = "SELECT COUNT(*) FROM comment WHERE body = 'a card was made'";
    assert_eq!(server.sql::<i64>(workflow_spoke), 0);
    server.shutdown().await;
}

// ---- chats ----

/// What the approve button in the chat's page fragment was shown with.
async fn shown_plan(server: &Server, chat: i64) -> Option<String> {
    let body = server.page(&format!("/p/AA/1/chats/{chat}")).await;
    let (_, after) = body.split_once("data-action=\"approve-plan\" data-shown=\"")?;
    after.split('"').next().map(str::to_string)
}

#[tokio::test]
async fn the_approve_button_says_what_blocks_the_start_and_fixes_it_there() {
    let mut server = Server::boot().await;
    let column = server
        .owner(
            "POST",
            "/projects/AA/columns",
            Some(json!({"name": "Idea", "state_type": "idea"})),
        )
        .await;
    server
        .owner(
            "POST",
            "/projects/AA/issues/1/move",
            Some(json!({"column_id": id_of(&column)})),
        )
        .await;
    server
        .owner(
            "POST",
            "/projects/AA/columns",
            Some(json!({"name": "Later", "state_type": "backlog"})),
        )
        .await;
    let (bot, _) = server.agent("bot", &[], json!({})).await;
    let user = server.owner("GET", &format!("/agents/{bot}"), None).await["user_id"]
        .as_i64()
        .unwrap();
    let task = server
        .owner(
            "POST",
            "/projects/AA/issues",
            Some(json!({"title": "Part", "parent": 1, "assignee_id": user})),
        )
        .await;
    let task = task["number"].as_i64().unwrap();

    // The team of a card under an idea: said at the field.
    let part = server.page(&format!("/p/AA/{task}")).await;
    assert!(part.contains("A team starts nothing here yet."), "{part}");

    server
        .owner(
            "PUT",
            "/projects/AA/coordinator",
            Some(json!({"state": "paused"})),
        )
        .await;
    let card = server.page("/p/AA/1").await;
    for said in [
        "Approve and resume",
        "Integration is off",
        "Nothing can review the work",
    ] {
        assert!(card.contains(said), "{said}: {card}");
    }

    // A tool that is not on this computer, and one picked for the team.
    server
        .owner(
            "PATCH",
            &format!("/agents/{bot}"),
            Some(json!({"command": "aurora-no-such-program"})),
        )
        .await;
    let card = server.page("/p/AA/1").await;
    assert!(card.contains("bot has no AI tool it can run"), "{card}");
    let (_, key) = server.agent("other", &[], json!({})).await;
    let choice = Some(json!({"choice": "server/claude/sonnet"}));
    let refused = server
        .api("POST", &format!("/agents/{bot}/tool"), &key, choice)
        .await;
    assert_eq!(refused.status, 403, "{}", refused.body);

    let (_, after) = card
        .split_once("data-action=\"approve-plan\" data-shown=\"")
        .unwrap();
    let shown = after.split('"').next().unwrap();
    let approve = "/projects/AA/issues/1/approve";
    server
        .owner(
            "POST",
            approve,
            Some(json!({"plan": shown, "resume": true})),
        )
        .await;
    assert_eq!(
        server.sql::<String>("SELECT state FROM coordinator"),
        "off",
        "approving lifted the pause and switched nothing on"
    );
    let card = server.page("/p/AA/1").await;
    assert!(!card.contains("data-blocker"), "{card}");
    server.shutdown().await;
}

#[tokio::test]
async fn the_planner_asks_and_only_a_person_approves_the_plan_that_was_shown() {
    let mut server = Server::boot().await;
    let calls = tempfile::tempdir().unwrap();
    let file = calls.path().join("AA-1.json");
    let new = |title: &str| {
        json!({"tool": "create_issue",
               "arguments": {"project": "AA", "title": title, "parent": 1}})
    };
    let ask = || json!({"tool": "request_approval", "arguments": {}});
    let column = server
        .owner(
            "POST",
            "/projects/AA/columns",
            Some(json!({"name": "Idea", "state_type": "idea"})),
        )
        .await;
    server
        .owner(
            "POST",
            "/projects/AA/issues/1/move",
            Some(json!({"column_id": id_of(&column)})),
        )
        .await;
    server
        .owner(
            "POST",
            "/projects/AA/columns",
            Some(json!({"name": "Later", "state_type": "backlog"})),
        )
        .await;
    // The first chat makes the planner, which then runs the stand-in.
    let chat = server
        .owner(
            "POST",
            "/projects/AA/issues/2/chats",
            Some(json!({"agent": 0})),
        )
        .await;
    let planner = chat["agent_id"].as_i64().unwrap();
    let folder = calls.path().display().to_string();
    server
        .owner(
            "PATCH",
            &format!("/agents/{planner}"),
            Some(json!({"command": fake_agent().display().to_string(),
                        "args": ["--session-store", server.sessions(), "--calls", folder]})),
        )
        .await;
    std::fs::write(&file, json!([new("First part"), ask()]).to_string()).unwrap();
    let chat = id_of(
        &server
            .owner(
                "POST",
                "/projects/AA/issues/1/chats",
                Some(json!({"agent": planner})),
            )
            .await,
    );
    let turn = async |chat: i64| {
        let detail = server.owner("GET", &format!("/chats/{chat}"), None).await;
        let run = detail["turn"]["run_id"].as_i64().unwrap();
        server.wait_status(run, "succeeded").await
    };
    let first = turn(chat).await;
    assert!(
        text(&first, "message").contains("request_approval"),
        "{first}"
    );
    let detail = server.owner("GET", &format!("/chats/{chat}"), None).await;
    assert_eq!(
        detail["approval"]["tasks"][0]["title"], "First part",
        "{detail}"
    );
    let old = shown_plan(&server, chat).await.expect("an approve button");

    // Asking approved nothing, and no agent can.
    let state = "SELECT c.state_type FROM issue i JOIN \"column\" c ON c.id = i.column_id
                 WHERE i.number = 1";
    assert_eq!(server.sql::<String>(state), "proposal");
    let approve = "/projects/AA/issues/1/approve";
    let (_, agent_key) = server.agent("bot", &[], json!({})).await;
    let refused = server
        .api("POST", approve, &agent_key, Some(json!({"plan": old})))
        .await;
    assert_eq!(refused.status, 403, "{}", refused.body);
    assert_eq!(server.sql::<String>(state), "proposal");

    // The plan changes: the old button approves nothing, and it is shown again.
    server
        .owner(
            "PATCH",
            "/projects/AA/issues/5",
            Some(json!({"description": "with a new text"})),
        )
        .await;
    let stale = server
        .api("POST", approve, &server.owner, Some(json!({"plan": old})))
        .await;
    assert_eq!(stale.status, 409, "{}", stale.body);
    assert!(stale.body.contains("the plan changed"), "{}", stale.body);
    assert_eq!(server.sql::<String>(state), "proposal");
    let now = shown_plan(&server, chat).await.expect("shown again");
    assert_ne!(now, old);
    server
        .owner("POST", approve, Some(json!({"plan": now})))
        .await;
    assert_eq!(server.sql::<String>(state), "backlog");
    assert_eq!(shown_plan(&server, chat).await, None);

    // A task added after the approval waits for a new one.
    std::fs::write(&file, json!([new("Second part"), ask()]).to_string()).unwrap();
    server
        .owner(
            "POST",
            &format!("/chats/{chat}/messages"),
            Some(json!({"body": "one more"})),
        )
        .await;
    turn(chat).await;
    let second = "SELECT c.state_type FROM issue i JOIN \"column\" c ON c.id = i.column_id
                  WHERE i.title = 'Second part'";
    assert_eq!(server.sql::<String>(second), "proposal");
    assert_eq!(
        server.sql::<i64>("SELECT COUNT(*) FROM run WHERE chat_id IS NULL"),
        0
    );
    let added = shown_plan(&server, chat).await.expect("a new button");
    let card = server.page("/p/AA/1").await;
    assert!(card.contains("Approve the new tasks"), "{card}");
    server
        .owner("POST", approve, Some(json!({"plan": added})))
        .await;
    assert_eq!(server.sql::<String>(second), "backlog");
    server.shutdown().await;
}

#[tokio::test]
async fn a_chat_on_an_idea_card_goes_on_later_and_posts_to_the_comments() {
    let mut server = Server::boot().await;
    let said = json!({"type": "result", "subtype": "success",
                      "result": "Which colour?\nCOMMENT: Blue was picked."})
    .to_string();
    let (team, team_key) = server.agent("ui", &["--say", &said], json!({})).await;
    server
        .owner(
            "PUT",
            &format!("/agents/{team}/chat-rules"),
            Some(json!({"rules": "Ask before you decide."})),
        )
        .await;
    let column = server
        .owner(
            "POST",
            "/projects/AA/columns",
            Some(json!({"name": "Idea", "state_type": "idea"})),
        )
        .await;
    server
        .owner(
            "POST",
            "/projects/AA/issues/1/move",
            Some(json!({"column_id": id_of(&column)})),
        )
        .await;

    let chats = "/projects/AA/issues/1/chats";
    let chat = id_of(
        &server
            .owner("POST", chats, Some(json!({"agent": team})))
            .await,
    );
    let again = server
        .owner("POST", chats, Some(json!({"agent": team})))
        .await;
    assert_eq!(id_of(&again), chat, "one chat per team and person");
    let refused = server
        .api("POST", chats, &team_key, Some(json!({"agent": team})))
        .await;
    assert_eq!(refused.status, 403, "{}", refused.body);
    let hidden = server
        .api("GET", &format!("/chats/{chat}"), &team_key, None)
        .await;
    assert_eq!(hidden.status, 404, "{}", hidden.body);

    let say = format!("/chats/{chat}/messages");
    let turn = async |words: &str| {
        let sent = server
            .owner("POST", &say, Some(json!({"body": words})))
            .await;
        let run = sent["turn"]["run_id"].as_i64().unwrap();
        server.wait_status(run, "succeeded").await
    };
    let first = turn("what should the button say?").await;
    let message = text(&first, "message");
    for part in [
        "Ask before you decide.",
        "### Person\nwhat should the button say?",
        "COMMENT:",
    ] {
        assert!(message.contains(part), "{part}: {message}");
    }

    let second = turn("call it blue").await;
    let message = text(&second, "message");
    assert_eq!(second["context_resumed"], true, "{second}");
    assert!(message.contains("call it blue"), "{message}");
    assert!(
        !message.contains("what should the button say?"),
        "{message}"
    );

    // The program's own session is gone: the chat is told again.
    std::fs::remove_dir_all(server.sessions.path()).unwrap();
    std::fs::create_dir_all(server.sessions.path()).unwrap();
    let third = turn("thanks").await;
    let message = text(&third, "message");
    for part in ["what should the button say?", "call it blue", "thanks"] {
        assert!(message.contains(part), "{part}: {message}");
    }

    // Another run of the team replaced the session: it has not seen the chat.
    std::fs::remove_dir_all(server.sessions.path()).unwrap();
    std::fs::create_dir_all(server.sessions.path()).unwrap();
    let backlog = server
        .owner(
            "POST",
            "/projects/AA/columns",
            Some(json!({"name": "Later", "state_type": "backlog"})),
        )
        .await;
    server
        .owner(
            "POST",
            "/projects/AA/issues/1/move",
            Some(json!({"column_id": id_of(&backlog)})),
        )
        .await;
    let work = server.start(team, 1, None).await;
    let work = server.wait_status(id_of(&work), "succeeded").await;
    let fourth = turn("still blue?").await;
    assert_eq!(fourth["context_id"], work["context_id"], "{fourth} {work}");
    assert_eq!(fourth["context_resumed"], true, "{fourth}");
    let message = text(&fourth, "message");
    assert!(message.contains("what should the button say?"), "{message}");

    let detail = server.owner("GET", &format!("/chats/{chat}"), None).await;
    let messages = detail["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 8, "{detail}");
    assert_eq!(messages[1]["body"], "Which colour?", "{detail}");
    let comments = server
        .owner("GET", "/projects/AA/issues/1/comments", None)
        .await
        .to_string();
    assert!(comments.contains("Blue was picked."), "{comments}");
    assert!(!comments.contains("Which colour?"), "{comments}");
    server.shutdown().await;
}

#[tokio::test]
async fn only_the_planner_adds_tasks_from_its_chat_and_only_under_its_card() {
    let mut server = Server::boot().await;
    let calls = tempfile::tempdir().unwrap();
    let new = |title: &str, parent: Option<i64>| {
        let mut arguments = json!({"project": "AA", "title": title});
        if let Some(parent) = parent {
            arguments["parent"] = json!(parent);
        }
        json!({"tool": "create_issue", "arguments": arguments})
    };
    let rename = |number: i64| {
        json!({"tool": "update_issue",
               "arguments": {"issue": format!("AA-{number}"), "title": "renamed"}})
    };
    let link = |from: i64, to: i64| {
        json!({"tool": "link_issues",
               "arguments": {"issue": format!("AA-{from}"), "to": to, "kind": "blocks"}})
    };
    let asked = json!([
        new("First part", Some(1)),
        new("Second part", Some(1)),
        new("Beside the card", None),
        new("Under another card", Some(2)),
        rename(1),
        rename(2),
        rename(5),
        link(5, 2),
        link(5, 6),
        {"tool": "add_comment", "arguments": {"issue": "AA-1", "body": "by tool"}},
    ]);
    std::fs::write(calls.path().join("AA-1.json"), asked.to_string()).unwrap();
    let folder = calls.path().display().to_string();
    let column = server
        .owner(
            "POST",
            "/projects/AA/columns",
            Some(json!({"name": "Idea", "state_type": "idea"})),
        )
        .await;
    server
        .owner(
            "POST",
            "/projects/AA/issues/1/move",
            Some(json!({"column_id": id_of(&column)})),
        )
        .await;

    // A team without the right: nothing is made or changed.
    let (ui, _) = server.agent("ui", &["--calls", &folder], json!({})).await;
    let chats = "/projects/AA/issues/1/chats";
    let ask = async |agent: i64| {
        let chat = server
            .owner("POST", chats, Some(json!({"agent": agent})))
            .await;
        let say = format!("/chats/{}/messages", id_of(&chat));
        let sent = server
            .owner("POST", &say, Some(json!({"body": "plan it"})))
            .await;
        let run = sent["turn"]["run_id"].as_i64().unwrap();
        server.wait_status(run, "succeeded").await
    };
    let cards = "SELECT COUNT(*) FROM issue";
    ask(ui).await;
    assert_eq!(server.sql::<i64>(cards), 4);

    // The first planning chat makes the planner; on a card that is no idea it
    // starts nothing.
    let elsewhere = "/projects/AA/issues/2/chats";
    let chat = server
        .owner("POST", elsewhere, Some(json!({"agent": 0})))
        .await;
    let planner = chat["agent_id"].as_i64().unwrap();
    assert_eq!(chat["team"], "planner", "{chat}");
    let again = server
        .owner("POST", elsewhere, Some(json!({"agent": 0})))
        .await;
    assert_eq!(id_of(&again), id_of(&chat));
    let planner_runs = format!("SELECT COUNT(*) FROM run WHERE agent_id = {planner}");
    assert_eq!(server.sql::<i64>(&planner_runs), 0);
    // It runs the stand-in instead of the real program.
    server
        .owner(
            "PATCH",
            &format!("/agents/{planner}"),
            Some(json!({"command": fake_agent().display().to_string(),
                        "args": ["--session-store", server.sessions(), "--calls", folder]})),
        )
        .await;
    // Opening the planning of the idea starts the planner; the person types
    // nothing.
    let chat = server.owner("POST", chats, Some(json!({"agent": 0}))).await;
    let detail = server
        .owner("GET", &format!("/chats/{}", id_of(&chat)), None)
        .await;
    assert_eq!(detail["messages"][0]["from_team"], false, "{detail}");
    let run = detail["turn"]["run_id"].as_i64().unwrap();
    let run = server.wait_status(run, "succeeded").await;
    for part in [
        "create_issue",
        "at least one subtask",
        "Give every subtask a team",
        "before you ask them to approve",
    ] {
        assert!(text(&run, "message").contains(part), "{part}: {run}");
    }
    // Opening it again starts nothing.
    server.owner("POST", chats, Some(json!({"agent": 0}))).await;
    assert_eq!(server.sql::<i64>(&planner_runs), 1);
    assert_eq!(
        server.sql::<i64>("SELECT COUNT(*) FROM issue WHERE parent_id IS NOT NULL"),
        2
    );
    assert_eq!(server.sql::<i64>(cards), 6);
    assert_eq!(
        server.sql::<String>("SELECT group_concat(number) FROM issue WHERE title = 'renamed'"),
        "5"
    );
    assert_eq!(server.sql::<i64>("SELECT COUNT(*) FROM issue_link"), 1);
    assert_eq!(server.sql::<i64>("SELECT COUNT(*) FROM comment"), 0);
    // Planning starts nothing.
    assert_eq!(
        server.sql::<i64>("SELECT COUNT(*) FROM run WHERE chat_id IS NULL"),
        0
    );
    // The planned card is not planned again by a run that would work on it, as a
    // workflow's planning step would.
    let body = json!({"issue": "AA-1"});
    let refused = server
        .api(
            "POST",
            &format!("/agents/{planner}/runs"),
            &server.owner,
            Some(body),
        )
        .await;
    assert_eq!(refused.status, 409, "{}", refused.body);

    // It changes the team of a subtask until work on it has started.
    server.agent("api", &[], json!({"on_assign": true})).await;
    let team_of = |number: i64| {
        server.sql::<String>(&format!(
            "SELECT u.name FROM issue i JOIN user u ON u.id = i.assignee_id WHERE i.number = {number}"
        ))
    };
    let give = |number: i64, team: Value| {
        json!({"tool": "update_issue",
               "arguments": {"issue": format!("AA-{number}"), "assignee": team}})
    };
    let plan_again = async |asked: Value| {
        std::fs::write(calls.path().join("AA-1.json"), asked.to_string()).unwrap();
        let say = format!("/chats/{}/messages", id_of(&chat));
        let sent = server
            .owner("POST", &say, Some(json!({"body": "other teams"})))
            .await;
        let run = sent["turn"]["run_id"].as_i64().unwrap();
        server.wait_status(run, "succeeded").await
    };
    plan_again(json!([give(5, json!("ui")), give(6, json!("ui"))])).await;
    assert_eq!((team_of(5), team_of(6)), ("ui".into(), "ui".into()));
    let started = server
        .owner(
            "POST",
            "/projects/AA/columns",
            Some(json!({"name": "Doing", "state_type": "started"})),
        )
        .await;
    // The person approves the plan and work on one subtask starts.
    let backlog = server
        .owner(
            "POST",
            "/projects/AA/columns",
            Some(json!({"name": "Later", "state_type": "backlog"})),
        )
        .await;
    for (number, column) in [(1, id_of(&backlog)), (5, id_of(&started))] {
        server
            .owner(
                "POST",
                &format!("/projects/AA/issues/{number}/move"),
                Some(json!({"column_id": column})),
            )
            .await;
    }
    plan_again(json!([
        give(5, json!("api")),
        give(6, json!("api")),
        give(6, Value::Null),
        give(2, json!("api")),
    ]))
    .await;
    assert_eq!((team_of(5), team_of(6)), ("ui".into(), "api".into()));
    assert_eq!(
        server.sql::<i64>("SELECT COUNT(*) FROM issue WHERE number = 2 AND assignee_id IS NULL"),
        1
    );
    assert_eq!(
        server.sql::<i64>("SELECT COUNT(*) FROM run WHERE chat_id IS NULL"),
        0
    );
    server.shutdown().await;
}
