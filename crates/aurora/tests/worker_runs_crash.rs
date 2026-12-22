//! Remote runs across a server crash, against the real binary: a hard kill
//! while a worker holds a run leaves the run to its worker (it reports after
//! the restart), and a worker that never comes back loses the run when the
//! lease runs out. A batch of output the server wrote but never recorded is
//! cut off at the restart and appended once when the worker resends it. The
//! checks stay green throughout.

use std::path::Path;
use std::time::{Duration, Instant};

use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::workers;
use serde_json::{Value, json};

use crate::common;
use common::harness::{Server, assert_checks_green, bootstrap, count, request};

const READY: Duration = Duration::from_secs(60);
const ENV: &[(&str, &str)] = &[("AURORA_PUBLIC_URL", "http://127.0.0.1:9")];

fn ok(addr: &str, key: &str, method: &str, path: &str, body: Option<&Value>) -> Value {
    let reply = request(addr, key, method, path, body, None).expect("answered");
    assert!(
        reply.is_success(),
        "{method} {path}: {} {}",
        reply.status,
        reply.body
    );
    serde_json::from_str(reply.body.trim()).unwrap_or(Value::Null)
}

/// A project, an agent placed on a worker, a paired worker and a run it
/// claimed and started. Returns (worker key, worker id, run id, lease id).
fn remote_run(addr: &str, owner: &str) -> (String, i64, i64, String) {
    ok(
        addr,
        owner,
        "POST",
        "/api/v1/projects",
        Some(&json!({"key": "TRK", "name": "Tracker"})),
    );
    ok(
        addr,
        owner,
        "POST",
        "/api/v1/projects/TRK/issue-types",
        Some(&json!({"name": "Task"})),
    );
    ok(
        addr,
        owner,
        "POST",
        "/api/v1/projects/TRK/issues",
        Some(&json!({"title": "work"})),
    );
    let agent = ok(
        addr,
        owner,
        "POST",
        "/api/v1/agents",
        Some(
            &json!({"name": "remote", "command": "claude", "placement": "worker",
                     "tool": "claude", "projects": ["TRK"]}),
        ),
    )["id"]
        .as_i64()
        .expect("an agent");
    let code = ok(addr, owner, "POST", "/api/v1/workers/pairing-codes", None)["code"]
        .as_str()
        .expect("a code")
        .to_string();
    let paired = request(
        addr,
        "",
        "POST",
        "/api/v1/worker/pair",
        Some(&json!({"code": code, "name": "OFFICE-PC"})),
        None,
    )
    .expect("answered");
    assert_eq!(paired.status, 201, "{}", paired.body);
    let key = paired.json()["key"].as_str().expect("a key").to_string();
    let worker = paired.json()["worker"]["id"].as_i64().expect("an id");
    let run = ok(
        addr,
        owner,
        "POST",
        &format!("/api/v1/agents/{agent}/runs"),
        Some(&json!({"issue": "TRK-1"})),
    )["id"]
        .as_i64()
        .expect("a run");
    let tools = json!([{"name": "claude", "version": "1.0", "path": "claude",
                        "status": "ok", "signed_in": "unknown"}]);
    let answer = ok(
        addr,
        &key,
        "POST",
        "/api/v1/worker/poll",
        Some(&json!({"runs": [], "tools": tools})),
    );
    assert_eq!(answer["offer"]["run_id"], run, "{answer}");
    let lease = answer["offer"]["lease_id"]
        .as_str()
        .expect("a lease")
        .to_string();
    ok(
        addr,
        &key,
        "POST",
        &format!("/api/v1/worker/runs/{run}/started"),
        Some(&json!({"lease_id": lease, "pid": 4242})),
    );
    (key, worker, run, lease)
}

