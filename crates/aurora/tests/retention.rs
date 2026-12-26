//! Retention: transcripts trimmed by age and size, the database record that
//! comes with it, the sweep after a crash, and `aurora compact`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::common::harness::{Server, assert_checks_green};
use aurora::config::CompactConfig;
use aurora::retention::{Policy, run_pass};
use aurora::transcript::data_dir;
use aurora_store::agents::{self, NewAgent};
use aurora_store::auth::{self, Principal, Role, Scope};
use aurora_store::invariants;
use aurora_store::issues::{self, MoveTarget, NewIssue};
use aurora_store::projects::{self, StateType};
use aurora_store::retention;
use aurora_store::runs::{
    NewRun, Outcome, RunReason, RunStatus, create_run, finish_run, transcript_path,
};
use aurora_store::{Store, marker_path, now_millis, thread_retention, threads};

struct World {
    _dir: tempfile::TempDir,
    store: Store,
    data: PathBuf,
    runs: Vec<i64>,
}

fn new_run(agent: i64, number: i64) -> NewRun {
    NewRun {
        agent_id: agent,
        project: "TRK".into(),
        number,
        reason: RunReason::Assigned,
        trigger_event_id: None,
        message: Some("hello".into()),
        template_source: Some("builtin".into()),
        template_id: None,
        edited: false,
        boot_id: "boot-1".into(),
        failed: None,
        worktree_root: None,
        base_branch: None,
        comment_id: None,
        limits: None,
    }
}

fn write_transcript(data: &Path, id: i64, bytes: usize) {
    let path = transcript_path(data, id);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, vec![b'x'; bytes]).unwrap();
}

/// Three finished runs that ended at 1 000, 2 000 and 3 000 ms and a fourth
/// that is still going; each has a 100-byte transcript file.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let data = data_dir(&store);
    let runs = store
        .write(|tx| {
            let hash = auth::hash_password("a long enough password").unwrap();
            let owner = auth::create_owner(tx, 1, "Ada", &hash)?;
            let actor = Principal {
                user_id: owner.id,
                role: Role::Owner,
                scope: Scope::Write,
            };
            projects::create_project(tx, 1, &actor, "TRK", "Tracker", None)?;
            projects::create_issue_type(tx, 1, &actor, "TRK", "Task")?;
            for n in 0..4 {
                issues::create_issue(
                    tx,
                    2,
                    &actor,
                    "TRK",
                    NewIssue {
                        title: format!("issue {n}"),
                        ..NewIssue::default()
                    },
                )?;
            }
            let agent = agents::create_agent(
                tx,
                3,
                &actor,
                NewAgent {
                    name: Some("bot".into()),
                    command: "x".into(),
                    projects: vec!["TRK".into()],
                    ..NewAgent::default()
                },
            )?
            .id;
            let mut ids = Vec::new();
            for number in 1..=4 {
                let run = create_run(tx, 10, None, new_run(agent, number))?;
                if number <= 3 {
                    finish_run(
                        tx,
                        number * 1000,
                        None,
                        run.run.id,
                        Outcome::new(RunStatus::Succeeded),
                    )?;
                }
                ids.push(run.run.id);
            }
            Ok(ids)
        })
        .await
        .unwrap();
    for id in &runs {
        write_transcript(&data, *id, 100);
    }
    World {
        _dir: dir,
        store,
        data,
        runs,
    }
}

fn exists(world: &World, index: usize) -> bool {
    transcript_path(&world.data, world.runs[index]).exists()
}

async fn checks_pass(store: &Store) {
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
}

#[tokio::test]
async fn nothing_is_trimmed_when_no_limit_is_set() {
    let w = world().await;
    let done = run_pass(&w.store, &Policy::default(), true).await.unwrap();
    assert_eq!(done.transcripts_removed, 0);
    assert!((0..4).all(|i| exists(&w, i)));
    w.store.close().await;
}

