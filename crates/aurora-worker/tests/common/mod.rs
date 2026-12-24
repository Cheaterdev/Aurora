//! A real server in this process for the worker's tests, a proxy between
//! the worker and the server that a test can cut, and the stub agent.

#![allow(dead_code)]

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use aurora::runner::{RunnerConfig, RunnerOptions};
use aurora_store::auth::{self, Principal, Role, Scope};
use aurora_store::workers::{self, Settings};
use aurora_store::{OpenOptions, Store};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, oneshot};
use tokio::task::JoinSet;

pub const PUBLIC_URL: &str = "http://127.0.0.1:9";
pub const TOOL: &str = "stub";

pub fn stub_agent() -> PathBuf {
    let worker = PathBuf::from(env!("CARGO_BIN_EXE_aurora-worker"));
    let name = format!("stub_agent{}", std::env::consts::EXE_SUFFIX);
    let path = worker.parent().unwrap().join("examples").join(name);
    assert!(
        path.exists(),
        "build the examples first: {}",
        path.display()
    );
    path
}

pub fn owner() -> Principal {
    Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

pub struct Server {
    pub addr: std::net::SocketAddr,
    pub owner: String,
    pub store: Store,
    pub data: PathBuf,
    _stop: oneshot::Sender<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        // The server task still holds the store; the test's folder goes next.
        self.store.close_blocking();
    }
}

impl Server {
    pub async fn start(dir: &Path) -> Server {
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

    pub async fn call(
        &self,
        method: &str,
        path: &str,
        key: &str,
        body: Option<Value>,
    ) -> (u16, String) {
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {key}\r\n\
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

    pub async fn owner(&self, method: &str, path: &str, body: Option<Value>) -> Value {
        let (status, text) = self
            .call(method, &format!("/api/v1{path}"), &self.owner, body)
            .await;
        assert!(
            (200..300).contains(&status),
            "{method} {path}: {status} {text}"
        );
        serde_json::from_str(text.trim()).unwrap_or(Value::Null)
    }

    /// Project TRK with `issues` issues, an agent placed on a worker with
    /// the stub tool and `args`, and a paired worker that works in `work`.
    /// Returns (agent id, worker id, worker key).
    pub async fn world(&self, issues: i64, args: &[&str], work: &Path) -> (i64, i64, String) {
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
        for n in 1..=issues {
            self.owner(
                "POST",
                "/projects/TRK/issues",
                Some(json!({"title": format!("issue {n}")})),
            )
            .await;
        }
        let stub = stub_agent().to_string_lossy().into_owned();
        let made = self
            .owner(
                "POST",
                "/agents",
                Some(json!({"name": "remote", "command": stub, "args": args,
                            "placement": "worker", "tool": TOOL, "max_concurrent": 5,
                            "projects": ["TRK"], "create_key": true})),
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
        self.settings(worker, move |s| {
            s.work_dir = Some(work);
            s.tool_paths.insert(TOOL.into(), stub);
        })
        .await;
        (agent, worker, key)
    }

    pub async fn settings(&self, worker: i64, change: impl FnOnce(&mut Settings) + Send + 'static) {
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

    /// Starts a run of `agent` on issue TRK-`number`; its id.
    pub async fn queue(&self, agent: i64, number: i64) -> i64 {
        self.owner(
            "POST",
            &format!("/agents/{agent}/runs"),
            Some(json!({"issue": format!("TRK-{number}")})),
        )
        .await["id"]
            .as_i64()
            .unwrap()
    }

    pub async fn run(&self, id: i64) -> Value {
        self.owner("GET", &format!("/runs/{id}"), None).await
    }

    pub async fn status(&self, id: i64) -> String {
        self.run(id).await["status"].as_str().unwrap().to_string()
    }

    /// Waits until the run's status is one of `wanted`.
    pub async fn wait_status(&self, id: i64, wanted: &[&str], within: Duration) -> Value {
        let began = Instant::now();
        loop {
            let run = self.run(id).await;
            if wanted.contains(&run["status"].as_str().unwrap_or("")) {
                return run;
            }
            assert!(
                began.elapsed() < within,
                "run {id} did not reach {wanted:?}: {run}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The run's transcript as text.
    pub fn transcript(&self, id: i64) -> String {
        let path = aurora_store::runs::transcript_path(&self.data, id);
        aurora::transcript::read_text(&path)
            .unwrap()
            .unwrap_or_default()
    }

    pub async fn wait_transcript(&self, id: i64, needle: &str, within: Duration) {
        let began = Instant::now();
        while !self.transcript(id).contains(needle) {
            assert!(
                began.elapsed() < within,
                "{needle:?} never reached run {id}'s transcript: {:?}",
                self.transcript(id)
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Ends the run's lease as if the worker had not been heard of for long.
    pub async fn age_lease(&self, id: i64) {
        self.store
            .write(move |tx| {
                tx.execute(
                    "UPDATE run SET lease_until = ?1 WHERE id = ?2",
                    [aurora_store::now_millis() - 60_000, id],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    pub async fn assert_checks(&self) {
        let report = self
            .store
            .read(|c| Ok(aurora_store::invariants::check(c)))
            .await
            .unwrap();
        assert!(report.ok(), "failed checks: {:#?}", report.failed());
    }
}

/// How many times `needle` is in `text`.
pub fn count(text: &str, needle: &str) -> usize {
    text.matches(needle).count()
}

/// Waits until `check` holds.
pub async fn eventually<F, Fut>(what: &str, within: Duration, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let began = Instant::now();
    while !check().await {
        assert!(began.elapsed() < within, "never happened: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// A TCP proxy to the server whose network a test can cut: while cut, the
/// connections it carried are closed and new ones are closed at once.
pub struct Proxy {
    pub addr: std::net::SocketAddr,
    up: Arc<AtomicBool>,
    open: Arc<Mutex<JoinSet<()>>>,
}

impl Proxy {
    pub async fn start(target: std::net::SocketAddr) -> Proxy {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let up = Arc::new(AtomicBool::new(true));
        let open = Arc::new(Mutex::new(JoinSet::new()));
        let (is_up, set) = (up.clone(), open.clone());
        tokio::spawn(async move {
            loop {
                let Ok((mut inbound, _)) = listener.accept().await else {
                    return;
                };
                if !is_up.load(Ordering::SeqCst) {
                    drop(inbound);
                    continue;
                }
                set.lock().await.spawn(async move {
                    if let Ok(mut outbound) = TcpStream::connect(target).await {
                        let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                    }
                });
            }
        });
        Proxy { addr, up, open }
    }

    pub async fn cut(&self) {
        self.up.store(false, Ordering::SeqCst);
        self.open.lock().await.abort_all();
    }

    pub fn restore(&self) {
        self.up.store(true, Ordering::SeqCst);
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}