fn status(db: &Path, run: i64) -> String {
    let conn = aurora_store::rusqlite::Connection::open_with_flags(
        db,
        aurora_store::rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("open read-only");
    conn.busy_timeout(Duration::from_secs(5)).expect("timeout");
    conn.query_row("SELECT status FROM run WHERE id = ?1", [run], |r| r.get(0))
        .expect("the run")
}

/// The worker's lease setting, set offline as the owner would on the page,
/// and the run's lease as if it had been granted long ago (a lease already
/// granted is never shortened, so the test ages it instead of waiting).
fn set_lease(db: &Path, worker: i64, run: i64, secs: u32) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("a runtime");
    runtime.block_on(async {
        let store = aurora_store::Store::open(db).expect("open");
        let owner = Principal {
            user_id: 1,
            role: Role::Owner,
            scope: Scope::Write,
        };
        store
            .write(move |tx| {
                let mut settings = workers::settings(tx, worker)?.settings;
                settings.lease_secs = secs;
                workers::update_settings(
                    tx,
                    aurora_store::now_millis(),
                    &owner,
                    worker,
                    None,
                    &settings,
                )?;
                tx.execute(
                    "UPDATE run SET lease_until = ?1 WHERE id = ?2",
                    [aurora_store::now_millis() - 60_000, run],
                )?;
                Ok(())
            })
            .await
            .expect("settings");
        store.close().await;
    });
}

#[test]
fn a_killed_server_leaves_a_remote_run_to_its_worker() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = Server::spawn_with(&db, None, ENV);
    server.wait_ready(READY).expect("ready");
    let (key, _, run, lease) = remote_run(&server.addr, &owner);
    assert_eq!(status(&db, run), "running");

    server.kill();
    assert_eq!(status(&db, run), "running");

    let mut server = Server::spawn_with(&db, None, ENV);
    server.wait_ready(READY).expect("ready after the crash");
    let addr = server.addr.clone();
    // Start-up did not interrupt it: its process is the worker's.
    let detail = ok(&addr, &owner, "GET", &format!("/api/v1/runs/{run}"), None);
    assert_eq!(detail["status"], "running", "{detail}");
    assert_eq!(detail["reaped"], Value::Null);

    // The worker, which kept going, reports as usual.
    let beat = ok(
        &addr,
        &key,
        "POST",
        "/api/v1/worker/poll",
        Some(&json!({"runs": [{"run_id": run, "lease_id": lease}]})),
    );
    assert_eq!(beat["renewed"], json!([run]), "{beat}");
    let done = ok(
        &addr,
        &key,
        "POST",
        &format!("/api/v1/worker/runs/{run}/finish"),
        Some(&json!({"lease_id": lease, "end": "exited", "exit_code": 0})),
    );
    assert_eq!(done["run"]["status"], "succeeded", "{done}");
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM event WHERE kind = 'run.finished'"
        ),
        1
    );
    server.kill();
    assert_checks_green(&db, "after the remote run finished");
}