#[tokio::test]
async fn age_removes_old_transcripts_and_never_an_active_runs() {
    let w = world().await;
    let policy = Policy {
        // Everything that ended at 3 000 ms or before is old now.
        transcripts_max_age: Some(Duration::from_secs(3600)),
        ..Policy::default()
    };
    let done = run_pass(&w.store, &policy, false).await.unwrap();
    assert_eq!(done.transcripts_removed, 3);
    assert_eq!(done.transcript_bytes_freed, 300);
    assert!(!exists(&w, 0) && !exists(&w, 1) && !exists(&w, 2));
    assert!(exists(&w, 3), "the run that is still going keeps its file");
    // The run rows stay and the checks pass with the files gone.
    checks_pass(&w.store).await;
    let again = run_pass(&w.store, &policy, false).await.unwrap();
    assert_eq!(again.transcripts_removed, 0);
    w.store.close().await;
}

#[tokio::test]
async fn size_removes_the_oldest_until_the_rest_fit() {
    let w = world().await;
    let policy = Policy {
        transcripts_max_bytes: Some(150),
        ..Policy::default()
    };
    let done = run_pass(&w.store, &policy, false).await.unwrap();
    // Three finished transcripts of 100 bytes: the two oldest go.
    assert_eq!(done.transcripts_removed, 2);
    assert!(!exists(&w, 0) && !exists(&w, 1));
    assert!(exists(&w, 2) && exists(&w, 3));
    checks_pass(&w.store).await;
    w.store.close().await;
}

#[tokio::test]
async fn a_file_left_after_a_crash_is_swept() {
    let w = world().await;
    let id = w.runs[0];
    // The crash: marked removed in the database, file not yet deleted.
    let marked = w
        .store
        .write(move |tx| retention::mark_transcript_removed(tx, id, now_millis()))
        .await
        .unwrap();
    assert!(marked);
    assert!(exists(&w, 0));
    let policy = Policy {
        transcripts_max_bytes: Some(u64::MAX),
        ..Policy::default()
    };
    let not_swept = run_pass(&w.store, &policy, false).await.unwrap();
    assert_eq!(not_swept.transcript_bytes_freed, 0);
    assert!(exists(&w, 0));
    let swept = run_pass(&w.store, &policy, true).await.unwrap();
    assert_eq!(swept.transcript_bytes_freed, 100);
    assert!(!exists(&w, 0));
    w.store.close().await;
}

/// The [`world`] with threads for the runs of cards 1 to 4. Card 1 closed long
/// ago, card 2 is open, card 3 closed just now, card 4 closed long ago with a
/// run still going. Threads are kept for one day. Returns the threads by card.
async fn thread_world() -> (World, Vec<i64>) {
    let w = world().await;
    let runs = w.runs.clone();
    let threads = w
        .store
        .write(move |tx| {
            let owner = Principal {
                user_id: 1,
                role: Role::Owner,
                scope: Scope::Write,
            };
            let done = projects::list_columns(tx, "TRK")?
                .into_iter()
                .find(|c| c.state_type == StateType::Completed)
                .unwrap()
                .id;
            let mut ids = Vec::new();
            for run in &runs {
                threads::attach(tx, 10, *run)?;
                ids.push(tx.query_row(
                    "SELECT context_id FROM run WHERE id = ?1",
                    [run],
                    |row| row.get::<_, i64>(0),
                )?);
            }
            for (number, at) in [(1, 5000), (3, now_millis()), (4, 5000)] {
                let target = MoveTarget {
                    column_id: done,
                    ..MoveTarget::default()
                };
                issues::move_issue(tx, at, &owner, "TRK", number, target)?;
            }
            thread_retention::set_keep_days(tx, 20, &owner, Some("1"))?;
            Ok(ids)
        })
        .await
        .unwrap();
    for id in &threads {
        let folder = folder_of(&w.data, *id);
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("notes.txt"), b"x").unwrap();
    }
    (w, threads)
}

fn folder_of(data: &Path, context: i64) -> PathBuf {
    data.join("contexts").join(context.to_string())
}

fn folders(data: &Path) -> usize {
    std::fs::read_dir(data.join("contexts")).unwrap().count()
}

