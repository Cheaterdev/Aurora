//! A remote run's working copy, end to end against a real server in this
//! process, with a local git repository standing in for the remote: the
//! clone, the fetch before the next run, the worktree, the report in
//! `started` and `finish`, a repeated finish, a clone that fails, the
//! worker's override of the clone address, the merge hint naming the
//! worker, and that no credential reaches the spec, the events or the
//! transcripts.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use aurora::runner::{RunnerConfig, RunnerOptions};
use aurora_exec::git::Git;
use aurora_store::auth::{self, Principal, Role, Scope};
use aurora_store::workers::{self, Settings};
use aurora_store::{OpenOptions, Store};
use aurora_worker::copies::{self, CopySpec, Made};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const PUBLIC_URL: &str = "http://127.0.0.1:9";
const SECRET: &str = "s3cr3t-never-stored";

struct Server {
    addr: std::net::SocketAddr,
    owner: String,
    store: Store,
    data: PathBuf,
    _stop: oneshot::Sender<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.store.close_blocking();
    }
}

fn owner() -> Principal {
    Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

impl Server {
    async fn start(dir: &Path) -> Server {
        let data = dir.join("data");
        std::fs::create_dir_all(&data).unwrap();
        let store = Store::open_with(
            data.join("test.db"),
            &OpenOptions {
                public_url: Some(PUBLIC_URL.to_string()),
                ..OpenOptions::default()
            },
        )
        .unwrap();
        let owner = store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner')",
                    [],
                )?;
                Ok(auth::create_key(tx, 1, &owner(), 1, "tests", Scope::Write)?.key)
            })
            .await
            .unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let options = RunnerOptions {
            poll_every: Duration::from_millis(100),
            schedule_every: Duration::from_millis(100),
            ..RunnerOptions::default()
        };
        let config = RunnerConfig::for_server(&store, addr, options);
        let runner = aurora::Runner::start(store.clone(), config).await.unwrap();
        aurora::workflow_engine::spawn(store.clone(), runner.clone(), Default::default())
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
        Server {
            addr,
            owner,
            store,
            data,
            _stop: stop,
        }
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        key: &str,
        body: Option<Value>,
    ) -> (u16, String) {
        self.call_with(method, path, key, body, None).await
    }

    async fn call_with(
        &self,
        method: &str,
        path: &str,
        key: &str,
        body: Option<Value>,
        id: Option<&str>,
    ) -> (u16, String) {
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let idem = id.map_or(String::new(), |id| format!("Idempotency-Key: {id}\r\n"));
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {key}\r\n{idem}\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).await.unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (status, body.to_string())
    }

    async fn api(&self, method: &str, path: &str, key: &str, body: Option<Value>) -> Value {
        let (status, text) = self
            .call(method, &format!("/api/v1{path}"), key, body)
            .await;
        assert!(
            (200..300).contains(&status),
            "{method} {path}: {status} {text}"
        );
        serde_json::from_str(text.trim()).unwrap_or(Value::Null)
    }

    async fn owner(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        self.api(method, path, &self.owner, body).await
    }

    /// Project TRK with two issues, a worker agent with the tool `claude`,
    /// and a paired worker that reported it and works in `work`. Returns
    /// (agent id, worker id, worker key).
    async fn world(&self, repo_url: &str, work: &Path) -> (i64, i64, String) {
        self.owner(
            "POST",
            "/projects",
            Some(json!({"key": "TRK", "name": "Tracker"})),
        )
        .await;
        self.owner(
            "POST",
            "/projects/TRK/issue-types",
            Some(json!({"name": "Task"})),
        )
        .await;
        for n in 1..=2 {
            self.owner(
                "POST",
                "/projects/TRK/issues",
                Some(json!({"title": format!("issue {n}")})),
            )
            .await;
        }
        let project = self
            .owner(
                "PATCH",
                "/projects/TRK",
                Some(json!({"repo_url": repo_url})),
            )
            .await;
        assert_eq!(project["repo_url"], repo_url);
        let made = self
            .owner(
                "POST",
                "/agents",
                Some(
                    json!({"name": "remote", "command": "claude", "args": ["-p"],
                            "placement": "worker", "tool": "claude",
                            "projects": ["TRK"], "create_key": true}),
                ),
            )
            .await;
        let agent = made["agent"]["id"].as_i64().unwrap();
        let code = self.owner("POST", "/workers/pairing-codes", None).await["code"]
            .as_str()
            .unwrap()
            .to_string();
        let (status, text) = self
            .call(
                "POST",
                "/api/v1/worker/pair",
                "",
                Some(json!({"code": code, "name": "OFFICE-PC", "version": "0.1.0"})),
            )
            .await;
        assert_eq!(status, 201, "{text}");
        let paired: Value = serde_json::from_str(&text).unwrap();
        let worker = paired["worker"]["id"].as_i64().unwrap();
        let key = paired["key"].as_str().unwrap().to_string();
        let work = work.to_string_lossy().into_owned();
        self.settings(worker, move |s| s.work_dir = Some(work))
            .await;
        (agent, worker, key)
    }

    async fn settings(&self, worker: i64, change: impl FnOnce(&mut Settings) + Send + 'static) {
        self.store
            .write(move |tx| {
                let mut settings = workers::settings(tx, worker)?.settings;
                change(&mut settings);
                workers::update_settings(
                    tx,
                    aurora_store::now_millis(),
                    &owner(),
                    worker,
                    None,
                    &settings,
                )
                .map(drop)
            })
            .await
            .unwrap();
    }

    /// Starts a run of `agent` on issue `number` and claims it; the offer.
    async fn claim(&self, agent: i64, number: i64, key: &str) -> Value {
        let run = self
            .owner(
                "POST",
                &format!("/agents/{agent}/runs"),
                Some(json!({"issue": format!("TRK-{number}")})),
            )
            .await;
        let poll = self
            .api(
                "POST",
                "/worker/poll",
                key,
                Some(
                    json!({"runs": [], "tools": [{"name": "claude", "version": "1.0",
                    "path": "claude", "status": "ok", "signed_in": "unknown"}]}),
                ),
            )
            .await;
        let offer = poll["offer"].clone();
        assert_eq!(offer["run_id"], run["id"], "{poll}");
        offer
    }

    async fn started(&self, key: &str, offer: &Value, made: &Made) -> Value {
        let run = offer["run_id"].as_i64().unwrap();
        self.api(
            "POST",
            &format!("/worker/runs/{run}/started"),
            key,
            Some(json!({"lease_id": offer["lease_id"], "pid": 4242,
                        "worktree": copies::started_report(made)})),
        )
        .await
    }

    async fn finish(&self, key: &str, offer: &Value, body: Value, id: &str) -> (u16, Value) {
        let run = offer["run_id"].as_i64().unwrap();
        let mut body = body;
        body["lease_id"] = offer["lease_id"].clone();
        let (status, text) = self
            .call_with(
                "POST",
                &format!("/api/v1/worker/runs/{run}/finish"),
                key,
                Some(body),
                Some(id),
            )
            .await;
        (
            status,
            serde_json::from_str(text.trim()).unwrap_or(Value::Null),
        )
    }

    async fn run(&self, id: i64) -> Value {
        self.owner("GET", &format!("/runs/{id}"), None).await
    }

    async fn assert_checks(&self) {
        let report = self
            .store
            .read(|c| Ok(aurora_store::invariants::check(c)))
            .await
            .unwrap();
        assert!(report.ok(), "failed checks: {:#?}", report.failed());
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .expect("git runs");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// A repository with one commit on `main`, standing in for the remote.
fn origin(dir: &Path) -> PathBuf {
    let repo = dir.join("origin");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "--quiet", "-b", "main"]);
    git(&repo, &["config", "user.email", "tests@example.test"]);
    git(&repo, &["config", "user.name", "tests"]);
    commit(&repo, "README.md", "hello\n", "first");
    repo
}