#[test]
fn a_lease_runs_out_when_the_worker_never_comes_back() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = Server::spawn_with(&db, None, ENV);
    server.wait_ready(READY).expect("ready");
    let (key, worker, run, lease) = remote_run(&server.addr, &owner);

    server.kill();
    set_lease(&db, worker, run, workers::MIN_LEASE_SECS);

    let mut server = Server::spawn_with(&db, None, ENV);
    server.wait_ready(READY).expect("ready after the crash");
    let addr = server.addr.clone();
    assert_eq!(status(&db, run), "running");

    // Nobody polls; after a full lease from the restart the reaper ends it.
    let deadline = Instant::now() + Duration::from_secs(u64::from(workers::MIN_LEASE_SECS) + 30);
    while status(&db, run) == "running" {
        assert!(
            Instant::now() < deadline,
            "the lease never ran out:\n{}",
            server.log_text()
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    let detail = ok(&addr, &owner, "GET", &format!("/api/v1/runs/{run}"), None);
    assert_eq!(detail["status"], "interrupted", "{detail}");
    assert_eq!(detail["error"], "worker lost");
    assert_eq!(
        count(
            &db,
            "SELECT COUNT(*) FROM comment WHERE body LIKE '%stopped answering%'"
        ),
        1,
        "the card says why"
    );

    // The worker wakes up: it is told to abandon the run.
    let beat = ok(
        &addr,
        &key,
        "POST",
        "/api/v1/worker/poll",
        Some(&json!({"runs": [{"run_id": run, "lease_id": lease}]})),
    );
    assert_eq!(beat["abandon"], json!([run]), "{beat}");
    server.kill();
    assert_checks_green(&db, "after the lease ran out");
}

/// The output text of a run's transcript file, as the live view shows it.
fn transcript_text(db: &Path, run: i64) -> String {
    let path = db
        .parent()
        .expect("a folder")
        .join("transcripts")
        .join(format!("{run}.log"));
    aurora::transcript::read_text(&path)
        .expect("readable")
        .unwrap_or_default()
}

fn output(addr: &str, key: &str, run: i64, lease: &str, offset: usize, data: &str) -> Value {
    ok(
        addr,
        key,
        "POST",
        &format!("/api/v1/worker/runs/{run}/output"),
        Some(&json!({"lease_id": lease, "offset": offset, "stream": "o", "data": data})),
    )
}

#[test]
fn a_batch_cut_by_a_crash_is_appended_once_when_resent() {
    let dir = tempfile::tempdir().expect("a folder");
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let mut server = Server::spawn_with(&db, None, ENV);
    server.wait_ready(READY).expect("ready");
    let (key, _, run, lease) = remote_run(&server.addr, &owner);
    let first = output(&server.addr, &key, run, &lease, 0, "one\n");
    assert_eq!(first["offset"], 4, "{first}");
    server.kill();

    // The second batch reaches the file, then the server dies before the
    // store records it.
    let mut server = Server::spawn_with(&db, Some("run_after_transcript_write"), ENV);
    server.wait_ready(READY).expect("ready with the failpoint");
    let cut = request(
        &server.addr,
        &key,
        "POST",
        &format!("/api/v1/worker/runs/{run}/output"),
        Some(&json!({"lease_id": lease, "offset": 4, "stream": "o", "data": "two\n"})),
        None,
    );
    assert!(!cut.is_ok_and(|r| r.is_success()));
    assert!(
        server.wait_exit(Duration::from_secs(30)).is_some(),
        "the failpoint ends the server:\n{}",
        server.log_text()
    );
    assert_eq!(
        transcript_text(&db, run),
        "one\ntwo\n",
        "the batch hit the file"
    );
    assert_checks_green(&db, "after the crash mid-batch");

    // The worker resends from what the server recorded: once, not twice.
    let mut server = Server::spawn_with(&db, None, ENV);
    server.wait_ready(READY).expect("ready after the crash");
    let addr = server.addr.clone();
    let gap = request(
        &addr,
        &key,
        "POST",
        &format!("/api/v1/worker/runs/{run}/output"),
        Some(&json!({"lease_id": lease, "offset": 8, "stream": "o", "data": "three\n"})),
        None,
    )
    .expect("answered");
    assert_eq!(gap.status, 409, "{}", gap.body);
    assert_eq!(gap.json()["expected_offset"], 4);
    let again = output(&addr, &key, run, &lease, 4, "two\nthree\n");
    assert_eq!(again["offset"], 14, "{again}");
    assert_eq!(transcript_text(&db, run), "one\ntwo\nthree\n");

    let done = ok(
        &addr,
        &key,
        "POST",
        &format!("/api/v1/worker/runs/{run}/finish"),
        Some(&json!({"lease_id": lease, "end": "exited", "exit_code": 0})),
    );
    assert_eq!(done["run"]["status"], "succeeded", "{done}");
    server.kill();
    assert_checks_green(&db, "after the streamed run finished");
}
