//! Building a team's base over REST with the `fake_agent` example: built and
//! rebuilt with its cost, every way a build fails leaving the base there as it
//! was, the refusals, and a kill of the real server during a build.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use aurora::runner::{RunnerConfig, RunnerOptions};
use aurora_store::Store;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;

const TEAM: &str = "/projects/AA/teams/bot";

fn fake_agent() -> PathBuf {
    let bin = PathBuf::from(common::harness::BIN);
    let name = format!("fake_agent{}", std::env::consts::EXE_SUFFIX);
    bin.parent().expect("a folder").join("examples").join(name)
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .expect("git must be installed and on PATH for these tests");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn repository(path: &Path) -> String {
    std::fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q", "-b", "main"]);
    git(path, &["config", "user.email", "tests@example.invalid"]);
    git(path, &["config", "user.name", "Tests"]);
    git(path, &["config", "commit.gpgsign", "false"]);
    std::fs::write(path.join("README.md"), "hello\n").unwrap();
    git(path, &["add", "-A"]);
    git(path, &["commit", "-q", "-m", "first"]);
    git(path, &["rev-parse", "HEAD"])
}

/// The result line of a session that used `tokens` and ended with `map`.
fn result_line(map: &str, tokens: i64) -> String {
    json!({"type": "result", "subtype": "success", "result": map, "total_cost_usd": 0.25,
           "usage": {"input_tokens": tokens, "output_tokens": 10}})
    .to_string()
}

struct Server {
    addr: std::net::SocketAddr,
    owner: String,
    data: PathBuf,
    sessions: PathBuf,
    repo: PathBuf,
    head: String,
    _dir: tempfile::TempDir,
    stop: Option<oneshot::Sender<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl Server {
    async fn boot() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let owner = common::owner_key(&store).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let options = RunnerOptions {
            poll_every: Duration::from_millis(50),
            schedule_every: Duration::from_millis(100),
            ..RunnerOptions::default()
        };
        let config = RunnerConfig::for_server(&store, addr, options);
        let data = config.data_dir.clone();
        let runner = aurora::Runner::start(store.clone(), config).await.unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(aurora::serve_with(
            listener,
            store,
            async {
                let _ = stopped.await;
            },
            aurora::ShutdownHooks::new(),
            Some(runner),
        ));
        let repo = dir.path().join("repo");
        let head = repository(&repo);
        let server = Server {
            addr,
            owner,
            data,
            sessions: dir.path().join("sessions"),
            repo,
            head,
            _dir: dir,
            stop: Some(stop),
        };
        server
            .ok("POST", "/projects", json!({"key": "AA", "name": "A"}))
            .await;
        server
            .ok(
                "PATCH",
                "/projects/AA",
                json!({"repo_path": server.repo.display().to_string()}),
            )
            .await;
        server
    }

    async fn raw(&self, method: &str, path: &str, body: Value) -> (u16, String) {
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let request = format!(
            "{method} /api/v1{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            self.owner,
            body.len()
        );
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).await.unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        (
            head.split(' ').nth(1).unwrap().parse().unwrap(),
            body.to_string(),
        )
    }

    async fn api(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
        let (status, text) = self.raw(method, path, body).await;
        (
            status,
            serde_json::from_str(text.trim()).unwrap_or(Value::Null),
        )
    }

    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, reply) = self.api(method, path, body).await;
        assert!(
            (200..300).contains(&status),
            "{method} {path}: {status} {reply}"
        );
        reply
    }

    /// The arguments that make the fake agent keep a session and end with
    /// `lines`.
    fn args(&self, more: &[&str]) -> Vec<String> {
        let mut args = vec![
            "--session-store".to_string(),
            self.sessions.display().to_string(),
        ];
        args.extend(more.iter().map(|a| a.to_string()));
        args
    }

    /// The team `bot`; returns its agent id.
    async fn team(&self, more: &[&str]) -> i64 {
        let team = self
            .ok(
                "POST",
                "/teams",
                json!({"sort": "agent", "name": "bot",
                       "command": fake_agent().display().to_string(),
                       "args": self.args(more), "projects": ["AA"]}),
            )
            .await;
        let agents = self.ok("GET", "/agents", Value::Null).await;
        let list = agents.as_array().or_else(|| agents["agents"].as_array());
        list.and_then(|list| list.iter().find(|a| a["user_id"] == team["user_id"]))
            .and_then(|a| a["id"].as_i64())
            .unwrap_or_else(|| panic!("{team} {agents}"))
    }

    async fn set_args(&self, agent: i64, more: &[&str]) {
        self.ok(
            "PATCH",
            &format!("/agents/{agent}"),
            json!({"args": self.args(more)}),
        )
        .await;
    }

    async fn start(&self) -> i64 {
        let (status, build) = self
            .api("POST", &format!("{TEAM}/base/build"), Value::Null)
            .await;
        assert_eq!(status, 202, "{build}");
        assert_eq!(build["state"], "running");
        build["id"].as_i64().unwrap()
    }

    async fn ended(&self, id: i64) -> Value {
        let started = Instant::now();
        loop {
            let build = self
                .ok("GET", &format!("{TEAM}/base/build/{id}"), Value::Null)
                .await;
            if build["state"] != "running" {
                return build;
            }
            assert!(started.elapsed() < Duration::from_secs(60), "{build}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn base(&self) -> Value {
        self.ok("GET", &format!("{TEAM}/base"), Value::Null).await
    }

    /// No checkout is left, on disk or in the repository.
    fn assert_clean(&self) {
        let left = std::fs::read_dir(self.data.join("bases")).map_or(0, |d| d.count());
        assert_eq!(left, 0, "a checkout was left");
        let listed = git(&self.repo, &["worktree", "list"]);
        assert_eq!(listed.lines().count(), 1, "{listed}");
    }
}

#[tokio::test]
async fn a_base_is_built_and_rebuilt_and_a_failed_build_leaves_it_in_place() {
    let s = Server::boot().await;
    let agent = s.team(&["--say", &result_line("the map", 900)]).await;

    let first = s.start().await;
    let build = s.ended(first).await;
    assert_eq!(build["state"], "succeeded", "{build}");
    assert_eq!(build["cost_micros"], 250_000);
    assert_eq!(build["tokens"], 910);
    assert_eq!(build["commit"], s.head.as_str());
    s.assert_clean();
    let waiting = s.base().await["waiting"].clone();
    assert_eq!(waiting["id"], build["base_id"]);
    assert_eq!(waiting["map"], "the map");
    assert_eq!(waiting["commit"], s.head.as_str());
    assert_eq!(waiting["tokens"], 910);
    assert_eq!(waiting["unusable"], Value::Null);
    let (status, transcript) = s
        .raw(
            "GET",
            &format!("{TEAM}/base/build/{first}/transcript"),
            Value::Null,
        )
        .await;
    assert_eq!(status, 200, "{transcript}");
    assert!(transcript.contains("A checkout of the project at commit"));

    s.ok(
        "POST",
        &format!("{TEAM}/base/approve"),
        json!({"id": waiting["id"]}),
    )
    .await;
    // The size is the last message's, not the sum the result line reports.
    let turn = json!({"type": "assistant", "parent_tool_use_id": null,
                      "message": {"usage": {"cache_read_input_tokens": 2000,
                                            "output_tokens": 5}}})
    .to_string();
    s.set_args(
        agent,
        &["--say", &turn, "--say", &result_line("a newer map", 90_000)],
    )
    .await;
    let second = s.ended(s.start().await).await;
    assert_eq!(second["state"], "succeeded", "{second}");
    assert_eq!(second["tokens"], 2005);
    let held = s.base().await;
    assert_eq!(held["waiting"]["map"], "a newer map");
    assert_eq!(held["build"]["id"], second["id"]);

    let too_big = result_line("big", 40_000);
    let empty = result_line("  ", 100);
    let good = result_line("lost", 100);
    let cases: [(&[&str], &str); 4] = [
        (&["--say", &too_big], "over the cap"),
        (&["--say", &empty], "empty map"),
        (&["--say", &good, "--exit", "3"], "exited with code 3"),
        (&[], "empty map"),
    ];
    for (args, why) in cases {
        s.set_args(agent, args).await;
        let before = s.base().await;
        let build = s.ended(s.start().await).await;
        assert_eq!(build["state"], "failed", "{build}");
        assert!(build["reason"].as_str().unwrap().contains(why), "{build}");
        let after = s.base().await;
        assert_eq!(after["in_use"]["map"], before["in_use"]["map"]);
        assert_eq!(after["waiting"]["map"], before["waiting"]["map"]);
        s.assert_clean();
    }

    // No session id: the program prints no stream line with one.
    s.ok(
        "PATCH",
        &format!("/agents/{agent}"),
        json!({"args": ["--say", good]}),
    )
    .await;
    let build = s.ended(s.start().await).await;
    assert!(
        build["reason"].as_str().unwrap().contains("no session id"),
        "{build}"
    );
}

#[tokio::test]
async fn one_build_at_a_time_and_a_person_cancels_it() {
    let s = Server::boot().await;
    let line = result_line("map", 100);
    s.team(&["--sleep", "30", "--say", &line]).await;

    let id = s.start().await;
    let (status, reply) = s
        .api("POST", &format!("{TEAM}/base/build"), Value::Null)
        .await;
    assert_eq!(status, 409, "{reply}");
    assert!(reply.to_string().contains("already being built"), "{reply}");

    let canceled = s
        .ok(
            "POST",
            &format!("{TEAM}/base/build/{id}/cancel"),
            Value::Null,
        )
        .await;
    assert_eq!(canceled["state"], "canceled");
    assert_eq!(s.base().await["waiting"], Value::Null);
    s.assert_clean();
}

#[tokio::test]
async fn a_build_that_cannot_be_done_is_refused_with_what_to_do() {
    let s = Server::boot().await;
    let agent = s.team(&[]).await;
    let refused = async |why: &str| {
        let (status, reply) = s
            .api("POST", &format!("{TEAM}/base/build"), Value::Null)
            .await;
        assert_eq!(status, 422, "{reply}");
        assert!(reply.to_string().contains(why), "{why}: {reply}");
        assert_eq!(s.base().await["build"], Value::Null);
    };

    s.ok(
        "PATCH",
        &format!("/agents/{agent}"),
        json!({"command": "aider"}),
    )
    .await;
    refused("only be built with Claude Code").await;

    s.ok(
        "PATCH",
        &format!("/agents/{agent}"),
        json!({"command": "claude", "placement": "worker", "tool": "claude"}),
    )
    .await;
    refused("repository address for a worker").await;

    s.ok(
        "PATCH",
        &format!("/agents/{agent}"),
        json!({"placement": "server"}),
    )
    .await;
    s.ok("PATCH", "/projects/AA", json!({"repo_path": null}))
        .await;
    refused("repository path").await;
}

fn commit_in(repo: &Path, folder: &str, times: usize) {
    std::fs::create_dir_all(repo.join(folder)).unwrap();
    for _ in 0..times {
        let file = repo.join(folder).join("log.txt");
        let mut text = std::fs::read_to_string(&file).unwrap_or_default();
        text.push_str("more\n");
        std::fs::write(&file, text).unwrap();
        git(repo, &["add", "-A"]);
        git(repo, &["commit", "-q", "-m", "work"]);
    }
}

#[tokio::test]
async fn a_base_says_when_and_why_it_is_out_of_date() {
    let s = Server::boot().await;
    s.team(&["--say", &result_line("the map", 100)]).await;
    let area = s
        .ok(
            "POST",
            "/projects/AA/contexts",
            json!({"name": "store", "paths": ["Crates/store"]}),
        )
        .await;
    s.ok("PATCH", "/teams/bot", json!({"areas": [area["id"]]}))
        .await;
    let build = s.ended(s.start().await).await;
    assert_eq!(build["state"], "succeeded", "{build}");
    let freshness = async || s.base().await["waiting"]["freshness"].clone();
    let fresh = json!({"out_of_date": false, "reasons": [], "unchecked": null});
    assert_eq!(freshness().await, fresh);

    commit_in(&s.repo, "elsewhere", 25);
    commit_in(&s.repo, "crates/store", 20);
    assert_eq!(freshness().await, fresh);
    commit_in(&s.repo, "crates/store", 1);
    let found = freshness().await;
    assert_eq!(found["out_of_date"], true, "{found}");
    assert_eq!(
        found["reasons"],
        json!(["21 commits since it was made touch the team's folders, more than 20"])
    );

    let set = s
        .ok("PUT", "/settings/team-bases", json!({"far_commits": 21}))
        .await;
    assert_eq!(set["far_commits"], 21);
    assert_eq!(freshness().await, fresh);

    s.ok("PATCH", "/projects/AA", json!({"rules": "Write tests."}))
        .await;
    let found = freshness().await;
    assert_eq!(
        found["reasons"],
        json!(["the standing text changed since this base was made"]),
        "{found}"
    );
    s.ok("PATCH", "/projects/AA", json!({"rules": ""})).await;
    assert_eq!(freshness().await, fresh);

    // History that no longer has the commit.
    git(&s.repo, &["checkout", "-q", "--orphan", "other"]);
    git(&s.repo, &["commit", "-q", "-m", "anew"]);
    git(&s.repo, &["branch", "-q", "-M", "other", "main"]);
    git(&s.repo, &["reflog", "expire", "--expire=now", "--all"]);
    git(&s.repo, &["gc", "-q", "--prune=now"]);
    let found = freshness().await;
    assert_eq!(
        found["reasons"],
        json!(["the commit it was made at is no longer in the repository"]),
        "{found}"
    );
    assert_eq!(s.base().await["waiting"]["unusable"], Value::Null);
}

impl Server {
    /// Starts a run of the team on `AA-number` and waits for it to succeed.
    async fn run_on(&self, agent: i64, number: i64) -> Value {
        let run = self
            .ok(
                "POST",
                &format!("/agents/{agent}/runs"),
                json!({"issue": format!("AA-{number}")}),
            )
            .await;
        let started = Instant::now();
        loop {
            let run = self
                .ok("GET", &format!("/runs/{}", run["id"]), Value::Null)
                .await;
            if run["status"] == "succeeded" {
                return run;
            }
            assert!(started.elapsed() < Duration::from_secs(60), "{run}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
}

/// The arguments the program was started with, and its folder.
fn started_as(run: &Value) -> (String, String) {
    let tail = run["output_tail"].as_str().unwrap_or_default();
    let line = |name: &str| {
        tail.lines()
            .rfind(|line| line.starts_with(name))
            .unwrap_or_else(|| panic!("{run}"))
            .replace('\\', "/")
    };
    (line("ARGS: "), line("CWD: "))
}

#[tokio::test]
async fn a_new_thread_forks_the_approved_base_and_later_runs_resume_the_fork() {
    let s = Server::boot().await;
    let agent = s.team(&["--say", &result_line("the map", 100)]).await;
    s.ok("POST", "/projects/AA/issue-types", json!({"name": "Task"}))
        .await;
    for title in ["one", "two", "three"] {
        s.ok("POST", "/projects/AA/issues", json!({"title": title}))
            .await;
    }
    let build = s.ended(s.start().await).await;
    assert_eq!(build["state"], "succeeded", "{build}");
    let base = format!("fake-session-{}", build["id"]);

    // Not approved yet: nothing changes.
    let plain = s.run_on(agent, 1).await;
    let (args, cwd) = started_as(&plain);
    assert!(!args.contains("--fork-session"), "{args}");
    assert!(cwd.contains("/worktrees/"), "{cwd}");
    assert_eq!(plain["thread_forked"], false);
    assert_eq!(plain["context_note"], Value::Null, "{plain}");

    let waiting = s.base().await["waiting"]["id"].clone();
    s.ok(
        "POST",
        &format!("{TEAM}/base/approve"),
        json!({"id": waiting}),
    )
    .await;
    commit_in(&s.repo, "src", 1);

    let first = s.run_on(agent, 2).await;
    let (args, cwd) = started_as(&first);
    assert!(
        args.contains(&format!("--resume|{base}|--fork-session")),
        "{args}"
    );
    // In its working copy, where the repository's settings are read.
    assert!(cwd.contains("/worktrees/"), "{cwd}");
    assert_eq!(first["thread_forked"], true, "{first}");
    let message = first["message"].as_str().unwrap();
    for said in [
        "forked from your team's base",
        "have not changed",
        "Code since commit",
        "src/log.txt",
    ] {
        assert!(message.contains(said), "{said}: {message}");
    }
    assert!(
        first["output_tail"]
            .as_str()
            .unwrap()
            .contains("src/log.txt")
    );

    commit_in(&s.repo, "docs", 2);
    let again = s.run_on(agent, 2).await;
    let message = again["message"].as_str().unwrap();
    for said in [
        "new working copy",
        "Code since commit",
        "work",
        "docs/log.txt",
    ] {
        assert!(message.contains(said), "{said}: {message}");
    }
    // Only what it has not seen.
    assert!(!message.contains("src/log.txt"), "{message}");
    let (args, again_cwd) = started_as(&again);
    let own = format!("forked-session-{}", first["id"]);
    assert!(args.contains(&format!("--resume|{own}")), "{args}");
    assert!(!args.contains("--fork-session"), "{args}");
    assert!(again_cwd.contains("/worktrees/"), "{again_cwd}");
    assert_eq!(again["context_resumed"], true);
    assert!(
        !again["message"]
            .as_str()
            .unwrap()
            .contains("your team's base")
    );

    // A lost session is replaced by another fork.
    std::fs::remove_file(s.sessions.join(&own)).unwrap();
    let replaced = s.run_on(agent, 2).await;
    let (args, _) = started_as(&replaced);
    assert!(
        args.contains(&format!("--resume|{base}|--fork-session")),
        "{args}"
    );
    assert_eq!(replaced["thread_forked"], true);
    let note = replaced["context_note"].as_str().unwrap();
    assert!(note.contains("forked the team's base again"), "{note}");

    // A fork that fails starts fresh, and the run says so.
    std::fs::remove_file(s.sessions.join(&base)).unwrap();
    let fresh = s.run_on(agent, 3).await;
    let (args, _) = started_as(&fresh);
    assert!(!args.contains("--resume"), "{args}");
    assert_eq!(fresh["thread_forked"], false, "{fresh}");
    let note = fresh["context_note"].as_str().unwrap();
    assert!(note.contains("forking the team's base failed"), "{note}");

    // A base that cannot be used is named on the run.
    s.ok(
        "PATCH",
        &format!("/agents/{agent}"),
        json!({"args": s.args(&["--say", "changed"])}),
    )
    .await;
    let unused = s.run_on(agent, 1).await;
    let note = unused["context_note"].as_str().unwrap();
    assert!(note.contains("base was not used"), "{note}");
}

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

    fn wait_for(db: &Path, sql: &str, want: i64) {
        let started = Instant::now();
        while count(db, sql) != want {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "`{sql}` never became {want} (is {})",
                count(db, sql)
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn killing_the_server_during_a_build_leaves_it_interrupted_and_the_base_in_place() {
        let dir = tempfile::tempdir().expect("temp dir");
        let repo = dir.path().join("repo");
        repository(&repo);
        let db = dir.path().join("aurora.db");
        let sessions = dir.path().join("sessions").display().to_string();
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
            "PATCH",
            "/api/v1/projects/AA",
            Some(json!({"repo_path": repo.display().to_string()})),
        );
        let line = result_line("the map", 100);
        ok(
            &a,
            &key,
            "POST",
            "/api/v1/teams",
            Some(json!({"sort": "agent", "name": "bot",
                        "command": fake_agent().display().to_string(),
                        "args": ["--session-store", sessions, "--say", line],
                        "projects": ["AA"]})),
        );
        let build = "/api/v1/projects/AA/teams/bot/base/build";
        ok(&a, &key, "POST", build, None);
        wait_for(
            &db,
            "SELECT COUNT(*) FROM team_base_build WHERE state = 'succeeded'",
            1,
        );
        ok(
            &a,
            &key,
            "PATCH",
            "/api/v1/agents/1",
            Some(json!({"args": ["--session-store", sessions, "--sleep", "30"]})),
        );
        ok(&a, &key, "POST", build, None);
        wait_for(
            &db,
            "SELECT COUNT(*) FROM team_base_build WHERE state = 'running' AND pid IS NOT NULL",
            1,
        );
        first.kill();
        drop(first);

        let mut second = Server::spawn(&db, None);
        second.wait_ready(ready).expect("the restart works");
        wait_for(
            &db,
            "SELECT COUNT(*) FROM team_base_build WHERE state = 'interrupted'",
            1,
        );
        assert_eq!(count(&db, "SELECT COUNT(*) FROM team_base"), 1);
        assert_eq!(
            count(&db, "SELECT COUNT(*) FROM team_base WHERE map = 'the map'"),
            1
        );
        let listed = git(&repo, &["worktree", "list"]);
        assert_eq!(listed.lines().count(), 1, "{listed}");
        assert_checks_green(&db, "after the restart");
    }
}
