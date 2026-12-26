//! Building a team's base on a worker, with the stub agent standing in for
//! Claude Code: built through the API, a lost lease and a person's cancel
//! leaving the base there was, an older worker, and a base whose machine is
//! no longer the team's.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use aurora_worker::address::ServerAddress;
use aurora_worker::config::Config;
use aurora_worker::log::Log;
use aurora_worker::run::{Options, Worker};
use aurora_worker::tools::Probe;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

mod common;
use common::{Server, eventually, stub_agent};

const WAIT: Duration = Duration::from_secs(60);
const TEAM: &str = "/projects/TRK/teams/remote";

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

/// The arguments that make the stub a session ending with `map`, then `more`.
fn session(map: &str, more: &[&str]) -> Vec<String> {
    let init = json!({"type": "system", "subtype": "init", "session_id": format!("s-{map}")});
    let result = json!({"type": "result", "subtype": "success", "result": map,
                        "total_cost_usd": 0.25,
                        "usage": {"input_tokens": 900, "output_tokens": 10}});
    let mut args = vec![
        "--say".to_string(),
        init.to_string(),
        "--say".to_string(),
        result.to_string(),
    ];
    args.extend(more.iter().map(|a| a.to_string()));
    args
}

struct World {
    server: Server,
    agent: i64,
    worker: i64,
    key: String,
    work: PathBuf,
    head: String,
    dir: tempfile::TempDir,
}

impl World {
    async fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        git(&repo, &["config", "user.email", "tests@example.invalid"]);
        git(&repo, &["config", "user.name", "Tests"]);
        git(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("README.md"), "hello\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "first"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);

        let server = Server::start(dir.path()).await;
        let (agent, worker, key) = server.world(1, &[], &work).await;
        server
            .owner(
                "PATCH",
                &format!("/agents/{agent}"),
                Some(json!({"tool": "claude", "args": session("the map", &[])})),
            )
            .await;
        let url = repo.to_string_lossy().into_owned();
        let stub = stub_agent().to_string_lossy().into_owned();
        server
            .settings(worker, move |s| {
                s.clone_urls.insert("TRK".into(), url);
                s.tool_paths.insert("claude".into(), stub);
            })
            .await;
        World {
            server,
            agent,
            worker,
            key,
            work,
            head,
            dir,
        }
    }

    async fn set_args(&self, args: Vec<String>) {
        self.server
            .owner(
                "PATCH",
                &format!("/agents/{}", self.agent),
                Some(json!({ "args": args })),
            )
            .await;
    }

    async fn start(&self) -> i64 {
        let build = self
            .server
            .owner("POST", &format!("{TEAM}/base/build"), None)
            .await;
        assert_eq!(build["state"], "queued", "{build}");
        build["id"].as_i64().unwrap()
    }

    async fn build(&self, id: i64) -> Value {
        self.server
            .owner("GET", &format!("{TEAM}/base/build/{id}"), None)
            .await
    }

    async fn base(&self) -> Value {
        self.server
            .owner("GET", &format!("{TEAM}/base"), None)
            .await
    }

