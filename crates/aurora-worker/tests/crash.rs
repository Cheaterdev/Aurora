//! The worker program as a separate process, killed and cut off: a killed
//! worker's run ends `interrupted` on the server, its agent dies with it,
//! and a restarted worker sends nothing of it again; a worker whose network
//! is cut keeps its run going and delivers the output once it is back.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

mod common;
use common::{Proxy, Server, count, eventually};

const WAIT: Duration = Duration::from_secs(30);

/// `aurora-worker run` against `url`, its file and log in `folder`.
fn start_worker(url: &str, key: &str, folder: &Path) -> Child {
    std::fs::create_dir_all(folder).unwrap();
    Command::new(env!("CARGO_BIN_EXE_aurora-worker"))
        .arg("run")
        .args(["--server", url, "--key", key, "--config"])
        .arg(folder.join("worker.toml"))
        .env_remove("AURORA_WORKER_SERVER")
        .env_remove("AURORA_WORKER_KEY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

fn log_of(folder: &Path) -> String {
    std::fs::read_to_string(folder.join("worker.log")).unwrap_or_default()
}

struct Killed(Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_killed_worker_leaves_an_interrupted_run_and_sends_nothing_twice() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let folder: PathBuf = dir.path().join("worker");
    let go = dir.path().join("go");
    let done = dir.path().join("done");
    let server = Server::start(dir.path()).await;
    let (go_arg, done_arg) = (
        go.to_string_lossy().into_owned(),
        done.to_string_lossy().into_owned(),
    );
    let (agent, _, key) = server
        .world(
            1,
            &[
                "--lines",
                "2",
                "--wait-file",
                &go_arg,
                "--done-file",
                &done_arg,
            ],
            &work,
        )
        .await;
    let run = server.queue(agent, 1).await;
    let url = format!("http://{}", server.addr);
    let mut worker = Killed(start_worker(&url, &key, &folder));
    server.wait_transcript(run, "LINE 1", WAIT).await;
    let run_folder = work.join("runs").join(run.to_string());
    assert!(run_folder.join("active").exists());

    worker.0.kill().unwrap();
    worker.0.wait().unwrap();
    let before = server.transcript(run);
    // The agent went with the worker's job object: let it go on, and it
    // would write its file.
    std::fs::write(&go, "").unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    if cfg!(windows) {
        assert!(!done.exists(), "the agent outlived the killed worker");
    }

    // Nobody heard of the worker for longer than the lease.
    server.age_lease(run).await;
    let ended = server.wait_status(run, &["interrupted"], WAIT).await;
    assert_eq!(ended["status"], "interrupted", "{ended}");

    let _again = Killed(start_worker(&url, &key, &folder));
    eventually(
        "the new worker settles what the old one left",
        WAIT,
        || async {
            log_of(&folder).contains(&format!("run {run} was going when the worker stopped"))
        },
    )
    .await;
    assert!(!run_folder.join("active").exists());
    assert!(!run_folder.join("mcp.json").exists());
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after = server.transcript(run);
    assert_eq!(after, before);
    assert_eq!(count(&after, "LINE 0"), 1, "{after:?}");
    assert_eq!(server.status(run).await, "interrupted");
    server.assert_checks().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_worker_cut_off_from_the_server_keeps_its_run_and_delivers_later() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let folder = dir.path().join("worker");
    let go = dir.path().join("go");
    let server = Server::start(dir.path()).await;
    let go_arg = go.to_string_lossy().into_owned();
    let (agent, _, key) = server
        .world(1, &["--wait-first", &go_arg, "--lines", "20"], &work)
        .await;
    let run = server.queue(agent, 1).await;
    let proxy = Proxy::start(server.addr).await;
    let _worker = Killed(start_worker(&proxy.url(), &key, &folder));
    server.wait_transcript(run, "ENV: ", WAIT).await;

    proxy.cut().await;
    std::fs::write(&go, "").unwrap();
    let local = work.join("runs").join(run.to_string()).join("output.log");
    eventually("the agent wrote its lines", WAIT, || async {
        std::fs::read_to_string(&local)
            .unwrap_or_default()
            .contains("LINE 19")
    })
    .await;
    // Several polls fail while the network is down; the worker stays.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(server.status(run).await, "running");
    eventually("the worker logs the lost server", WAIT, || async {
        log_of(&folder).contains("cannot be reached") || log_of(&folder).contains("no answer")
    })
    .await;

    proxy.restore();
    let ended = server
        .wait_status(run, &["succeeded", "failed"], WAIT)
        .await;
    assert_eq!(ended["status"], "succeeded", "{ended}");
    let text = server.transcript(run);
    let lines: Vec<&str> = text.lines().filter(|l| l.starts_with("LINE ")).collect();
    let wanted: Vec<String> = (0..20).map(|i| format!("LINE {i}")).collect();
    assert_eq!(lines, wanted, "{text:?}");
    server.assert_checks().await;
}
