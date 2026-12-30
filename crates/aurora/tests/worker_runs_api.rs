//! Remote runs over HTTP, in process with a runner: placement and tool in the
//! agent API, the worker routes (wrong key kind, foreign worker, repeats),
//! the long poll (answers and timeouts), a cancel through the poll, the lease
//! reaper, start-up with a leased run and the queue's `worker` reason; the
//! output a worker streams (placed by offset, shown live, capped, and read
//! for the reported cost).

use std::path::PathBuf;
use std::time::{Duration, Instant};

use aurora::runner::{RunnerConfig, RunnerOptions};
use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::workers::{self, Settings};
use aurora_store::{OpenOptions, Store};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;

const PUBLIC_URL: &str = "http://127.0.0.1:9";

struct Reply {
    status: u16,
    head: String,
    body: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(self.body.trim())
            .unwrap_or_else(|_| panic!("not JSON: {} {}", self.status, self.body))
    }

    fn replayed(&self) -> bool {
        self.head.contains("idempotent-replay: true")
    }
}

struct Server {
    addr: std::net::SocketAddr,
    owner: String,
    store: Store,
    stop: Option<oneshot::Sender<()>>,
    done: Option<tokio::task::JoinHandle<anyhow::Result<()>>>,
}

fn open(db: &std::path::Path, public_url: Option<&str>) -> Store {
    Store::open_with(
        db,
        &OpenOptions {
            public_url: public_url.map(str::to_string),
            ..OpenOptions::default()
        },
    )
    .unwrap()
}

impl Server {
    async fn start(db: &std::path::Path, public_url: Option<&str>, fresh: bool) -> Server {
        Server::start_capped(db, public_url, fresh, None).await
    }