fn commit(repo: &Path, file: &str, text: &str, message: &str) -> String {
    std::fs::write(repo.join(file), text).unwrap();
    git(repo, &["add", "."]);
    git(
        repo,
        &[
            "-c",
            "user.email=tests@example.test",
            "-c",
            "user.name=tests",
            "commit",
            "--quiet",
            "-m",
            message,
        ],
    );
    git(repo, &["rev-parse", "HEAD"])
}

fn sync_git() -> Git {
    Git::system().with_timeout(Duration::from_secs(120))
}

#[tokio::test(flavor = "multi_thread")]
async fn a_remote_run_works_in_the_workers_clone_and_reports_what_it_kept() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let first_commit = git(&origin, &["rev-parse", "HEAD"]);
    let work = dir.path().join("work");
    let url = origin.to_string_lossy().into_owned();
    let server = Server::start(dir.path()).await;
    let (agent, _, key) = server.world(&url, &work).await;

    // The spec names the clone address and the run's branch.
    let offer = server.claim(agent, 1, &key).await;
    let run = offer["run_id"].as_i64().unwrap();
    assert_eq!(offer["clone_url"], url.as_str());
    assert_eq!(offer["branch"], format!("aurora/TRK-1-run{run}"));
    assert_eq!(offer["base_branch"], Value::Null);
    let spec = CopySpec::from_spec(&offer).expect("a copy is asked for");

    // The worker clones and makes the worktree.
    let made = copies::make(&Git::system(), &sync_git(), &work, &spec)
        .await
        .unwrap();
    assert_eq!(made.path, work.join("worktrees").join(run.to_string()));
    assert_eq!(made.base.name, "main");
    assert_eq!(made.base.commit, first_commit);
    assert!(made.path.join("README.md").exists());
    assert!(work.join("repos").join("TRK").join(".git").exists());

    let started = server.started(&key, &offer, &made).await;
    assert_eq!(started["changed"], true, "{started}");
    let shown = server.run(run).await;
    assert_eq!(shown["status"], "running");
    assert_eq!(shown["base_ref"], "main");
    assert_eq!(shown["base_commit"], first_commit.as_str());
    assert_eq!(shown["worktree_path"], made.path.to_string_lossy().as_ref());

    // The agent commits one change and leaves one file uncommitted.
    git(&made.path, &["config", "user.email", "agent@example.test"]);
    git(&made.path, &["config", "user.name", "agent"]);
    commit(&made.path, "done.txt", "work\n", "the agent's work");
    std::fs::write(made.path.join("notes.txt"), "draft\n").unwrap();

    let report = copies::end_report(&Git::system(), &made).await;
    assert_eq!(report["state"], "kept", "{report}");
    assert_eq!(report["ahead"], 1);
    let body = json!({"end": "exited", "exit_code": 0, "worktree": report});
    let (status, answer) = server
        .finish(&key, &offer, body.clone(), "finish-request-0001")
        .await;
    assert_eq!(status, 200, "{answer}");
    assert_eq!(answer["changed"], true);
    let shown = server.run(run).await;
    assert_eq!(shown["status"], "succeeded", "{shown}");
    assert_eq!(shown["worktree_state"], "kept");
    assert_eq!(shown["has_changes"], true);
    assert_eq!(shown["ahead"], 1);
    assert_eq!(shown["changed_files"], 1);
    assert!(made.path.exists(), "a copy with changes is kept");

    // A repeat of finish, with and without its request id, changes nothing.
    let (status, again) = server
        .finish(&key, &offer, body.clone(), "finish-request-0001")
        .await;
    assert_eq!((status, &again["changed"]), (200, &json!(true)), "{again}");
    let (status, again) = server
        .finish(&key, &offer, body, "finish-request-0002")
        .await;
    assert_eq!((status, &again["changed"]), (200, &json!(false)), "{again}");
    assert_eq!(server.run(run).await["worktree_state"], "kept");

    // The merge hint names the worker and the folder on its machine.
    let (status, page) = server
        .call("GET", &format!("/p/TRK/runs/{run}"), &server.owner, None)
        .await;
    assert_eq!(status, 200);
    assert!(page.contains("merge-hint-worker"), "no worker hint");
    assert!(page.contains("OFFICE-PC"));
    let folder = made.path.to_string_lossy();
    assert!(page.contains(folder.as_ref()), "the folder is named");
    assert!(page.contains("git fetch"), "the fetch is shown");

    // Nothing was pushed: the remote has no run branch.
    let remote_branches = git(&origin, &["branch", "--list", "aurora/*"]);
    assert_eq!(remote_branches, "");
    server.assert_checks().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_next_run_fetches_and_a_clean_copy_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let work = dir.path().join("work");
    let url = origin.to_string_lossy().into_owned();
    let server = Server::start(dir.path()).await;
    let (agent, _, key) = server.world(&url, &work).await;

    let offer = server.claim(agent, 1, &key).await;
    let spec = CopySpec::from_spec(&offer).unwrap();
    let made = copies::make(&Git::system(), &sync_git(), &work, &spec)
        .await
        .unwrap();
    server.started(&key, &offer, &made).await;
    // The agent changed nothing: the copy and its branch go.
    let report = copies::end_report(&Git::system(), &made).await;
    assert_eq!(report["state"], "removed", "{report}");
    let (status, answer) = server
        .finish(
            &key,
            &offer,
            json!({"end": "exited", "exit_code": 0, "worktree": report}),
            "finish-clean-0001",
        )
        .await;
    assert_eq!(status, 200, "{answer}");
    let first = server.run(offer["run_id"].as_i64().unwrap()).await;
    assert_eq!(first["worktree_state"], "removed");
    assert!(!made.path.exists());
    let clone = work.join("repos").join("TRK");
    assert_eq!(git(&clone, &["branch", "--list", "aurora/*"]), "");

    // The remote moves on; the next run starts from its new commit.
    let newer = commit(&origin, "later.txt", "later\n", "second");
    let offer = server.claim(agent, 2, &key).await;
    let spec = CopySpec::from_spec(&offer).unwrap();
    let made = copies::make(&Git::system(), &sync_git(), &work, &spec)
        .await
        .unwrap();
    assert_eq!(made.base.commit, newer);
    assert!(made.path.join("later.txt").exists());
    server.started(&key, &offer, &made).await;
    assert_eq!(
        server.run(offer["run_id"].as_i64().unwrap()).await["base_commit"],
        newer.as_str()
    );
    server.assert_checks().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_clone_is_a_failed_run_with_a_reason() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let missing = dir.path().join("no-such-repository");
    let url = missing.to_string_lossy().into_owned();
    let server = Server::start(dir.path()).await;
    let (agent, _, key) = server.world(&url, &work).await;

    let offer = server.claim(agent, 1, &key).await;
    let run = offer["run_id"].as_i64().unwrap();
    let spec = CopySpec::from_spec(&offer).unwrap();
    let why = copies::make(&Git::system(), &sync_git(), &work, &spec)
        .await
        .unwrap_err();
    assert!(why.starts_with("could not clone or fetch"), "{why}");
    assert!(
        !work.join("repos").join("TRK").exists(),
        "no half-made clone"
    );
    assert!(!work.join("repos").join("TRK.partial").exists());

    let body = json!({"end": "working_copy_failed", "error": why,
                      "worktree": copies::failed_report(&why)});
    let (status, answer) = server
        .finish(&key, &offer, body, "finish-failed-0001")
        .await;
    assert_eq!(status, 200, "{answer}");
    let shown = server.run(run).await;
    assert_eq!(shown["status"], "failed", "{shown}");
    let error = shown["error"].as_str().unwrap();
    assert!(
        error.starts_with("the worker could not make the working copy: could not clone or fetch"),
        "{error}"
    );
    assert_eq!(shown["worktree_state"], "none");
    server.assert_checks().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_workers_own_clone_address_wins_over_the_projects() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let work = dir.path().join("work");
    let server = Server::start(dir.path()).await;
    let (agent, worker, key) = server
        .world("https://example.test/unreachable.git", &work)
        .await;
    let url = origin.to_string_lossy().into_owned();
    let mine = url.clone();
    server
        .settings(worker, move |s| {
            s.clone_urls.insert("TRK".into(), mine);
        })
        .await;
    let offer = server.claim(agent, 1, &key).await;
    assert_eq!(offer["clone_url"], url.as_str());
    let spec = CopySpec::from_spec(&offer).unwrap();
    let made = copies::make(&Git::system(), &sync_git(), &work, &spec)
        .await
        .unwrap();
    server.started(&key, &offer, &made).await;
    let report = copies::end_report(&Git::system(), &made).await;
    let (status, _) = server
        .finish(
            &key,
            &offer,
            json!({"end": "exited", "exit_code": 0, "worktree": report}),
            "finish-own-0001",
        )
        .await;
    assert_eq!(status, 200);

    // A run of a project without any clone address gets no working copy.
    server
        .owner("PATCH", "/projects/TRK", Some(json!({"repo_url": null})))
        .await;
    server
        .settings(worker, |s| {
            s.clone_urls.clear();
        })
        .await;
    let offer = server.claim(agent, 2, &key).await;
    assert_eq!(offer["clone_url"], Value::Null);
    assert_eq!(offer["branch"], Value::Null);
    assert_eq!(CopySpec::from_spec(&offer), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn no_credential_reaches_the_spec_the_events_or_the_transcripts() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let server = Server::start(dir.path()).await;
    let (agent, worker, key) = server
        .world("https://git@example.test/team/repo.git", &work)
        .await;

    // An address with a password or a token is refused, for the project
    // and for a worker's override.
    for bad in [
        format!("https://user:{SECRET}@example.test/repo.git"),
        format!("https://example.test/repo.git?private_token={SECRET}"),
    ] {
        let (status, text) = server
            .call(
                "PATCH",
                "/api/v1/projects/TRK",
                &server.owner,
                Some(json!({"repo_url": bad})),
            )
            .await;
        assert_eq!(status, 422, "{bad}: {text}");
        let refused = server
            .store
            .write(move |tx| {
                let mut settings = workers::settings(tx, worker)?.settings;
                settings.clone_urls.insert("TRK".into(), bad);
                workers::update_settings(
                    tx,
                    aurora_store::now_millis(),
                    &owner(),
                    worker,
                    None,
                    &settings,
                )
                .map(drop)
            })
            .await;
        assert!(refused.is_err());
    }

    // A whole run: claim, start, output, finish.
    let offer = server.claim(agent, 1, &key).await;
    let run = offer["run_id"].as_i64().unwrap();
    assert_eq!(offer["clone_url"], "https://git@example.test/team/repo.git");
    let lease = offer["lease_id"].clone();
    server
        .api(
            "POST",
            &format!("/worker/runs/{run}/started"),
            &key,
            Some(json!({"lease_id": lease, "pid": 4242})),
        )
        .await;
    server
        .api(
            "POST",
            &format!("/worker/runs/{run}/output"),
            &key,
            Some(json!({"lease_id": lease, "offset": 0, "stream": "o", "data": "working\n"})),
        )
        .await;
    let (status, _) = server
        .finish(
            &key,
            &offer,
            json!({"end": "exited", "exit_code": 0}),
            "finish-cred-0001",
        )
        .await;
    assert_eq!(status, 200);

    // The secret is nowhere: not in the spec, any event or setting, nor a
    // transcript.
    assert!(!offer.to_string().contains(SECRET));
    let stored: Vec<String> = server
        .store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT payload_json FROM event
                 UNION ALL SELECT settings_json FROM worker_settings
                 UNION ALL SELECT COALESCE(repo_url, '') FROM project",
            )?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .unwrap();
    assert!(!stored.is_empty());
    for text in &stored {
        assert!(!text.contains(SECRET), "{text}");
    }
    let transcripts = server.data.join("transcripts");
    let mut seen = 0;
    for entry in std::fs::read_dir(&transcripts).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        assert!(!String::from_utf8_lossy(&bytes).contains(SECRET));
        seen += 1;
    }
    assert!(seen > 0, "the run's transcript exists");
}