    async fn wait_state(&self, id: i64, wanted: &str) -> Value {
        let began = std::time::Instant::now();
        loop {
            let build = self.build(id).await;
            if build["state"] == wanted {
                return build;
            }
            assert!(
                began.elapsed() < WAIT,
                "build {id} is not {wanted}: {build} {:?}",
                std::fs::read_to_string(
                    self.server
                        .data
                        .join("transcripts")
                        .join(format!("base-{id}.log"))
                )
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn run_worker(&self) -> (oneshot::Sender<()>, JoinHandle<Result<(), String>>) {
        let config = Config {
            server: ServerAddress::parse(&format!("http://{}", self.server.addr), false).unwrap(),
            key: self.key.clone(),
        };
        let mut options = Options::new(self.dir.path().join("default-work"));
        options.poll_every = Duration::from_millis(200);
        options.long_poll = Duration::from_secs(2);
        options.retry_at_most = Duration::from_millis(300);
        options.batch_every = Duration::from_millis(50);
        options.probe = Probe {
            path_var: None,
            pathext: None,
            dirs: Vec::new(),
            timeout: Duration::from_secs(10),
        };
        let log = Log::to_file(&self.dir.path().join("worker.log"), 1024 * 1024, true).unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let task = tokio::spawn(Worker::new(config, options, log).run(async {
            let _ = stopped.await;
        }));
        (stop, task)
    }

    async fn no_checkout(&self) {
        let folder = self.work.join("checkouts").join("TRK").join("bases");
        eventually("the checkout is removed", WAIT, || async {
            std::fs::read_dir(&folder).map_or(0, |d| d.count()) == 0
        })
        .await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_builds_a_base_and_a_lost_lease_or_a_cancel_leaves_it() {
    let w = World::new().await;
    let (stop, task) = w.run_worker();

    let first = w.start().await;
    let build = w.wait_state(first, "succeeded").await;
    assert_eq!(build["worker"], "OFFICE-PC", "{build}");
    assert_eq!(build["commit"], w.head.as_str());
    assert_eq!(build["tokens"], 910);
    assert_eq!(build["cost_micros"], 250_000);
    w.no_checkout().await;
    let waiting = w.base().await["waiting"].clone();
    assert_eq!(waiting["id"], build["base_id"]);
    assert_eq!(waiting["map"], "the map");
    assert_eq!(waiting["computer"], "OFFICE-PC");
    assert_eq!(waiting["unusable"], Value::Null, "{waiting}");
    let (status, transcript) = w
        .server
        .call(
            "GET",
            &format!("/api/v1{TEAM}/base/build/{first}/transcript"),
            &w.server.owner,
            None,
        )
        .await;
    assert_eq!(status, 200, "{transcript}");
    assert!(transcript.contains("the map"), "{transcript}");
    w.server
        .owner(
            "POST",
            &format!("{TEAM}/base/approve"),
            Some(json!({"id": waiting["id"]})),
        )
        .await;

    // The lease runs out while the program is going.
    w.set_args(session("lost", &["--sleep-ms", "60000"])).await;
    let lost = w.start().await;
    w.wait_state(lost, "running").await;
    w.server
        .store
        .write(move |tx| {
            tx.execute(
                "UPDATE team_base_build SET lease_until = ?1 WHERE id = ?2",
                [aurora_store::now_millis() - 60_000, lost],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let build = w.wait_state(lost, "interrupted").await;
    assert!(
        build["reason"].as_str().unwrap().contains("worker lost"),
        "{build}"
    );
    w.no_checkout().await;
    let held = w.base().await;
    assert_eq!(held["in_use"]["map"], "the map", "{held}");
    assert_eq!(held["waiting"], Value::Null, "{held}");

    let canceled = w.start().await;
    w.wait_state(canceled, "running").await;
    let build = w
        .server
        .owner(
            "POST",
            &format!("{TEAM}/base/build/{canceled}/cancel"),
            None,
        )
        .await;
    assert_eq!(build["state"], "canceled", "{build}");
    w.no_checkout().await;

    // A program that fails.
    w.set_args(session("bad", &["--exit", "3"])).await;
    let failed = w.start().await;
    let build = w.wait_state(failed, "failed").await;
    assert!(
        build["reason"].as_str().unwrap().contains("code 3"),
        "{build}"
    );
    assert_eq!(w.base().await["in_use"]["map"], "the map");
    w.server.assert_checks().await;
    let _ = stop.send(());
    let _ = task.await;

    // The team moves to the server, then its worker is removed. First back to
    // the arguments the base was made with.
    w.set_args(session("the map", &[])).await;
    let unusable = async || {
        w.base().await["in_use"]["unusable"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    };
    w.server
        .owner(
            "PATCH",
            &format!("/agents/{}", w.agent),
            Some(json!({"placement": "server"})),
        )
        .await;
    assert!(
        unusable().await.contains("runs on this computer now"),
        "{}",
        unusable().await
    );
    w.server
        .owner(
            "PATCH",
            &format!("/agents/{}", w.agent),
            Some(json!({"placement": "worker"})),
        )
        .await;
    assert_eq!(unusable().await, "");
    w.server
        .owner("POST", &format!("/workers/{}/revoke", w.worker), None)
        .await;
    assert!(
        unusable().await.contains("was removed"),
        "{}",
        unusable().await
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_forks_the_base_resumes_the_fork_and_starts_over_when_it_is_gone() {
    let w = World::new().await;
    let gone = w.dir.path().join("sessions-gone");
    let result = json!({"type": "result", "subtype": "success", "result": "the map",
                        "usage": {"input_tokens": 900, "output_tokens": 10}});
    w.set_args(vec![
        "--keeps".into(),
        gone.display().to_string(),
        "--say".into(),
        result.to_string(),
    ])
    .await;
    let (stop, task) = w.run_worker();

    let build = w.start().await;
    w.wait_state(build, "succeeded").await;
    let waiting = w.base().await["waiting"]["id"].clone();
    w.server
        .owner(
            "POST",
            &format!("{TEAM}/base/approve"),
            Some(json!({"id": waiting})),
        )
        .await;
    let base = format!("new-{build}");

    let run = async || {
        let id = w.server.queue(w.agent, 1).await;
        let began = std::time::Instant::now();
        loop {
            let run = w.server.owner("GET", &format!("/runs/{id}"), None).await;
            if run["status"] == "succeeded" {
                return run;
            }
            assert!(began.elapsed() < WAIT && run["status"] != "failed", "{run}");
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    // What the program was started with, the last time it was.
    let last = |text: &str, name: &str| {
        let line = text.lines().rfind(|line| line.contains(name));
        line.unwrap_or_else(|| panic!("{text}")).replace('\\', "/")
    };
    let transcript = async |run: &Value| {
        let path = format!("/api/v1/runs/{}/transcript.txt", run["id"]);
        w.server.call("GET", &path, &w.server.owner, None).await.1
    };

    let first = run().await;
    let said = transcript(&first).await;
    let args = last(&said, "ARGS: ");
    assert!(
        args.contains(&format!("--resume|{base}|--fork-session")),
        "{args}"
    );
    let cwd = last(&said, "CWD: ");
    assert!(cwd.contains("/worktrees/"), "{cwd}");
    assert_eq!(first["thread_forked"], true, "{first}");
    let message = first["message"].as_str().unwrap();
    assert!(
        message.contains("forked from your team's base"),
        "{message}"
    );
    assert!(
        message.contains("has not changed since commit"),
        "{message}"
    );

    let again = run().await;
    let said = transcript(&again).await;
    let args = last(&said, "ARGS: ");
    assert!(
        args.contains(&format!("--resume|forked-{}", first["id"])),
        "{args}"
    );
    assert!(!args.contains("--fork-session"), "{args}");
    assert!(last(&said, "CWD: ").contains("/worktrees/"), "{said}");
    // Told by the worker what changed since the commit the thread saw.
    let message = again["message"].as_str().unwrap();
    for said in ["new working copy", "has not changed since commit"] {
        assert!(message.contains(said), "{said}: {message}");
    }

    // Neither the thread's session nor the base can be continued: the base is
    // forked again, and then the run starts fresh.
    std::fs::write(&gone, "").unwrap();
    let fresh = run().await;
    let said = transcript(&fresh).await;
    let args = last(&said, "ARGS: ");
    assert!(!args.contains("--resume"), "{args}");
    assert_eq!(fresh["thread_forked"], false, "{fresh}");
    let note = fresh["context_note"].as_str().unwrap();
    assert!(note.contains("forking the team's base failed"), "{note}");
    assert!(said.contains("--fork-session"), "{said}");
    w.server.assert_checks().await;
    let _ = stop.send(());
    let _ = task.await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_older_worker_is_given_no_build_and_the_build_says_to_update_it() {
    let w = World::new().await;
    let id = w.start().await;
    let (status, text) = w
        .server
        .call(
            "POST",
            "/api/v1/worker/poll",
            &w.key,
            Some(
                json!({"runs": [], "tools": [{"name": "claude", "status": "ok",
                        "version": "1", "path": "claude", "problem": null,
                        "signed_in": "unknown"}]}),
            ),
        )
        .await;
    assert_eq!(status, 200, "{text}");
    let answer: Value = serde_json::from_str(text.trim()).unwrap();
    assert_eq!(answer["build"], Value::Null, "{answer}");
    let build = w.build(id).await;
    assert_eq!(build["state"], "queued", "{build}");
    assert!(
        build["waiting"].as_str().unwrap().contains("update it"),
        "{build}"
    );
}