    /// `cap`: the transcript size cap, when not the default.
    async fn start_capped(
        db: &std::path::Path,
        public_url: Option<&str>,
        fresh: bool,
        cap: Option<u64>,
    ) -> Server {
        let store = open(db, public_url);
        let owner = if fresh {
            common::owner_key(&store).await
        } else {
            "aur_integration_tests_only_not_a_secret".to_string()
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let options = RunnerOptions {
            poll_every: Duration::from_millis(100),
            schedule_every: Duration::from_millis(100),
            ..RunnerOptions::default()
        };
        let mut config = RunnerConfig::for_server(&store, addr, options);
        if let Some(cap) = cap {
            config.transcript_max_bytes = cap;
        }
        let runner = aurora::Runner::start(store.clone(), config).await.unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        let done = tokio::spawn(aurora::serve_with(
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
            stop: Some(stop),
            done: Some(done),
        }
    }

    async fn shutdown(&mut self) {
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

    async fn call(
        &self,
        method: &str,
        path: &str,
        key: &str,
        body: Option<Value>,
        id: Option<&str>,
    ) -> Reply {
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let idem = id.map_or(String::new(), |id| format!("Idempotency-Key: {id}\r\n"));
        let request = format!(
            "{method} /api/v1{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {key}\r\n{idem}\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).await.unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        Reply {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            head: head.to_ascii_lowercase(),
            body: body.to_string(),
        }
    }

    async fn owner(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let reply = self.call(method, path, &self.owner, body, None).await;
        assert!(
            (200..300).contains(&reply.status),
            "{method} {path}: {} {}",
            reply.status,
            reply.body
        );
        serde_json::from_str(reply.body.trim()).unwrap_or(Value::Null)
    }

    /// Project TRK with issues 1 to 3 and the agent `remote` placed on a
    /// worker with the tool `claude`. Returns (agent id, agent key).
    async fn world(&self) -> (i64, String) {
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
        for n in 1..=3 {
            self.owner(
                "POST",
                "/projects/TRK/issues",
                Some(json!({"title": format!("issue {n}")})),
            )
            .await;
        }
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
        assert_eq!(made["agent"]["placement"], "worker");
        assert_eq!(made["agent"]["tool"], "claude");
        (
            made["agent"]["id"].as_i64().unwrap(),
            made["key"].as_str().unwrap().to_string(),
        )
    }

    /// Pairs a worker; returns (worker id, worker key).
    async fn worker(&self, name: &str) -> (i64, String) {
        let code = self.owner("POST", "/workers/pairing-codes", None).await["code"]
            .as_str()
            .unwrap()
            .to_string();
        let reply = self
            .call(
                "POST",
                "/worker/pair",
                "",
                Some(json!({"code": code, "name": name, "version": "0.1.0"})),
                None,
            )
            .await;
        assert_eq!(reply.status, 201, "{}", reply.body);
        let made = reply.json();
        (
            made["worker"]["id"].as_i64().unwrap(),
            made["key"].as_str().unwrap().to_string(),
        )
    }

    async fn start_run(&self, agent: i64, number: i64) -> i64 {
        let run = self
            .owner(
                "POST",
                &format!("/agents/{agent}/runs"),
                Some(json!({"issue": format!("TRK-{number}")})),
            )
            .await;
        assert_eq!(run["status"], "queued", "{run}");
        run["id"].as_i64().unwrap()
    }

    async fn run(&self, id: i64) -> Value {
        self.owner("GET", &format!("/runs/{id}"), None).await
    }

    async fn poll(&self, key: &str, body: Value, id: Option<&str>) -> Reply {
        self.call("POST", "/worker/poll", key, Some(body), id).await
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

    async fn queue_entry(&self, run: i64) -> Value {
        let queue = self.owner("GET", "/queue", None).await;
        queue["queued"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["run_id"] == run)
            .cloned()
            .unwrap_or_else(|| panic!("run {run} is not queued: {queue}"))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.store.close_blocking();
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

fn owner() -> Principal {
    Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

fn tools() -> Value {
    json!([{"name": "claude", "version": "1.0", "path": "claude", "status": "ok",
            "signed_in": "unknown"}])
}

fn held(run: i64, lease: &str) -> Value {
    json!({"runs": [{"run_id": run, "lease_id": lease}]})
}

fn db() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("test.db");
    (dir, db)
}

#[tokio::test]
async fn placement_and_tool_in_the_agent_api() {
    let (_dir, db) = db();
    let server = Server::start(&db, Some(PUBLIC_URL), true).await;
    let (agent, _) = server.world().await;
    let got = server.owner("GET", &format!("/agents/{agent}"), None).await;
    assert_eq!(got["placement"], "worker");
    assert_eq!(got["tool"], "claude");
    let listed = server.owner("GET", "/agents", None).await;
    assert_eq!(listed[0]["placement"], "worker");

    // A worker agent needs a tool; an unknown placement is refused.
    let reply = server
        .call(
            "PATCH",
            &format!("/agents/{agent}"),
            &server.owner,
            Some(json!({"tool": null})),
            None,
        )
        .await;
    assert_eq!(reply.status, 422, "{}", reply.body);
    let reply = server
        .call(
            "PATCH",
            &format!("/agents/{agent}"),
            &server.owner,
            Some(json!({"placement": "moon"})),
            None,
        )
        .await;
    assert_eq!(reply.status, 422, "{}", reply.body);
    let back = server
        .owner(
            "PATCH",
            &format!("/agents/{agent}"),
            Some(json!({"placement": "server"})),
        )
        .await;
    assert_eq!(back["placement"], "server");
    let made = server
        .owner(
            "POST",
            "/agents",
            Some(json!({"name": "local", "command": "claude", "projects": ["TRK"]})),
        )
        .await;
    assert_eq!(made["placement"], "server");
    assert_eq!(made["tool"], Value::Null);
}

#[tokio::test]
async fn the_worker_routes_take_only_a_worker_key() {
    let (_dir, db) = db();
    let server = Server::start(&db, Some(PUBLIC_URL), true).await;
    let (_, agent_key) = server.world().await;
    for key in [server.owner.as_str(), agent_key.as_str()] {
        for (path, body) in [
            ("/worker/poll", json!({"runs": []})),
            ("/worker/runs/1/started", json!({"lease_id": "x", "pid": 1})),
            (
                "/worker/runs/1/finish",
                json!({"lease_id": "x", "end": "exited", "exit_code": 0}),
            ),
        ] {
            let reply = server.call("POST", path, key, Some(body), None).await;
            assert_eq!(reply.status, 403, "{path}: {}", reply.body);
        }
    }
    let reply = server
        .call("POST", "/worker/poll", "", Some(json!({})), None)
        .await;
    assert_eq!(reply.status, 401, "{}", reply.body);
}

#[tokio::test]
async fn a_worker_claims_starts_and_finishes_a_run() {
    let (_dir, db) = db();
    let server = Server::start(&db, Some(PUBLIC_URL), true).await;
    let (agent, _) = server.world().await;
    let (worker, key) = server.worker("OFFICE-PC").await;
    let (_, other) = server.worker("NAS").await;
    let run = server.start_run(agent, 1).await;

    // The local runner leaves it queued, and the queue says why.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(server.run(run).await["status"], "queued");
    let entry = server.queue_entry(run).await;
    assert_eq!(entry["waiting_on"], "worker");
    assert_eq!(entry["reason"], "no worker has claude");

    // The first poll reports the tools and claims the run.
    let first = server
        .poll(
            &key,
            json!({"runs": [], "tools": tools()}),
            Some("poll-request-0001"),
        )
        .await;
    assert_eq!(first.status, 200, "{}", first.body);
    assert!(first.head.contains("cache-control: no-store"));
    let answer = first.json();
    assert_eq!(answer["settings"]["version"], 1);
    let offer = &answer["offer"];
    assert_eq!(offer["run_id"], run, "{answer}");
    assert_eq!(offer["issue"], "TRK-1");
    assert_eq!(offer["tool"], "claude");
    assert_eq!(offer["args"], json!(["-p"]));
    assert_eq!(offer["server_url"], PUBLIC_URL);
    assert!(
        offer["message"].as_str().unwrap().contains("TRK-1"),
        "{offer}"
    );
    let run_key = offer["key"].as_str().unwrap().to_string();
    assert!(run_key.starts_with("aur_"));
    let lease = offer["lease_id"].as_str().unwrap().to_string();
    let detail = server.run(run).await;
    assert_eq!(detail["status"], "starting");
    assert_eq!(detail["worker_id"], worker);

    // The same request id: the same answer, without the spec or the key.
    let again = server
        .poll(
            &key,
            json!({"runs": [], "tools": tools()}),
            Some("poll-request-0001"),
        )
        .await;
    assert_eq!(again.status, 200, "{}", again.body);
    assert!(again.replayed());
    let replay = again.json();
    assert_eq!(replay["offer"]["run_id"], run);
    assert_eq!(replay["offer"]["lease_id"], lease.as_str());
    assert_eq!(replay["offer"]["replayed"], true);
    assert!(!again.body.contains(&run_key));
    let stored: i64 = server
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM request_log WHERE response_body LIKE '%aur\\_%' ESCAPE '\\'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(stored, 0, "no key is kept for replays");

    // Another worker, or the wrong lease, cannot report on it.
    let path = format!("/worker/runs/{run}/started");
    let foreign = server
        .call(
            "POST",
            &path,
            &other,
            Some(json!({"lease_id": lease, "pid": 42})),
            None,
        )
        .await;
    assert_eq!(foreign.status, 409, "{}", foreign.body);
    let wrong = server
        .call(
            "POST",
            &path,
            &key,
            Some(json!({"lease_id": "nope", "pid": 42})),
            None,
        )
        .await;
    assert_eq!(wrong.status, 409, "{}", wrong.body);
    let bad = server
        .call(
            "POST",
            &path,
            &key,
            Some(json!({"lease_id": lease, "pid": 0})),
            None,
        )
        .await;
    assert_eq!(bad.status, 422, "{}", bad.body);

    // Started, twice.
    let body = json!({"lease_id": lease, "pid": 4242});
    let started = server
        .call(
            "POST",
            &path,
            &key,
            Some(body.clone()),
            Some("started-0001"),
        )
        .await;
    assert_eq!(started.status, 200, "{}", started.body);
    assert_eq!(started.json()["changed"], true);
    assert_eq!(started.json()["run"]["status"], "running");
    let replay = server
        .call(
            "POST",
            &path,
            &key,
            Some(body.clone()),
            Some("started-0001"),
        )
        .await;
    assert!(replay.replayed());
    assert_eq!(replay.json()["changed"], true);
    let repeat = server.call("POST", &path, &key, Some(body), None).await;
    assert_eq!(repeat.status, 200, "{}", repeat.body);
    assert_eq!(repeat.json()["changed"], false);

    // A poll that lists it renews the lease.
    let beat = server.poll(&key, held(run, &lease), None).await.json();
    assert_eq!(beat["renewed"], json!([run]));
    assert_eq!(beat["abandon"], json!([]));
    assert_eq!(beat["offer"], Value::Null);

    // Finish: another worker is refused; the holder's report ends the run,
    // and a repeat changes nothing.
    let path = format!("/worker/runs/{run}/finish");
    let body = json!({"lease_id": lease, "end": "exited", "exit_code": 0});
    let foreign = server
        .call("POST", &path, &other, Some(body.clone()), None)
        .await;
    assert_eq!(foreign.status, 409, "{}", foreign.body);
    let done = server
        .call("POST", &path, &key, Some(body.clone()), Some("finish-0001"))
        .await;
    assert_eq!(done.status, 200, "{}", done.body);
    assert_eq!(done.json()["changed"], true);
    assert_eq!(done.json()["run"]["status"], "succeeded");
    let replay = server
        .call("POST", &path, &key, Some(body.clone()), Some("finish-0001"))
        .await;
    assert!(replay.replayed());
    let repeat = server.call("POST", &path, &key, Some(body), None).await;
    assert_eq!(repeat.status, 200, "{}", repeat.body);
    assert_eq!(repeat.json()["changed"], false);
    let finished: i64 = server
        .store
        .read(move |c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM event WHERE kind = 'run.finished' AND entity_id = ?1",
                [run],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(finished, 1);

    // The run's key is revoked; the poll now says to abandon it.
    let me = server.call("GET", "/auth/me", &run_key, None, None).await;
    assert_eq!(me.status, 401, "{}", me.body);
    let beat = server.poll(&key, held(run, &lease), None).await.json();
    assert_eq!(beat["abandon"], json!([run]));
}

#[tokio::test]
async fn the_long_poll_waits_answers_and_times_out() {
    let (_dir, db) = db();
    let server = Server::start(&db, Some(PUBLIC_URL), true).await;
    let (agent, _) = server.world().await;
    let (_, key) = server.worker("OFFICE-PC").await;
    server
        .poll(&key, json!({"runs": [], "tools": tools()}), None)
        .await;

    // Nothing to claim: the answer comes when the time is up.
    let started = Instant::now();
    let empty = server
        .poll(
            &key,
            json!({"runs": [], "wait_secs": 2}),
            Some("long-poll-0001"),
        )
        .await;
    let took = started.elapsed();
    assert_eq!(empty.status, 200, "{}", empty.body);
    assert_eq!(empty.json()["offer"], Value::Null);
    assert!(took >= Duration::from_millis(1900), "{took:?}");
    assert!(took < Duration::from_secs(10), "{took:?}");
    // The id was recorded once, by the answering pass.
    let again = server
        .poll(
            &key,
            json!({"runs": [], "wait_secs": 2}),
            Some("long-poll-0001"),
        )
        .await;
    assert!(again.replayed());

    // A run queued while the poll waits is offered at once.
    let waiting = {
        let addr = server.addr;
        let key = key.clone();
        tokio::spawn(async move {
            let body = json!({"runs": [], "wait_secs": 20}).to_string();
            let request = format!(
                "POST /api/v1/worker/poll HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
                 Authorization: Bearer {key}\r\nContent-Type: application/json\r\n\
                 Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            let started = Instant::now();
            let mut stream = TcpStream::connect(addr).await.unwrap();
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut text = String::new();
            stream.read_to_string(&mut text).await.unwrap();
            (started.elapsed(), text)
        })
    };
    tokio::time::sleep(Duration::from_millis(700)).await;
    let run = server.start_run(agent, 1).await;
    let (took, text) = waiting.await.unwrap();
    assert!(text.contains(&format!("\"run_id\":{run}")), "{text}");
    assert!(took < Duration::from_secs(10), "{took:?}");

    // A full worker (one slot, now taken) does not wait.
    let started = Instant::now();
    let full = server
        .poll(&key, json!({"runs": [], "wait_secs": 20}), None)
        .await
        .json();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(full["free_slots"], 0);
    assert_eq!(full["offer"], Value::Null);
}

#[tokio::test]
async fn shutdown_answers_a_waiting_poll() {
    let (_dir, db) = db();
    let mut server = Server::start(&db, Some(PUBLIC_URL), true).await;
    server.world().await;
    let (_, key) = server.worker("OFFICE-PC").await;
    let addr = server.addr;
    let waiting = tokio::spawn(async move {
        let body = json!({"runs": [], "wait_secs": 25}).to_string();
        let request = format!(
            "POST /api/v1/worker/poll HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {key}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).await.unwrap();
        text
    });
    tokio::time::sleep(Duration::from_millis(500)).await;
    let started = Instant::now();
    server.shutdown().await;
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "{:?}",
        started.elapsed()
    );
    let text = waiting.await.unwrap();
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
}

#[tokio::test]
async fn a_cancel_goes_to_the_worker_through_the_poll() {
    let (_dir, db) = db();
    let server = Server::start(&db, Some(PUBLIC_URL), true).await;
    let (agent, _) = server.world().await;
    let (_, key) = server.worker("OFFICE-PC").await;
    let run = server.start_run(agent, 1).await;
    let offer = server
        .poll(&key, json!({"runs": [], "tools": tools()}), None)
        .await
        .json()["offer"]
        .clone();
    let lease = offer["lease_id"].as_str().unwrap().to_string();
    server
        .call(
            "POST",
            &format!("/worker/runs/{run}/started"),
            &key,
            Some(json!({"lease_id": lease, "pid": 7})),
            None,
        )
        .await;

    let canceled = server
        .owner("POST", &format!("/runs/{run}/cancel"), None)
        .await;
    assert_eq!(canceled["status"], "running", "{canceled}");
    assert!(canceled["cancel_requested"].is_i64(), "{canceled}");
    // Asked again: still running, one request.
    server
        .owner("POST", &format!("/runs/{run}/cancel"), None)
        .await;

    // A waiting poll answers at once with the stop.
    let started = Instant::now();
    let mut body = held(run, &lease);
    body["wait_secs"] = json!(20);
    let beat = server.poll(&key, body, None).await.json();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(beat["cancel"], json!([run]));
    assert_eq!(beat["renewed"], json!([run]));

    let done = server
        .call(
            "POST",
            &format!("/worker/runs/{run}/finish"),
            &key,
            Some(json!({"lease_id": lease, "end": "canceled"})),
            None,
        )
        .await
        .json();
    assert_eq!(done["run"]["status"], "canceled");
    let actor: Option<i64> = server
        .store
        .read(move |c| {
            Ok(c.query_row(
                "SELECT actor_id FROM event WHERE kind = 'run.finished' AND entity_id = ?1",
                [run],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(actor, Some(1), "the person who asked is the actor");
}

#[tokio::test]
async fn the_reaper_ends_a_run_whose_lease_ran_out() {
    let (_dir, db) = db();
    let server = Server::start(&db, Some(PUBLIC_URL), true).await;
    let (agent, _) = server.world().await;
    let (_, key) = server.worker("OFFICE-PC").await;
    let run = server.start_run(agent, 1).await;
    let offer = server
        .poll(&key, json!({"runs": [], "tools": tools()}), None)
        .await
        .json()["offer"]
        .clone();
    let lease = offer["lease_id"].as_str().unwrap().to_string();
    server
        .call(
            "POST",
            &format!("/worker/runs/{run}/started"),
            &key,
            Some(json!({"lease_id": lease, "pid": 7})),
            None,
        )
        .await;

    // The worker went quiet long ago.
    server
        .store
        .write(move |tx| {
            tx.execute(
                "UPDATE run SET lease_until = ?1 WHERE id = ?2",
                [aurora_store::now_millis() - 1000, run],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let detail = loop {
        let detail = server.run(run).await;
        if detail["status"] != "running" || Instant::now() > deadline {
            break detail;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(detail["status"], "interrupted", "{detail}");
    assert_eq!(detail["error"], "worker lost");

    // The worker comes back: it is told to abandon the run, and a late
    // report changes nothing.
    let beat = server.poll(&key, held(run, &lease), None).await.json();
    assert_eq!(beat["abandon"], json!([run]));
    let late = server
        .call(
            "POST",
            &format!("/worker/runs/{run}/finish"),
            &key,
            Some(json!({"lease_id": lease, "end": "exited", "exit_code": 0})),
            None,
        )
        .await;
    assert_eq!(late.status, 200, "{}", late.body);
    assert_eq!(late.json()["changed"], false);
    assert_eq!(server.run(run).await["status"], "interrupted");
    let report = server
        .store
        .read(|c| Ok(aurora_store::invariants::check(c)))
        .await
        .unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
}

#[tokio::test]
async fn start_up_leaves_a_leased_run_to_its_worker() {
    let (_dir, db) = db();
    let mut server = Server::start(&db, Some(PUBLIC_URL), true).await;
    let (agent, _) = server.world().await;
    let (worker, key) = server.worker("OFFICE-PC").await;
    let run = server.start_run(agent, 1).await;
    let offer = server
        .poll(&key, json!({"runs": [], "tools": tools()}), None)
        .await
        .json()["offer"]
        .clone();
    let lease = offer["lease_id"].as_str().unwrap().to_string();
    server
        .call(
            "POST",
            &format!("/worker/runs/{run}/started"),
            &key,
            Some(json!({"lease_id": lease, "pid": 7})),
            None,
        )
        .await;
    // A short lease that will have run out by the time the server is back.
    server
        .settings(worker, |s| s.lease_secs = workers::MIN_LEASE_SECS)
        .await;
    server.shutdown().await;
    // The shutdown left it alone, too.
    {
        let store = open(&db, None);
        let status: String = store
            .read(move |c| {
                Ok(c.query_row("SELECT status FROM run WHERE id = ?1", [run], |r| r.get(0))?)
            })
            .await
            .unwrap();
        assert_eq!(status, "running");
        store
            .write(move |tx| {
                tx.execute(
                    "UPDATE run SET lease_until = ?1 WHERE id = ?2",
                    [aurora_store::now_millis() - 60_000, run],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        store.close().await;
    }

    let before = aurora_store::now_millis();
    let server = Server::start(&db, Some(PUBLIC_URL), false).await;
    let detail = server.run(run).await;
    assert_eq!(detail["status"], "running", "{detail}");
    assert_eq!(detail["reaped"], Value::Null);
    let until = detail["lease_until"].as_i64().unwrap();
    assert!(
        until >= before + i64::from(workers::MIN_LEASE_SECS) * 1000,
        "a full lease from the restart: {until} vs {before}"
    );
    // The worker reports as if nothing happened.
    let beat = server.poll(&key, held(run, &lease), None).await.json();
    assert_eq!(beat["renewed"], json!([run]));
    let done = server
        .call(
            "POST",
            &format!("/worker/runs/{run}/finish"),
            &key,
            Some(json!({"lease_id": lease, "end": "exited", "exit_code": 3})),
            None,
        )
        .await
        .json();
    assert_eq!(done["run"]["status"], "failed");
    assert_eq!(done["run"]["error"], "exited with code 3");
}

#[tokio::test]
async fn the_queue_says_why_a_remote_run_waits() {
    let (_dir, db) = db();
    let server = Server::start(&db, Some(PUBLIC_URL), true).await;
    let (agent, _) = server.world().await;
    let run = server.start_run(agent, 1).await;
    assert_eq!(
        server.queue_entry(run).await["reason"],
        "no worker has claude"
    );

    let (worker, key) = server.worker("OFFICE-PC").await;
    // Paused before it ever polled: it lists its tools but takes nothing.
    server.settings(worker, |s| s.enabled = false).await;
    let answer = server
        .poll(&key, json!({"runs": [], "tools": tools()}), None)
        .await
        .json();
    assert_eq!(answer["offer"], Value::Null);
    assert_eq!(answer["free_slots"], 0);
    assert_eq!(answer["settings"]["settings"]["enabled"], false);
    let entry = server.queue_entry(run).await;
    assert_eq!(entry["waiting_on"], "worker");
    assert_eq!(entry["reason"], "worker OFFICE-PC paused");

    // Online, but it only takes another project.
    server
        .owner(
            "POST",
            "/projects",
            Some(json!({"key": "OTH", "name": "Other"})),
        )
        .await;
    server
        .settings(worker, |s| {
            s.enabled = true;
            s.projects = Some(vec!["OTH".into()]);
        })
        .await;
    let answer = server.poll(&key, json!({"runs": []}), None).await.json();
    assert_eq!(answer["offer"], Value::Null);
    assert_eq!(
        server.queue_entry(run).await["reason"],
        "no online worker with claude takes this agent in TRK"
    );

    // Busy: one slot, taken by another run.
    server.settings(worker, |s| s.projects = None).await;
    let first = server.poll(&key, json!({"runs": []}), None).await.json();
    assert_eq!(first["offer"]["run_id"], run);
    let second = server.start_run(agent, 2).await;
    // The agent's own limit (1) comes first in the queue's reasons.
    server
        .owner(
            "PATCH",
            &format!("/agents/{agent}"),
            Some(json!({"max_concurrent": 4})),
        )
        .await;
    let entry = server.queue_entry(second).await;
    assert_eq!(entry["waiting_on"], "worker");
    assert_eq!(entry["reason"], "all workers with claude are busy");

    // Gone quiet: offline.
    server
        .store
        .write(move |tx| {
            tx.execute(
                "UPDATE workers SET last_seen = ?1 WHERE id = ?2",
                [aurora_store::now_millis() - 120_000, worker],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        server.queue_entry(second).await["reason"],
        "no online worker with claude"
    );
}

#[tokio::test]
async fn a_server_without_a_public_url_hands_out_nothing() {
    let (_dir, db) = db();
    let server = Server::start(&db, None, true).await;
    let (agent, _) = server.world().await;
    let (_, key) = server.worker("OFFICE-PC").await;
    let run = server.start_run(agent, 1).await;
    let answer = server
        .poll(
            &key,
            json!({"runs": [], "tools": tools(), "wait_secs": 1}),
            None,
        )
        .await
        .json();
    assert_eq!(answer["offer"], Value::Null);
    assert!(
        answer["notice"].as_str().unwrap().contains("public URL"),
        "{answer}"
    );
    assert_eq!(server.run(run).await["status"], "queued");
}

/// A run of `agent` on issue `number` that the worker with `key` claimed
/// and started; returns (run id, lease id).
async fn running(server: &Server, agent: i64, number: i64, key: &str) -> (i64, String) {
    let run = server.start_run(agent, number).await;
    let answer = server
        .poll(key, json!({"runs": [], "tools": tools()}), None)
        .await
        .json();
    assert_eq!(answer["offer"]["run_id"], run, "{answer}");
    let lease = answer["offer"]["lease_id"].as_str().unwrap().to_string();
    let started = server
        .call(
            "POST",
            &format!("/worker/runs/{run}/started"),
            key,
            Some(json!({"lease_id": lease, "pid": 4242})),
            None,
        )
        .await;
    assert_eq!(started.status, 200, "{}", started.body);
    (run, lease)
}

async fn send_output(
    server: &Server,
    key: &str,
    run: i64,
    lease: &str,
    offset: usize,
    data: &str,
) -> Reply {
    server
        .call(
            "POST",
            &format!("/worker/runs/{run}/output"),
            key,
            Some(json!({"lease_id": lease, "offset": offset, "stream": "o", "data": data})),
            None,
        )
        .await
}

async fn assert_checks(server: &Server) {
    let report = server
        .store
        .read(|c| Ok(aurora_store::invariants::check(c)))
        .await
        .unwrap();
    assert!(report.ok(), "failed checks: {:#?}", report.failed());
}

/// What the live view shows: the output text of the transcript so far.
async fn live_text(server: &Server, run: i64) -> String {
    let page = server
        .owner("GET", &format!("/runs/{run}/transcript"), None)
        .await;
    page["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["s"] != "x")
        .map(|e| e["d"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn output_is_placed_by_offset_and_shown_live() {
    let (_dir, db) = db();
    let server = Server::start(&db, Some(PUBLIC_URL), true).await;
    let (agent, _) = server.world().await;
    let (_, key) = server.worker("OFFICE-PC").await;
    let (_, other) = server.worker("NAS").await;
    let (run, lease) = running(&server, agent, 1, &key).await;

    // In order.
    let first = send_output(&server, &key, run, &lease, 0, "one\n").await;
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(first.json()["offset"], 4);
    assert_eq!(first.json()["accepted"], 4);
    assert_eq!(first.json()["cancel_requested"], false);
    let second = send_output(&server, &key, run, &lease, 4, "two\n").await;
    assert_eq!(second.json()["offset"], 8, "{}", second.body);
    // The live view shows the remote output while the run goes on.
    assert_eq!(live_text(&server, run).await, "one\ntwo\n");
    let page = server
        .owner("GET", &format!("/runs/{run}/transcript"), None)
        .await;
    assert_eq!(page["done"], false);
    assert_eq!(page["status"], "running");

    // Repeated: accepted, nothing written again.
    let repeat = send_output(&server, &key, run, &lease, 4, "two\n").await;
    assert_eq!(repeat.status, 200, "{}", repeat.body);
    assert_eq!(repeat.json()["offset"], 8);
    assert_eq!(repeat.json()["accepted"], 0);
    // Overlapping: only the new part is appended.
    let overlap = send_output(&server, &key, run, &lease, 4, "two\nthree\n").await;
    assert_eq!(overlap.status, 200, "{}", overlap.body);
    assert_eq!(overlap.json()["offset"], 14);
    assert_eq!(overlap.json()["accepted"], 6);
    assert_eq!(live_text(&server, run).await, "one\ntwo\nthree\n");

    // A gap: refused with the offset to resend from.
    let gap = send_output(&server, &key, run, &lease, 20, "six\n").await;
    assert_eq!(gap.status, 409, "{}", gap.body);
    assert_eq!(gap.json()["expected_offset"], 14);
    // An overlap that would cut a character in two is refused.
    let split = send_output(&server, &key, run, &lease, 13, "\u{e9}x").await;
    assert_eq!(split.status, 422, "{}", split.body);

    // Another worker, a wrong lease and a non-worker key are refused.
    let foreign = send_output(&server, &other, run, &lease, 14, "evil\n").await;
    assert_eq!(foreign.status, 409, "{}", foreign.body);
    let wrong = send_output(&server, &key, run, "not-the-lease", 14, "evil\n").await;
    assert_eq!(wrong.status, 409, "{}", wrong.body);
    let person = send_output(&server, &server.owner, run, &lease, 14, "evil\n").await;
    assert_eq!(person.status, 403, "{}", person.body);
    assert_eq!(live_text(&server, run).await, "one\ntwo\nthree\n");

    // The finish closes the transcript at what was recorded.
    let finish = server
        .call(
            "POST",
            &format!("/worker/runs/{run}/finish"),
            &key,
            Some(json!({"lease_id": lease, "end": "exited", "exit_code": 0})),
            None,
        )
        .await;
    assert_eq!(finish.status, 200, "{}", finish.body);
    let detail = server.run(run).await;
    let path = db
        .parent()
        .unwrap()
        .join("transcripts")
        .join(format!("{run}.log"));
    let size = std::fs::metadata(&path).unwrap().len();
    assert_eq!(detail["transcript_bytes"], size, "{detail}");
    let page = server
        .owner("GET", &format!("/runs/{run}/transcript"), None)
        .await;
    assert_eq!(page["done"], true);
    // Output after the end is refused.
    let late = send_output(&server, &key, run, &lease, 14, "late\n").await;
    assert_eq!(late.status, 409, "{}", late.body);
    assert_checks(&server).await;
}

#[tokio::test]
async fn a_revoked_worker_cannot_stream_output() {
    let (_dir, db) = db();
    let server = Server::start(&db, Some(PUBLIC_URL), true).await;
    let (agent, _) = server.world().await;
    let (worker, key) = server.worker("OFFICE-PC").await;
    let (run, lease) = running(&server, agent, 1, &key).await;
    assert_eq!(
        send_output(&server, &key, run, &lease, 0, "before\n")
            .await
            .status,
        200
    );
    let revoke = server
        .call(
            "POST",
            &format!("/workers/{worker}/revoke"),
            &server.owner,
            None,
            None,
        )
        .await;
    assert_eq!(revoke.status, 204, "{}", revoke.body);
    let after = send_output(&server, &key, run, &lease, 7, "after\n").await;
    assert!(
        after.status == 401 || after.status == 403 || after.status == 409,
        "{} {}",
        after.status,
        after.body
    );
    assert_eq!(live_text(&server, run).await, "before\n");
}

#[tokio::test]
async fn the_size_cap_asks_the_worker_to_stop() {
    let (_dir, db) = db();
    let server = Server::start_capped(&db, Some(PUBLIC_URL), true, Some(2048)).await;
    let (agent, _) = server.world().await;
    let (_, key) = server.worker("OFFICE-PC").await;
    let (run, lease) = running(&server, agent, 1, &key).await;
    let line = format!("{}\n", "x".repeat(999));
    let first = send_output(&server, &key, run, &lease, 0, &line).await;
    assert_eq!(first.json()["cancel_requested"], false, "{}", first.body);
    let mut offset = line.len();
    let mut last = Value::Null;
    for _ in 0..2 {
        let reply = send_output(&server, &key, run, &lease, offset, &line).await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        last = reply.json();
        offset += line.len();
    }
    assert_eq!(last["cancel_requested"], true, "{last}");
    // The next poll says to stop it.
    let answer = server.poll(&key, held(run, &lease), None).await.json();
    assert_eq!(answer["cancel"], json!([run]), "{answer}");
    let finish = server
        .call(
            "POST",
            &format!("/worker/runs/{run}/finish"),
            &key,
            Some(json!({"lease_id": lease, "end": "canceled"})),
            None,
        )
        .await;
    assert_eq!(finish.status, 200, "{}", finish.body);
    let detail = server.run(run).await;
    assert_eq!(detail["status"], "canceled");
    assert!(
        detail["error"]
            .as_str()
            .unwrap()
            .contains("transcript size cap"),
        "{detail}"
    );
    assert_checks(&server).await;
}

#[tokio::test]
async fn a_reported_cost_over_the_budget_asks_the_worker_to_stop() {
    let (_dir, db) = db();
    let server = Server::start(&db, Some(PUBLIC_URL), true).await;
    let (agent, _) = server.world().await;
    server
        .owner(
            "PATCH",
            &format!("/agents/{agent}"),
            Some(json!({"max_cost_micros": 10_000})),
        )
        .await;
    let (_, key) = server.worker("OFFICE-PC").await;
    let (run, lease) = running(&server, agent, 1, &key).await;
    let cheap = "{\"type\":\"result\",\"total_cost_usd\":0.005}\n";
    let reply = send_output(&server, &key, run, &lease, 0, cheap).await;
    assert_eq!(reply.json()["cancel_requested"], false, "{}", reply.body);
    let dear = "{\"type\":\"result\",\"total_cost_usd\":0.05}\n";
    let reply = send_output(&server, &key, run, &lease, cheap.len(), dear).await;
    assert_eq!(reply.json()["cancel_requested"], true, "{}", reply.body);
    let answer = server.poll(&key, held(run, &lease), None).await.json();
    assert_eq!(answer["cancel"], json!([run]), "{answer}");
    let finish = server
        .call(
            "POST",
            &format!("/worker/runs/{run}/finish"),
            &key,
            Some(json!({"lease_id": lease, "end": "canceled"})),
            None,
        )
        .await;
    assert_eq!(finish.status, 200, "{}", finish.body);
    let detail = server.run(run).await;
    assert_eq!(detail["status"], "canceled");
    assert!(
        detail["error"].as_str().unwrap().contains("budget limit"),
        "{detail}"
    );
}

/// Claims `run` with a worker that reports `tool`; returns the offer.
async fn claim_with(server: &Server, key: &str, run: i64, tool: &str) -> Value {
    let tools = json!([{"name": tool, "version": "1.0", "path": tool, "status": "ok",
                        "signed_in": "unknown"}]);
    let answer = server
        .poll(key, json!({"runs": [], "tools": tools}), None)
        .await
        .json();
    assert_eq!(answer["offer"]["run_id"], run, "{answer}");
    let offer = answer["offer"].clone();
    let lease = offer["lease_id"].as_str().unwrap();
    let started = server
        .call(
            "POST",
            &format!("/worker/runs/{run}/started"),
            key,
            Some(json!({"lease_id": lease, "pid": 4242})),
            None,
        )
        .await;
    assert_eq!(started.status, 200, "{}", started.body);
    offer
}

#[tokio::test]
async fn a_remote_run_is_read_through_the_adapter_of_its_tool() {
    let (_dir, db) = db();
    let server = Server::start(&db, Some(PUBLIC_URL), true).await;
    let (agent, _) = server.world().await;
    // The tool decides, not the command's file name.
    server
        .owner(
            "PATCH",
            &format!("/agents/{agent}"),
            Some(json!({"command": "my-wrapper", "max_cost_micros": 10_000})),
        )
        .await;
    let (_, key) = server.worker("OFFICE-PC").await;
    let run = server.start_run(agent, 1).await;
    let offer = claim_with(&server, &key, run, "claude").await;
    // The Claude adapter's MCP config travels in the spec.
    assert_eq!(
        offer["mcp"]["args"],
        json!(["--mcp-config", "{mcp_config}"])
    );
    let text = offer["mcp"]["text"].as_str().unwrap();
    let config: Value = serde_json::from_str(text).unwrap();
    assert_eq!(
        config["mcpServers"]["aurora"]["url"],
        format!("{PUBLIC_URL}/mcp")
    );
    assert_eq!(
        config["mcpServers"]["aurora"]["headers"]["Authorization"],
        format!("Bearer {}", offer["key"].as_str().unwrap())
    );
    let lease = offer["lease_id"].as_str().unwrap();
    let dear = "{\"type\":\"result\",\"total_cost_usd\":0.05}\n";
    let reply = send_output(&server, &key, run, lease, 0, dear).await;
    assert_eq!(reply.json()["cancel_requested"], true, "{}", reply.body);
}

#[tokio::test]
async fn a_remote_run_of_a_tool_without_an_adapter_reports_no_cost() {
    let (_dir, db) = db();
    let server = Server::start(&db, Some(PUBLIC_URL), true).await;
    let (agent, _) = server.world().await;
    server
        .owner(
            "PATCH",
            &format!("/agents/{agent}"),
            Some(json!({"command": "claude", "tool": "plain-tool", "max_cost_micros": 10_000})),
        )
        .await;
    let (_, key) = server.worker("OFFICE-PC").await;
    let run = server.start_run(agent, 1).await;
    let offer = claim_with(&server, &key, run, "plain-tool").await;
    assert_eq!(offer["mcp"], Value::Null, "{offer}");
    assert_eq!(offer["extra_args"], json!([]));
    let lease = offer["lease_id"].as_str().unwrap();
    let dear = "{\"type\":\"result\",\"total_cost_usd\":0.05}\n";
    let reply = send_output(&server, &key, run, lease, 0, dear).await;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.json()["cancel_requested"], false, "{}", reply.body);
    // Its output is still kept, as plain text.
    let page = server
        .owner("GET", &format!("/runs/{run}/transcript"), None)
        .await;
    assert!(page.to_string().contains("total_cost_usd"), "{page}");
}

#[tokio::test]
async fn a_later_run_on_a_worker_resumes_the_session_and_a_review_does_not_replace_it() {
    let (_dir, db) = db();
    let server = Server::start(&db, Some(PUBLIC_URL), true).await;
    let (agent, _) = server.world().await;
    let (_, key) = server.worker("OFFICE-PC").await;

    // Runs once on card 1, the program reporting `session`; returns the
    // arguments the worker was told to add.
    let work = async |session: &str, review: bool| {
        let run = server.start_run(agent, 1).await;
        if review {
            server
                .store
                .write(move |tx| {
                    tx.execute(
                        "UPDATE run SET workflow_link = 'review' WHERE id = ?1",
                        [run],
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
        }
        let offer = claim_with(&server, &key, run, "claude").await;
        let lease = offer["lease_id"].as_str().unwrap();
        let init = json!({"type": "system", "subtype": "init", "session_id": session});
        let reply = send_output(&server, &key, run, lease, 0, &format!("{init}\n")).await;
        assert_eq!(reply.status, 200, "{}", reply.body);
        let finish = server
            .call(
                "POST",
                &format!("/worker/runs/{run}/finish"),
                &key,
                Some(json!({"lease_id": lease, "end": "exited", "exit_code": 0})),
                None,
            )
            .await;
        assert_eq!(finish.status, 200, "{}", finish.body);
        offer["extra_args"].clone()
    };

    assert_eq!(work("s-build", false).await, json!([]));
    assert_eq!(work("s-build", false).await, json!(["--resume", "s-build"]));
    assert_eq!(work("s-review", true).await, json!([]));
    assert_eq!(work("s-build", false).await, json!(["--resume", "s-build"]));
    assert_checks(&server).await;
}

#[tokio::test]
async fn a_worker_gets_the_settings_of_the_agent_team() {
    let (_dir, db) = db();
    let server = Server::start(&db, Some(PUBLIC_URL), true).await;
    let (agent, _) = server.world().await;
    let team = server.owner("GET", &format!("/agents/{agent}"), None).await["user_id"]
        .as_i64()
        .unwrap();
    let area = server
        .owner(
            "POST",
            "/projects/TRK/contexts",
            Some(json!({"name": "UI", "instructions": "Rules of UI.", "paths": ["web"]})),
        )
        .await["id"]
        .as_i64()
        .unwrap();
    server
        .store
        .write(move |tx| {
            aurora_store::teams::update(
                tx,
                1,
                &owner(),
                team,
                aurora_store::teams::TeamPatch {
                    areas: Some(vec![area]),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    let (_, key) = server.worker("OFFICE-PC").await;
    let run = server.start_run(agent, 1).await;
    let answer = server
        .poll(&key, json!({"runs": [], "tools": tools()}), None)
        .await
        .json();
    let offer = &answer["offer"];
    assert_eq!(offer["run_id"], run, "{answer}");
    let message = offer["message"].as_str().unwrap();
    assert!(message.contains("Rules of UI."), "{message}");
    assert!(message.contains("## What you may change"), "{message}");
}
