//! Validation runs against a real server and repository, with this test binary
//! as the command a definition runs. Needs `git` on `PATH`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use aurora_store::Store;
use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::issues::{self, NewIssue};
use aurora_store::projects;
use aurora_store::test_definitions::{self, NewTestDefinition};
use serde_json::{Value, json};

use crate::common::change;
use crate::common::harness::{Server, bootstrap, request};

const RUNS: &str = "/api/v1/projects/TRK/validation-runs";
const FAKE: &str = "VALIDATION_FAKE";
const BEAT: &str = "VALIDATION_BEAT";

/// The command of the definitions: does nothing in an ordinary test run.
#[test]
fn fake_command() {
    let Ok(mode) = std::env::var(FAKE) else {
        return;
    };
    let mut out = std::io::stdout();
    match mode.as_str() {
        "pass" => {
            // `a.txt` is in the tested revision and not in the base branch.
            writeln!(out, "has a.txt: {}", Path::new("a.txt").is_file()).unwrap();
        }
        "fail" => std::process::exit(3),
        "spam" => {
            for _ in 0..2000 {
                writeln!(out, "{}", "x".repeat(100)).unwrap();
            }
            writeln!(out, "the end").unwrap();
        }
        // A grandchild that keeps writing for as long as it lives.
        "tree" => {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(FAKE_ARGS)
                .env(FAKE, "beat")
                .spawn()
                .unwrap();
            child.wait().unwrap();
        }
        "beat" => {
            let path = std::env::var_os(BEAT).unwrap();
            // Ends by itself in case the server fails to end it.
            for _ in 0..600 {
                let mut file = std::fs::File::options()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .unwrap();
                file.write_all(b".").unwrap();
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        other => panic!("unknown mode {other}"),
    }
}

const FAKE_ARGS: [&str; 3] = ["validation_api::fake_command", "--exact", "--nocapture"];

struct World {
    dir: tempfile::TempDir,
    db: PathBuf,
    owner: String,
    work: String,
}

impl World {
    fn beat(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

/// Project TRK whose task 1 has a change with one revision, and definitions
/// 1 `pass`, 2 `fail`, 3 `spam`, 4 `slow` (times out) and 5 `hang`.
fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("test.db");
    let owner = bootstrap(&db);
    let (repo, work) = change::repository(&dir.path().join("repo"), "aurora/TRK-1-run1", false);
    let exe = std::env::current_exe().unwrap().display().to_string();
    let definitions = [
        ("pass", "pass", 60),
        ("fail", "fail", 60),
        ("spam", "spam", 60),
        ("slow", "tree", 5),
        ("hang", "tree", 600),
    ]
    .map(|(name, mode, timeout)| {
        let beat = dir.path().join(name).display().to_string();
        NewTestDefinition {
            name: name.into(),
            command: std::iter::once(exe.clone())
                .chain(FAKE_ARGS.map(String::from))
                .collect(),
            env: [(FAKE.into(), mode.into()), (BEAT.into(), beat)].into(),
            timeout_seconds: Some(timeout),
            ..NewTestDefinition::default()
        }
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    runtime.block_on(async {
        let store = Store::open(&db).unwrap();
        store
            .write(move |tx| {
                let owner = Principal {
                    user_id: 1,
                    role: Role::Owner,
                    scope: Scope::Write,
                };
                projects::create_project(tx, 1, &owner, "TRK", "Tracker", None)?;
                projects::create_issue_type(tx, 1, &owner, "TRK", "Task")?;
                let issue = NewIssue {
                    title: "work".into(),
                    ..NewIssue::default()
                };
                issues::create_issue(tx, 1, &owner, "TRK", issue)?;
                for new in definitions {
                    test_definitions::create(tx, 1, &owner, "TRK", new)?;
                }
                Ok(())
            })
            .await
            .unwrap();
        change::seed(&store, 1, "TRK", 1, "bot", &repo, work.clone()).await;
        store.close().await;
    });
    World {
        dir,
        db,
        owner,
        work,
    }
}

fn serve(world: &World) -> Server {
    let mut server = Server::spawn(&world.db, None);
    server.wait_ready(Duration::from_secs(30)).unwrap();
    server
}

fn start(world: &World, server: &Server, definition: i64, id: Option<&str>) -> Value {
    let body = json!({"definition_id": definition, "revision_id": 1});
    let made = request(&server.addr, &world.owner, "POST", RUNS, Some(&body), id).unwrap();
    assert_eq!(made.status, 201, "{}", made.body);
    made.json()
}

fn read(world: &World, server: &Server, path: &str) -> Value {
    let found = request(&server.addr, &world.owner, "GET", path, None, None).unwrap();
    assert_eq!(found.status, 200, "{}", found.body);
    found.json()
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(
            started.elapsed() < Duration::from_secs(60),
            "gave up waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn finished(world: &World, server: &Server, run: &Value) -> Value {
    let path = format!("{RUNS}/{}", run["id"]);
    let mut found = Value::Null;
    wait_for("the run to end", || {
        found = read(world, server, &path);
        found["state"] != "queued" && found["state"] != "running"
    });
    found
}

/// The command's grandchild wrote something and has stopped writing.
fn assert_tree_gone(beat: &Path) {
    let size = || std::fs::metadata(beat).map(|m| m.len()).unwrap_or(0);
    let before = size();
    assert!(before > 0, "the grandchild never ran");
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(size(), before, "the grandchild is still running");
}

#[test]
fn runs_end_as_the_command_did() {
    let world = world();
    let server = serve(&world);

    let queued = start(&world, &server, 1, Some("validation-0001"));
    assert_eq!(queued["state"], "queued");
    assert_eq!(queued["revision"], world.work.as_str());
    let again = start(&world, &server, 1, Some("validation-0001"));
    assert_eq!(again, queued);

    let passed = finished(&world, &server, &queued);
    assert_eq!(passed["state"], "passed", "{passed}");
    assert_eq!(passed["exit_code"], 0);
    assert!(passed["duration_ms"].as_i64().is_some(), "{passed}");
    let output = passed["output"].as_str().unwrap();
    assert!(output.contains("has a.txt: true"), "{output}");

    let failed = finished(&world, &server, &start(&world, &server, 2, None));
    assert_eq!(failed["state"], "failed", "{failed}");
    assert_eq!(failed["exit_code"], 3);

    let long = finished(&world, &server, &start(&world, &server, 3, None));
    assert_eq!(long["output_cut"], true);
    let output = long["output"].as_str().unwrap();
    assert!(output.len() <= 64 * 1024, "{}", output.len());
    assert!(output.contains("the end"));

    let slow = finished(&world, &server, &start(&world, &server, 4, None));
    assert_eq!(slow["state"], "inconclusive", "{slow}");
    assert!(slow["note"].as_str().unwrap().contains("time limit"));
    assert_tree_gone(&world.beat("slow"));

    let listed = read(&world, &server, &format!("{RUNS}?number=1"));
    assert_eq!(listed["validation_runs"].as_array().unwrap().len(), 4);
    let copies = world.dir.path().join("validation");
    wait_for("the copies to be removed", || {
        std::fs::read_dir(&copies).is_ok_and(|mut entries| entries.next().is_none())
    });
}

#[test]
fn completing_a_task_runs_what_the_policy_lists_for_it() {
    let world = world();
    let server = serve(&world);
    let call = |method: &str, path: &str, body: Option<Value>| {
        let done = request(
            &server.addr,
            &world.owner,
            method,
            path,
            body.as_ref(),
            None,
        )
        .unwrap();
        assert!(done.status < 300, "{}", done.body);
        done.json()
    };
    let workflow = json!({"definition": {"name": "tests", "links": [
        {"key": "r", "on": "issue.completed",
         "action": {"kind": "require_tests", "definitions": ["pass"]}},
    ]}});
    call("POST", "/api/v1/projects/TRK/workflows", Some(workflow));
    call("POST", "/api/v1/projects/TRK/workflows/tests/enable", None);
    let columns = call("GET", "/api/v1/projects/TRK/columns", None);
    let done = columns
        .as_array()
        .unwrap()
        .iter()
        .find(|column| column["state_type"] == "completed")
        .unwrap()["id"]
        .clone();
    let path = "/api/v1/projects/TRK/issues/1/move";
    call("POST", path, Some(json!({ "column_id": done })));

    let mut run = Value::Null;
    wait_for("the triggered run", || {
        run = call("GET", RUNS, None)["validation_runs"][0].clone();
        run["state"] == "passed"
    });
    assert_eq!(run["trigger"], "task_completion", "{run}");
}

#[test]
fn a_run_cut_off_by_a_killed_server_is_inconclusive_after_the_restart() {
    let world = world();
    let mut server = serve(&world);
    let run = start(&world, &server, 5, None);
    let beat = world.beat("hang");
    wait_for("the command to run", || beat.is_file());
    server.kill();

    let server = serve(&world);
    let found = read(&world, &server, &format!("{RUNS}/{}", run["id"]));
    assert_eq!(found["state"], "inconclusive", "{found}");
    assert_tree_gone(&beat);
    let left = std::fs::read_dir(world.dir.path().join("validation"))
        .unwrap()
        .count();
    assert_eq!(left, 0);
}

#[test]
fn a_workflow_test_block_runs_the_test_and_takes_its_branch() {
    let world = world();
    let server = serve(&world);
    let call = |method: &str, path: &str, body: Option<Value>| {
        let done = request(
            &server.addr,
            &world.owner,
            method,
            path,
            body.as_ref(),
            None,
        )
        .unwrap();
        assert!(done.status < 300, "{}", done.body);
        done.json()
    };
    for (name, definition) in [("good", "pass"), ("bad", "fail")] {
        let workflow = json!({"name": name, "links": [
            {"key": "test", "on": "issue.updated", "settle_seconds": 0,
             "action": {"kind": "run_test", "definition": definition}},
            {"key": "yes", "after": "test", "branch": "pass",
             "action": {"kind": "comment", "text": format!("{name} passed")}},
            {"key": "no", "after": "test", "branch": "fail",
             "action": {"kind": "comment", "text": format!("{name} failed")}}
        ]});
        let body = json!({ "definition": workflow });
        call("POST", "/api/v1/projects/TRK/workflows", Some(body));
        let enable = format!("/api/v1/projects/TRK/workflows/{name}/enable");
        call("POST", &enable, None);
    }
    let task = "/api/v1/projects/TRK/issues/1";
    call("PATCH", task, Some(json!({"title": "changed"})));
    let comments = format!("{task}/comments");
    wait_for("both branches", || {
        let found = read(&world, &server, &comments).to_string();
        found.contains("good passed") && found.contains("bad failed")
    });
    let found = read(&world, &server, &comments).to_string();
    assert!(!found.contains("good failed"), "{found}");
    assert!(!found.contains("bad passed"), "{found}");
}