fn saved_threads(db: &Path) -> Vec<i64> {
    let conn = aurora_store::rusqlite::Connection::open(db).unwrap();
    conn.prepare("SELECT session_id FROM card_thread ORDER BY session_id")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[tokio::test]
async fn threads_of_long_closed_cards_go_and_the_others_stay() {
    let (w, ids) = thread_world().await;
    let second = ids[1];
    let key = w
        .store
        .read(move |c| threads::build_key(c, second))
        .await
        .unwrap();
    let done = run_pass(&w.store, &Policy::default(), false).await.unwrap();
    assert_eq!(done.threads_removed, 1);
    assert_eq!(saved_threads(w.store.path()), ids[1..]);
    assert!(!folder_of(&w.data, ids[0]).exists());
    assert!(ids[1..].iter().all(|id| folder_of(&w.data, *id).is_dir()));
    assert_eq!(folders(&w.data), 3, "nothing is left set aside");
    let after = w
        .store
        .read(move |c| threads::build_key(c, second))
        .await
        .unwrap();
    assert_eq!(after, key, "the team keeps its build folder");
    checks_pass(&w.store).await;
    let again = run_pass(&w.store, &Policy::default(), false).await.unwrap();
    assert_eq!(again.threads_removed, 0);
    w.store.close().await;
}

#[tokio::test]
async fn threads_stay_for_ever_without_the_setting() {
    let (w, ids) = thread_world().await;
    w.store
        .write(|tx| Ok(tx.execute("UPDATE setting SET value = NULL", [])?))
        .await
        .unwrap();
    let done = run_pass(&w.store, &Policy::default(), false).await.unwrap();
    assert_eq!(done.threads_removed, 0);
    assert_eq!(saved_threads(w.store.path()), ids);
    w.store.close().await;
}

#[tokio::test]
async fn a_kill_while_a_thread_is_removed_leaves_it_whole_or_gone() {
    for point in ["thread_mid_remove", "thread_before_delete"] {
        let (w, ids) = thread_world().await;
        // The going run would be settled by the server's start.
        let last = w.runs[3];
        w.store
            .write(move |tx| {
                finish_run(tx, 5000, None, last, Outcome::new(RunStatus::Succeeded)).map(drop)
            })
            .await
            .unwrap();
        w.store.close().await;
        let db = w._dir.path().join("test.db");
        let fast = ["--retention-every-secs", "1"];

        let mut server = Server::spawn_full(&db, Some(point), &[], &fast);
        assert!(
            server.wait_exit(Duration::from_secs(60)).is_some(),
            "{point}: still running"
        );
        drop(server);
        let left = saved_threads(&db);
        if point == "thread_mid_remove" {
            assert_eq!(left, ids, "{point}: nothing was committed");
        } else {
            assert!(!left.contains(&ids[0]), "{point}: the removal committed");
        }
        assert_checks_green(&db, point);

        let mut server = Server::spawn_full(&db, None, &[], &fast);
        server.wait_ready(Duration::from_secs(60)).expect("ready");
        let started = std::time::Instant::now();
        while saved_threads(&db).contains(&ids[0])
            || std::fs::read_dir(w.data.join("contexts"))
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().ends_with(".removing"))
        {
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "{point}: not finished\n{}",
                server.log_text()
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        server.kill();
        assert!(
            saved_threads(&db).contains(&ids[1]),
            "{point}: the open card"
        );
        assert!(folder_of(&w.data, ids[1]).is_dir(), "{point}");
        assert!(!folder_of(&w.data, ids[0]).exists(), "{point}");
        assert_checks_green(&db, point);
    }
}

#[tokio::test]
async fn compact_refuses_while_the_marker_exists_and_otherwise_shrinks_the_file() {
    let w = world().await;
    let db = w.store.path().to_path_buf();
    w.store
        .write(|tx| {
            tx.execute_batch("CREATE TABLE junk (b BLOB);")?;
            for _ in 0..100 {
                tx.execute("INSERT INTO junk VALUES (zeroblob(20000))", [])?;
            }
            Ok(())
        })
        .await
        .unwrap();
    w.store
        .write(|tx| Ok(tx.execute("DELETE FROM junk", [])?))
        .await
        .unwrap();
    let config = CompactConfig {
        db_path: db.clone(),
        allow_unsafe_location: true,
    };
    // The open store holds the marker, as a running server would.
    assert!(marker_path(&db).exists());
    let refused = aurora::compact::compact(&config).await;
    assert!(refused.is_err(), "a server holds the file");
    w.store.close().await;
    assert!(!marker_path(&db).exists());

    let (before, after) = aurora::compact::compact(&config).await.unwrap();
    assert!(after < before, "{after} should be below {before}");
    assert!(!marker_path(&db).exists(), "the marker is released");
    let store = Store::open(&db).unwrap();
    checks_pass(&store).await;
    store.close().await;
}
