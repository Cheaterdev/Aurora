//! The worker's run loop against a real server in this process, with the
//! stub agent: a normal run, the time limit, a cancel, output held back
//! while the connection is cut and delivered in order, settings applied
//! without a restart, a paused worker, a lost lease, a tool the worker did
//! not find, and a stop request (`uninstall`) that cancels the runs.

use std::path::Path;
use std::time::Duration;

use aurora_store::issues::{self, MoveTarget};
use aurora_store::projects::{self, StateType};
use aurora_store::{thread_retention, threads};
use aurora_worker::address::ServerAddress;
use aurora_worker::config::Config;
use aurora_worker::log::Log;
use aurora_worker::run::{ACTIVE_MARK, Ending, OUTPUT_FILE, Options, Worker};
use aurora_worker::service;
use aurora_worker::tools::Probe;
use serde_json::json;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

mod common;
use common::{Proxy, Server, count, eventually};

const WAIT: Duration = Duration::from_secs(30);

struct Running {
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<Result<(), String>>,
    log: std::path::PathBuf,
}

impl Running {
    async fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let _ = self.task.await;
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

/// A worker in this process talking to `url`, with short pauses.
fn worker(url: &str, key: &str, dir: &Path) -> Running {
    let config = Config {
        server: ServerAddress::parse(url, false).unwrap(),
        key: key.to_string(),
    };
    let mut options = Options::new(dir.join("default-work"));
    options.poll_every = Duration::from_millis(200);
    options.long_poll = Duration::from_secs(2);
    options.retry_at_most = Duration::from_millis(300);
    options.batch_every = Duration::from_millis(50);
    // Only the stub tool the settings name; the machine's own tools are not
    // looked for.
    options.probe = Probe {
        path_var: None,
        pathext: None,
        dirs: Vec::new(),
        timeout: Duration::from_secs(10),
    };
    let log_path = dir.join("worker.log");
    let log = Log::to_file(&log_path, 1024 * 1024, true).unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let task = tokio::spawn(Worker::new(config, options, log).run(async {
        let _ = stopped.await;
    }));
    Running {
        stop: Some(stop),
        task,
        log: log_path,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_run_goes_from_claim_to_finish() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let server = Server::start(dir.path()).await;
    let (agent, _, key) = server
        .world(
            1,
            &["--lines", "3", "--err-lines", "2", "--echo-key"],
            &work,
        )
        .await;
    let run = server.queue(agent, 1).await;
    let running = worker(&format!("http://{}", server.addr), &key, dir.path());

    let done = server
        .wait_status(run, &["succeeded", "failed"], WAIT)
        .await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let text = server.transcript(run);
    for line in ["LINE 0", "LINE 2", "ERR 0", "ERR 1", "PROMPT: "] {
        assert_eq!(count(&text, line), 1, "{line} in {text:?}");
    }
    // The agent got its run's variables and nothing else of Aurora's.
    let env = text
        .lines()
        .find_map(|l| l.strip_prefix("ENV: "))
        .expect("the ENV line");
    for name in [
        "AURORA_API_KEY",
        "AURORA_ISSUE",
        "AURORA_RUN_ID",
        "AURORA_URL",
    ] {
        assert!(env.contains(name), "{env}");
    }
    assert!(!env.contains("AURORA_WORKER"), "{env}");
    // The run's key is scrubbed before it leaves the machine.
    assert!(text.contains("KEY=[redacted]"), "{text:?}");
    // The local copy of the output stays; the key file and the mark do not.
    let folder = work.join("runs").join(run.to_string());
    let local = std::fs::read_to_string(folder.join(OUTPUT_FILE)).unwrap();
    assert!(local.contains("LINE 2") && local.contains("KEY=[redacted]"));
    assert!(!folder.join(ACTIVE_MARK).exists());
    assert!(!folder.join("mcp.json").exists());
    server.assert_checks().await;
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_time_limit_stops_the_process() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let server = Server::start(dir.path()).await;
    let (agent, _, key) = server.world(1, &["--sleep-ms", "60000"], &work).await;
    server
        .owner(
            "PATCH",
            &format!("/agents/{agent}"),
            Some(json!({"max_run_seconds": 2})),
        )
        .await;
    let run = server.queue(agent, 1).await;
    let running = worker(&format!("http://{}", server.addr), &key, dir.path());

    let done = server
        .wait_status(run, &["failed", "succeeded"], WAIT)
        .await;
    assert_eq!(done["status"], "failed", "{done}");
    assert!(
        done["error"].as_str().unwrap_or("").contains("timed out"),
        "{done}"
    );
    server.assert_checks().await;
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancel_stops_the_process_and_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let server = Server::start(dir.path()).await;
    let (agent, _, key) = server.world(1, &["--sleep-ms", "60000"], &work).await;
    let run = server.queue(agent, 1).await;
    let running = worker(&format!("http://{}", server.addr), &key, dir.path());
    server.wait_transcript(run, "PROMPT", WAIT).await;

    server
        .owner("POST", &format!("/runs/{run}/cancel"), None)
        .await;
    let done = server.wait_status(run, &["canceled"], WAIT).await;
    assert_eq!(done["status"], "canceled", "{done}");
    eventually("the worker says it stopped", WAIT, || async {
        running.log().contains("a person canceled it")
    })
    .await;
    server.assert_checks().await;
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn output_made_while_the_connection_is_cut_arrives_once_and_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let go = dir.path().join("go");
    let server = Server::start(dir.path()).await;
    let go_arg = go.to_string_lossy().into_owned();
    let (agent, _, key) = server
        .world(
            1,
            &["--wait-first", &go_arg, "--lines", "40", "--line-ms", "10"],
            &work,
        )
        .await;
    let run = server.queue(agent, 1).await;
    let proxy = Proxy::start(server.addr).await;
    let running = worker(&proxy.url(), &key, dir.path());
    server.wait_transcript(run, "ENV: ", WAIT).await;

    proxy.cut().await;
    std::fs::write(&go, "").unwrap();
    // The agent finishes while the server cannot be reached.
    let local = work.join("runs").join(run.to_string()).join(OUTPUT_FILE);
    eventually("the agent wrote all its lines", WAIT, || async {
        std::fs::read_to_string(&local)
            .unwrap_or_default()
            .contains("LINE 39")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(server.status(run).await, "running");
    assert!(!server.transcript(run).contains("LINE 39"));

    proxy.restore();
    let done = server
        .wait_status(run, &["succeeded", "failed"], WAIT)
        .await;
    assert_eq!(done["status"], "succeeded", "{done}");
    let text = server.transcript(run);
    let lines: Vec<&str> = text.lines().filter(|l| l.starts_with("LINE ")).collect();
    let wanted: Vec<String> = (0..40).map(|i| format!("LINE {i}")).collect();
    assert_eq!(lines, wanted, "{text:?}");
    assert!(running.log().contains("cannot be reached") || running.log().contains("no answer"));
    server.assert_checks().await;
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_settings_change_applies_without_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let go = dir.path().join("go");
    let server = Server::start(dir.path()).await;
    let go_arg = go.to_string_lossy().into_owned();
    let (agent, worker_id, key) = server.world(2, &["--wait-file", &go_arg], &work).await;
    let first = server.queue(agent, 1).await;
    let second = server.queue(agent, 2).await;
    let running = worker(&format!("http://{}", server.addr), &key, dir.path());
    server.wait_status(first, &["running"], WAIT).await;
    // One run at once: the second waits.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(server.status(second).await, "queued");

    server.settings(worker_id, |s| s.max_runs = 2).await;
    server.wait_status(second, &["running"], WAIT).await;
    assert_eq!(server.status(first).await, "running");
    eventually("the worker saw the new version", WAIT, || async {
        running.log().contains("2 run(s) at once")
    })
    .await;

    std::fs::write(&go, "").unwrap();
    for run in [first, second] {
        let done = server
            .wait_status(run, &["succeeded", "failed"], WAIT)
            .await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }
    server.assert_checks().await;
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paused_worker_claims_nothing_and_finishes_what_it_has() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let go = dir.path().join("go");
    let server = Server::start(dir.path()).await;
    let go_arg = go.to_string_lossy().into_owned();
    let (agent, worker_id, key) = server.world(2, &["--wait-file", &go_arg], &work).await;
    server.settings(worker_id, |s| s.max_runs = 2).await;
    let first = server.queue(agent, 1).await;
    let running = worker(&format!("http://{}", server.addr), &key, dir.path());
    server.wait_status(first, &["running"], WAIT).await;

    server.settings(worker_id, |s| s.enabled = false).await;
    eventually("the worker saw the pause", WAIT, || async {
        running.log().contains("paused")
    })
    .await;
    let second = server.queue(agent, 2).await;
    std::fs::write(&go, "").unwrap();
    let done = server
        .wait_status(first, &["succeeded", "failed"], WAIT)
        .await;
    assert_eq!(done["status"], "succeeded", "{done}");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(server.status(second).await, "queued");

    server.settings(worker_id, |s| s.enabled = true).await;
    let done = server
        .wait_status(second, &["succeeded", "failed"], WAIT)
        .await;
    assert_eq!(done["status"], "succeeded", "{done}");
    server.assert_checks().await;
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lost_lease_stops_the_run_and_nothing_more_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let go = dir.path().join("go");
    let server = Server::start(dir.path()).await;
    let go_arg = go.to_string_lossy().into_owned();
    let (agent, _, key) = server
        .world(1, &["--lines", "1", "--wait-file", &go_arg], &work)
        .await;
    let run = server.queue(agent, 1).await;
    let running = worker(&format!("http://{}", server.addr), &key, dir.path());
    server.wait_transcript(run, "LINE 0", WAIT).await;

    server.age_lease(run).await;
    let done = server.wait_status(run, &["interrupted"], WAIT).await;
    assert_eq!(done["status"], "interrupted", "{done}");
    eventually("the worker stopped the run", WAIT, || async {
        running.log().contains("stopped: the lease is lost")
    })
    .await;
    let folder = work.join("runs").join(run.to_string());
    eventually("the run's folder is closed", WAIT, || async {
        !folder.join(ACTIVE_MARK).exists()
    })
    .await;
    let log = running.log();
    assert!(!log.contains(&format!("run {run}: finished")), "{log}");
    let transcript = server.transcript(run);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(server.transcript(run), transcript);
    assert_eq!(server.status(run).await, "interrupted");
    server.assert_checks().await;
    running.stop().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_request_cancels_the_runs_reports_them_and_ends_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let server = Server::start(dir.path()).await;
    let (agent, _, key) = server.world(1, &["--sleep-ms", "60000"], &work).await;
    let run = server.queue(agent, 1).await;
    let config = Config {
        server: ServerAddress::parse(&format!("http://{}", server.addr), false).unwrap(),
        key,
    };
    let mut options = Options::new(dir.path().join("default-work"));
    options.poll_every = Duration::from_millis(200);
    options.long_poll = Duration::from_secs(2);
    options.probe = Probe {
        path_var: None,
        pathext: None,
        dirs: Vec::new(),
        timeout: Duration::from_secs(10),
    };
    let status_file = dir.path().join(service::STATUS_FILE);
    options.status_file = Some(status_file.clone());
    let log_path = dir.path().join("worker.log");
    let log = Log::to_file(&log_path, 1024 * 1024, true).unwrap();
    let folder = dir.path().to_path_buf();
    let task = tokio::spawn(Worker::new(config, options, log).run_until(async move {
        service::stop_requested(folder).await;
        Ending::CancelRuns
    }));
    server.wait_transcript(run, "PROMPT", WAIT).await;
    eventually("the status file lists the run", WAIT, || async {
        service::read_status_file(dir.path())
            .is_some_and(|s| s["runs"] == json!([run]) && s["last_answer_at"].is_u64())
    })
    .await;

    service::request_stop(dir.path()).unwrap();
    let ended = tokio::time::timeout(WAIT, task).await.unwrap().unwrap();
    assert_eq!(ended, Ok(()));
    // The worker reported the end before it returned.
    assert_eq!(server.status(run).await, "canceled");
    assert!(!dir.path().join(service::STOP_FILE).exists());
    assert!(
        !work
            .join("runs")
            .join(run.to_string())
            .join(ACTIVE_MARK)
            .exists()
    );
    let log = std::fs::read_to_string(&log_path).unwrap();
    assert!(log.contains("asked to stop: canceling 1 run(s)"), "{log}");
    server.assert_checks().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_tool_the_worker_found_working_gets_runs() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let server = Server::start(dir.path()).await;
    let (agent, worker_id, key) = server.world(1, &[], &work).await;
    let nowhere = dir.path().join("nowhere").join("stub.exe");
    let missing = nowhere.to_string_lossy().into_owned();
    server
        .settings(worker_id, move |s| {
            s.tool_paths.insert(common::TOOL.into(), missing);
        })
        .await;
    let run = server.queue(agent, 1).await;
    let running = worker(&format!("http://{}", server.addr), &key, dir.path());

    let store = server.store.clone();
    eventually("the worker reported the stub missing", WAIT, || {
        let store = store.clone();
        async move {
            store
                .read(move |c| aurora_store::workers::list_tools(c, worker_id))
                .await
                .unwrap()
                .iter()
                .any(|(tool, _)| {
                    tool.name == common::TOOL
                        && tool.status == aurora_store::workers::ToolStatus::Missing
                })
        }
    })
    .await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(server.status(run).await, "queued");
    let reason = server
        .store
        .read(move |c| aurora_store::remote_runs::wait_reason(c, aurora_store::now_millis(), run))
        .await
        .unwrap();
    assert_eq!(reason, "no worker has stub");

    // The owner points at the right program: checked again, then claimed.
    let stub = common::stub_agent().to_string_lossy().into_owned();
    server
        .settings(worker_id, move |s| {
            s.tool_paths.insert(common::TOOL.into(), stub);
        })
        .await;
    let done = server
        .wait_status(run, &["succeeded", "failed"], WAIT)
        .await;
    assert_eq!(done["status"], "succeeded", "{done}");
    assert!(running.log().contains("stub missing"));
    server.assert_checks().await;
    running.stop().await;
}

/// Queues a run on its team's thread, which the stub tool would not be given
/// by itself. Returns the run and the thread's context.
async fn queue_on_a_thread(server: &Server, agent: i64, number: i64) -> (i64, i64) {
    let run = server.queue(agent, number).await;
    let context = server
        .store
        .write(move |tx| {
            threads::attach(tx, aurora_store::now_millis(), run)?;
            Ok(
                tx.query_row("SELECT context_id FROM run WHERE id = ?1", [run], |row| {
                    row.get(0)
                })?,
            )
        })
        .await
        .unwrap();
    (run, context)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_removed_threads_folder_goes_also_when_the_worker_was_offline() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    let server = Server::start(dir.path()).await;
    let (agent, _, key) = server.world(2, &["--lines", "1"], &work).await;
    let url = format!("http://{}", server.addr);
    let (run, context) = queue_on_a_thread(&server, agent, 1).await;
    let running = worker(&url, &key, dir.path());
    server.wait_status(run, &["succeeded"], WAIT).await;
    let folder = work.join("contexts").join(context.to_string());
    assert!(folder.is_dir());
    std::fs::write(folder.join("notes.txt"), "x").unwrap();
    running.stop().await;

    // The card is closed and its thread's time runs out with the worker gone.
    server
        .store
        .write(move |tx| {
            let done = projects::list_columns(tx, "TRK")?
                .into_iter()
                .find(|c| c.state_type == StateType::Completed)
                .unwrap()
                .id;
            let target = MoveTarget {
                column_id: done,
                ..MoveTarget::default()
            };
            let now = aurora_store::now_millis();
            issues::move_issue(tx, now, &common::owner(), "TRK", 1, target)?;
            thread_retention::set_keep_days(tx, now, &common::owner(), Some("1"))?;
            let later = now + 2 * 24 * 60 * 60 * 1000;
            assert!(thread_retention::remove(tx, later, context)?);
            Ok(())
        })
        .await
        .unwrap();
    assert!(folder.is_dir(), "nothing has told the worker yet");

    let running = worker(&url, &key, dir.path());
    eventually(
        "the folder is removed and the server told",
        WAIT,
        || async {
            let owed = server
                .store
                .read(|c| {
                    Ok(
                        c.query_row("SELECT COUNT(*) FROM worker_gone_folder", [], |row| {
                            row.get::<_, i64>(0)
                        })?,
                    )
                })
                .await
                .unwrap();
            owed == 0 && std::fs::read_dir(work.join("contexts")).unwrap().count() == 0
        },
    )
    .await;

    // The next thread does not take the removed one's id, or its folder.
    let (next, later) = queue_on_a_thread(&server, agent, 2).await;
    assert!(later > context);
    server.wait_status(next, &["succeeded"], WAIT).await;
    server.assert_checks().await;
    running.stop().await;
}