/// Gives the project a repository on the server (`origin` itself) and adds
/// the agent `local`, a fake that commits in its working copy; its id.
async fn server_agent(server: &Server, origin: &Path) -> i64 {
    server
        .owner(
            "PATCH",
            "/projects/TRK",
            Some(json!({"repo_path": origin.to_string_lossy(), "base_branch": "main"})),
        )
        .await;
    server
        .owner(
            "POST",
            "/agents",
            Some(
                json!({"name": "local", "command": "git", "projects": ["TRK"],
                        "args": ["-c", "alias.work=!git commit --quiet --allow-empty -m 'server work' && echo FINISHED", "work"]}),
            ),
        )
        .await["id"]
        .as_i64()
        .unwrap()
}

async fn start_run(server: &Server, agent: i64, fresh: bool) -> i64 {
    server
        .owner(
            "POST",
            &format!("/agents/{agent}/runs"),
            Some(json!({"issue": "TRK-1", "fresh": fresh})),
        )
        .await["id"]
        .as_i64()
        .unwrap()
}

async fn ended(server: &Server, run: i64) -> Value {
    for _ in 0..600 {
        let shown = server.run(run).await;
        if ["succeeded", "failed", "canceled"].contains(&shown["status"].as_str().unwrap()) {
            return shown;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("run {run} did not end: {}", server.run(run).await);
}

/// Waits for the first run made after `run`.
async fn next_run(server: &Server, run: i64) -> i64 {
    for _ in 0..600 {
        let next: Option<i64> = server
            .store
            .read(move |c| {
                Ok(
                    c.query_row("SELECT MIN(id) FROM run WHERE id > ?1", [run], |row| {
                        row.get(0)
                    })?,
                )
            })
            .await
            .unwrap();
        if let Some(next) = next {
            return next;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("no run followed run {run}");
}

/// Polls as a current worker does (`current`) or as one from before runs
/// could start at a revision.
async fn poll(server: &Server, key: &str, current: bool) -> Value {
    let mut body = json!({"runs": [], "tools": [{"name": "claude", "version": "1.0",
        "path": "claude", "status": "ok", "signed_in": "unknown"}]});
    if current {
        body["starts_at_revision"] = json!(true);
    }
    server.api("POST", "/worker/poll", key, Some(body)).await["offer"].clone()
}

async fn offered(server: &Server, key: &str) -> Value {
    for _ in 0..600 {
        let offer = poll(server, key, true).await;
        if !offer.is_null() {
            return offer;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let runs = server.owner("GET", "/runs", None).await;
    let firings: Vec<String> = server
        .store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT link_key || ' ' || state || ' ' || COALESCE(reason, '') FROM workflow_firing",
            )?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .unwrap();
    panic!("no run was offered: {runs}\n{firings:?}");
}

async fn make(work: &Path, offer: &Value) -> Result<Made, String> {
    let spec = CopySpec::from_spec(offer).expect("a copy is asked for");
    copies::make(&Git::system(), &sync_git(), work, &spec).await
}

/// The fake agent of the worker: one commit.
fn agent_commit(made: &Made, file: &str) -> String {
    git(&made.path, &["config", "user.email", "agent@example.test"]);
    git(&made.path, &["config", "user.name", "agent"]);
    commit(&made.path, file, "work\n", "worker work")
}

async fn report_end(server: &Server, key: &str, offer: &Value, made: &Made) {
    let report = copies::end_report(&Git::system(), made).await;
    let (status, answer) = server
        .finish(
            key,
            offer,
            json!({"end": "exited", "exit_code": 0, "worktree": report}),
            &format!("finish-hand-{}", offer["run_id"]),
        )
        .await;
    assert_eq!(status, 200, "{answer}");
}

/// What a person does: brings a run's branch from a worker's clone to the
/// repository both can reach.
fn bring(origin: &Path, work: &Path, offer: &Value) {
    let clone = work.join("repos").join("TRK");
    let branch = offer["branch"].as_str().unwrap();
    git(
        origin,
        &[
            "fetch",
            "--quiet",
            &clone.to_string_lossy(),
            &format!("{branch}:{branch}"),
        ],
    );
}

fn tip(origin: &Path, run: i64) -> String {
    git(origin, &["rev-parse", &format!("aurora/TRK-1-run{run}")])
}

#[tokio::test(flavor = "multi_thread")]
async fn rework_goes_from_the_server_to_a_worker_and_back() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let base = git(&origin, &["rev-parse", "HEAD"]);
    let work = dir.path().join("work");
    let url = origin.to_string_lossy().into_owned();
    let server = Server::start(dir.path()).await;
    let (remote, _, key) = server.world(&url, &work).await;
    let local = server_agent(&server, &origin).await;

    let first = start_run(&server, local, false).await;
    assert_eq!(ended(&server, first).await["status"], "succeeded");
    let made_here = tip(&origin, first);

    // An older worker is not given the run; it would start from the base.
    let run = start_run(&server, remote, false).await;
    assert_eq!(poll(&server, &key, false).await, Value::Null);
    let queue = server.owner("GET", "/queue", None).await;
    let reason = queue["queued"][0]["reason"].as_str().unwrap();
    assert!(
        reason.contains("OFFICE-PC is too old"),
        "{reason} ({queue})"
    );

    // The server's work reaches the worker.
    let offer = offered(&server, &key).await;
    assert_eq!(offer["run_id"], run);
    assert_eq!(offer["start"]["revision"], made_here.as_str());
    assert_eq!(offer["start"]["worker"], Value::Null);
    let message = offer["message"].as_str().unwrap();
    assert!(
        message.contains("continues from its newest revision"),
        "{message}"
    );
    let made = make(&work, &offer).await.unwrap();
    assert_eq!(git(&made.path, &["rev-parse", "HEAD"]), made_here);
    assert_eq!(made.base.commit, base, "measured from the card's base");
    server.started(&key, &offer, &made).await;
    let made_there = agent_commit(&made, "there.txt");
    report_end(&server, &key, &offer, &made).await;
    assert_eq!(server.run(run).await["continues_run"], first);

    // The worker's commit is not on the server: the run says so and fails.
    let stuck = start_run(&server, local, false).await;
    let stuck = ended(&server, stuck).await;
    assert_eq!(stuck["status"], "failed", "{stuck}");
    let error = stuck["error"].as_str().unwrap();
    assert!(error.contains("made on worker OFFICE-PC"), "{error}");

    // Brought over, the server goes on from it.
    bring(&origin, &work, &offer);
    let back = start_run(&server, local, false).await;
    assert_eq!(ended(&server, back).await["status"], "succeeded");
    assert_eq!(
        git(&origin, &["rev-parse", &format!("{}^", tip(&origin, back))]),
        made_there
    );

    // Start fresh takes nothing over.
    start_run(&server, remote, true).await;
    let offer = offered(&server, &key).await;
    assert_eq!(offer["start"], Value::Null);
    let made = make(&work, &offer).await.unwrap();
    assert_eq!(made.base.commit, base);
    server.assert_checks().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_revision_only_one_worker_holds_is_never_replaced_by_the_base() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let work = dir.path().join("work");
    let url = origin.to_string_lossy().into_owned();
    let server = Server::start(dir.path()).await;
    let (remote, _, key) = server.world(&url, &work).await;

    start_run(&server, remote, false).await;
    let offer = offered(&server, &key).await;
    assert_eq!(offer["start"], Value::Null);
    let made = make(&work, &offer).await.unwrap();
    server.started(&key, &offer, &made).await;
    let held = agent_commit(&made, "held.txt");
    report_end(&server, &key, &offer, &made).await;

    // Rework on the same machine finds it in its own clone.
    start_run(&server, remote, false).await;
    let offer = offered(&server, &key).await;
    assert_eq!(offer["start"]["worker"], "OFFICE-PC");

    // Another machine has no way to get it.
    let why = make(&dir.path().join("elsewhere"), &offer)
        .await
        .unwrap_err();
    assert!(why.contains("on worker OFFICE-PC"), "{why}");
    assert!(why.contains("neither in this worker's clone"), "{why}");

    let made = make(&work, &offer).await.unwrap();
    assert_eq!(git(&made.path, &["rev-parse", "HEAD"]), held);
    server.assert_checks().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_workflow_hands_work_to_a_worker_and_back() {
    let dir = tempfile::tempdir().unwrap();
    let origin = origin(dir.path());
    let work = dir.path().join("work");
    let url = origin.to_string_lossy().into_owned();
    let server = Server::start(dir.path()).await;
    let (_, _, key) = server.world(&url, &work).await;
    server_agent(&server, &origin).await;
    let link = |key: &str, from: &str, to: &str| {
        json!({"key": key, "from": from, "to": to, "on": "run.finished",
               "condition": {"field": "run_outcome", "op": "eq", "value": "success"},
               "action": {"kind": "start_node"}, "settle_seconds": 0})
    };
    server
        .owner(
            "POST",
            "/projects/TRK/workflows",
            Some(json!({"definition": {
                "name": "chain",
                "budget": {"max_runs_per_day": 5},
                "nodes": [
                    {"key": "build", "role": "build", "agent": "local"},
                    {"key": "check", "role": "check", "agent": "remote"},
                    {"key": "finish", "role": "finish", "agent": "local"},
                ],
                "links": [
                    {"key": "start", "on": "issue.created", "action": {"kind": "start_node"},
                     "to": "build", "settle_seconds": 0},
                    link("then-check", "build", "check"),
                    link("then-finish", "check", "finish"),
                ],
            }})),
        )
        .await;
    server
        .owner("POST", "/projects/TRK/workflows/chain/enable", None)
        .await;
    let card = server
        .owner(
            "POST",
            "/projects/TRK/issues",
            Some(json!({"title": "new"})),
        )
        .await;
    let number = card["number"].as_i64().unwrap();

    let offer = offered(&server, &key).await;
    let built = offer["start"]["revision"].as_str().unwrap().to_string();
    let made = make(&work, &offer).await.unwrap();
    assert_eq!(git(&made.path, &["rev-parse", "HEAD"]), built);
    server.started(&key, &offer, &made).await;
    let checked = agent_commit(&made, "checked.txt");
    bring(&origin, &work, &offer);
    server
        .api(
            "POST",
            &format!("/worker/runs/{}/output", offer["run_id"]),
            &key,
            Some(
                json!({"lease_id": offer["lease_id"], "offset": 0, "stream": "o",
                        "data": "FINISHED
"}),
            ),
        )
        .await;
    report_end(&server, &key, &offer, &made).await;

    let run = next_run(&server, offer["run_id"].as_i64().unwrap()).await;
    assert_eq!(ended(&server, run).await["status"], "succeeded");
    assert_eq!(
        git(
            &origin,
            &["rev-parse", &format!("aurora/TRK-{number}-run{run}^")]
        ),
        checked,
        "the server's step goes on from the worker's commit"
    );
    server.assert_checks().await;
}
