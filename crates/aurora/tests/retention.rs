//! Retention: transcripts trimmed by age and size, the database record that
//! comes with it, the sweep after a crash, and `aurora compact`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use aurora::config::CompactConfig;
use aurora::retention::{Policy, run_pass};
use aurora::transcript::data_dir;
use aurora_store::agents::{self, NewAgent};
use aurora_store::auth::{self, Principal, Role, Scope};
use aurora_store::invariants;
use aurora_store::issues::{self, NewIssue};
use aurora_store::projects;
use aurora_store::retention;
use aurora_store::runs::{
    NewRun, Outcome, RunReason, RunStatus, create_run, finish_run, transcript_path,
};
use aurora_store::{Store, marker_path, now_millis};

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
