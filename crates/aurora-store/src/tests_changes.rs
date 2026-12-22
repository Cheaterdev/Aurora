//! Migration 0078 and a task's change: written by the end of a run with its
//! revision and events in one transaction, one revision per run, repeat-safe,
//! the state moves, the read, and replay agreement.

use rusqlite::Connection;
use serde_json::Value;

use crate::agents::{self, NewAgent};
use crate::changes::{self, ChangeState};
use crate::events::{self, EventFilter};
use crate::invariants;
use crate::migrations::MIGRATIONS;
use crate::outcome::RepoEvidence;
use crate::projects::{ProjectPatch, Rejection};
use crate::runs::{
    NewRun, Outcome, RunReason, RunStatus, WorktreeEnd, create_run, finish_run, mark_running,
    record_worktree,
};
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::{projects, test_actor};
use crate::{OpenOptions, Store, StoreError};

fn abs(name: &str) -> String {
    std::env::temp_dir()
        .join(format!("aurora-tests-{name}"))
        .display()
        .to_string()
}

async fn world() -> (tempfile::TempDir, Store, i64) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let repo = abs("changes-repo");
    let agent = store
        .write(move |tx| {
            let actor = test_actor(tx);
            projects::create_project(tx, 1, "AA", "Tracker", None)?;
            projects::create_issue_type(tx, 1, "AA", "Task")?;
            for n in 0..2 {
                issues::create_issue(
                    tx,
                    2,
                    "AA",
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
                    projects: vec!["AA".into()],
                    ..NewAgent::default()
                },
            )?;
            crate::projects::update_project(
                tx,
                4,
                &actor,
                "AA",
                ProjectPatch {
                    repo_path: Some(Some(repo)),
                    base_branch: Some(Some("main".into())),
                    ..ProjectPatch::default()
                },
            )?;
            Ok(agent.id)
        })
        .await
        .unwrap();
    (dir, store, agent)
}

/// A run of issue `number` with a planned working copy, marked running.
async fn running(store: &Store, agent: i64, number: i64, at: i64) -> i64 {
    let root = abs("changes-data");
    let id = store
        .write(move |tx| {
            create_run(
                tx,
                at,
                None,
                NewRun {
                    agent_id: agent,
                    project: "AA".into(),
                    number,
                    reason: RunReason::Manual,
                    trigger_event_id: None,
                    message: Some("hello".into()),
                    template_source: Some("inline".into()),
                    template_id: None,
                    edited: true,
                    boot_id: "boot-1".into(),
                    failed: None,
                    worktree_root: Some(root),
                    base_branch: None,
                    comment_id: None,
                    limits: None,
                },
            )
        })
        .await
        .unwrap()
        .run
        .id;
    store
        .write(move |tx| mark_running(tx, at + 1, id, 5))
        .await
        .unwrap();
    id
}

fn committed(head: &str) -> WorktreeEnd {
    // Everything is committed: nothing is left uncommitted to count.
    WorktreeEnd::kept(true, 0, 1, None)
        .with_files(vec!["src/a.rs".into(), "b.txt".into()], false)
        .with_evidence(RepoEvidence {
            head: head.into(),
            head_moved: true,
            commit_count: 1,
            last_commit: Some(head.into()),
            last_subject: Some("add a".into()),
            ..RepoEvidence::default()
        })
}

fn uncommitted() -> WorktreeEnd {
    WorktreeEnd::kept(true, 1, 0, None)
        .with_files(vec!["left.txt".into()], false)
        .with_evidence(RepoEvidence {
            head: "b".repeat(40),
            head_moved: false,
            uncommitted: vec!["left.txt".into()],
            uncommitted_count: 1,
            untracked_count: 1,
            ..RepoEvidence::default()
        })
}

async fn finish(store: &Store, id: i64, at: i64, end: WorktreeEnd) {
    store
        .write(move |tx| {
            let mut outcome = Outcome::new(RunStatus::Succeeded);
            outcome.worktree = Some(end);
            finish_run(tx, at, None, id, outcome)
        })
        .await
        .unwrap();
}

async fn change_of(store: &Store, number: i64) -> Option<changes::Change> {
    store
        .read(move |c| changes::for_issue(c, "AA", number))
        .await
        .unwrap()
}

async fn events_of(store: &Store, kind: &'static str) -> Vec<events::Event> {
    store
        .read(move |c| {
            events::read_events(
                c,
                0,
                Some(500),
                &EventFilter {
                    kind_prefix: Some(kind.to_string()),
                    ..EventFilter::default()
                },
            )
        })
        .await
        .unwrap()
}

async fn assert_green(store: &Store) {
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
}

fn rejection(err: StoreError) -> Rejection {
    match err {
        StoreError::Rejected(r) => r,
        other => panic!("expected a rejection, got {other}"),
    }
}

#[tokio::test]
async fn a_version_seventy_seven_database_gets_empty_change_tables() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..77]).unwrap();
    assert_eq!(old.schema_version(), 77);
    old.close().await;
    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    assert!(store.open_report().backup.is_some(), "a backup was taken");
    store.close().await;
    let raw = Connection::open(&path).unwrap();
    let count = |table: &str| -> i64 {
        raw.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(count("change"), 0);
    assert_eq!(count("change_revision"), 0);
}

#[tokio::test]
async fn a_run_with_a_commit_makes_a_change_with_one_revision_and_its_events() {
    let (_dir, store, agent) = world().await;
    assert_eq!(change_of(&store, 1).await, None);
    let run = running(&store, agent, 1, 10).await;
    finish(&store, run, 20, committed(&"c".repeat(40))).await;

    let change = change_of(&store, 1).await.expect("a change");
    assert_eq!(change.provider, "git");
    assert_eq!(change.state, ChangeState::Open);
    assert!(
        change.identifier.starts_with("aurora/AA-1-run"),
        "{}",
        change.identifier
    );
    assert_eq!((change.project.as_str(), change.number), ("AA", 1));
    assert_eq!((change.created, change.updated), (20, 20));
    assert_eq!(change.revisions.len(), 1);
    let revision = &change.revisions[0];
    assert_eq!(revision.revision, "c".repeat(40));
    assert_eq!(revision.run_id, run);
    assert_eq!(revision.created, 20);
    assert_eq!(revision.files_changed, 2);
    assert_eq!(revision.files, vec!["src/a.rs", "b.txt"]);
    assert_eq!(revision.subject.as_deref(), Some("add a"));

    let created = events_of(&store, "change.created").await;
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].entity_kind, "change");
    assert_eq!(created[0].entity_id, change.id);
    assert_eq!(created[0].payload["state"], "open");
    assert_eq!(created[0].payload["number"], 1);
    let added = events_of(&store, "change.revision_added").await;
    assert_eq!(added.len(), 1);
    assert_eq!(added[0].payload["run_id"], run);
    assert_eq!(added[0].payload["revision_id"], revision.id);
    // Both commit with the end of the run.
    let finished = events_of(&store, "run.finished").await;
    assert_eq!(finished.len(), 1);
    assert!(added[0].id < finished[0].id);
    assert_green(&store).await;
}

#[tokio::test]
async fn a_second_run_adds_a_second_revision_and_a_repeated_end_adds_nothing() {
    let (_dir, store, agent) = world().await;
    let first = running(&store, agent, 1, 10).await;
    finish(&store, first, 20, committed(&"c".repeat(40))).await;
    let second = running(&store, agent, 1, 30).await;
    finish(&store, second, 40, committed(&"d".repeat(40))).await;

    let change = change_of(&store, 1).await.unwrap();
    let runs: Vec<i64> = change.revisions.iter().map(|r| r.run_id).collect();
    assert_eq!(runs, vec![first, second]);
    assert_eq!(change.updated, 40);
    assert_eq!(events_of(&store, "change.created").await.len(), 1);
    assert_eq!(events_of(&store, "change.revision_added").await.len(), 2);

    // The same end again, by either path, changes nothing.
    finish(&store, second, 41, committed(&"e".repeat(40))).await;
    let late = store
        .write(move |tx| record_worktree(tx, second, &committed(&"f".repeat(40))))
        .await
        .unwrap();
    assert!(!late);
    let again = change_of(&store, 1).await.unwrap();
    assert_eq!(again, change);
    assert_eq!(events_of(&store, "change.revision_added").await.len(), 2);

    // Another task has its own change.
    assert_eq!(change_of(&store, 2).await, None);
    assert_green(&store).await;
}

#[tokio::test]
async fn a_cancelled_run_settled_later_still_records_its_revision() {
    let (_dir, store, agent) = world().await;
    let run = running(&store, agent, 1, 10).await;
    store
        .write(move |tx| {
            finish_run(
                tx,
                12,
                Some(crate::tests_support::TEST_USER_ID),
                run,
                Outcome::new(RunStatus::Canceled),
            )
        })
        .await
        .unwrap();
    let settled = store
        .write(move |tx| record_worktree(tx, run, &committed(&"c".repeat(40))))
        .await
        .unwrap();
    assert!(settled);
    let change = change_of(&store, 1).await.unwrap();
    assert_eq!(change.revisions.len(), 1);
    assert_eq!(change.revisions[0].created, 12, "the time the run ended");
    assert_green(&store).await;
}

#[tokio::test]
async fn work_without_a_new_revision_makes_no_change() {
    let (_dir, store, agent) = world().await;
    let a = running(&store, agent, 1, 10).await;
    finish(&store, a, 20, uncommitted()).await;
    let b = running(&store, agent, 1, 30).await;
    finish(&store, b, 40, WorktreeEnd::removed()).await;
    let c = running(&store, agent, 1, 50).await;
    finish(&store, c, 60, WorktreeEnd::kept(true, 1, 1, None)).await;
    // A head a worker reported that is no revision id is passed over.
    let d = running(&store, agent, 1, 70).await;
    finish(&store, d, 80, committed("not a revision")).await;
    assert_eq!(change_of(&store, 1).await, None);
    assert!(events_of(&store, "change.").await.is_empty());
    let finished = events_of(&store, "run.finished").await;
    assert_eq!(finished.len(), 4, "every run still ended");
    assert_green(&store).await;
}

#[tokio::test]
async fn states_move_forward_only_and_a_closed_change_makes_room_for_a_new_one() {
    let (_dir, store, agent) = world().await;
    let first = running(&store, agent, 1, 10).await;
    finish(&store, first, 20, committed(&"c".repeat(40))).await;
    let id = change_of(&store, 1).await.unwrap().id;
    let set =
        |to: ChangeState, at: i64| store.write(move |tx| changes::set_state(tx, at, None, id, to));

    assert!(set(ChangeState::Published, 21).await.unwrap());
    assert!(!set(ChangeState::Published, 22).await.unwrap(), "a repeat");
    let back = set(ChangeState::Open, 23).await.unwrap_err();
    assert!(matches!(rejection(back), Rejection::Invalid(_)));
    // Published work still takes revisions.
    let second = running(&store, agent, 1, 30).await;
    finish(&store, second, 40, committed(&"d".repeat(40))).await;
    let change = change_of(&store, 1).await.unwrap();
    assert_eq!((change.id, change.revisions.len()), (id, 2));

    assert!(set(ChangeState::Integrated, 41).await.unwrap());
    let reopened = set(ChangeState::Abandoned, 42).await.unwrap_err();
    assert!(matches!(rejection(reopened), Rejection::Invalid(_)));
    let moved = events_of(&store, "change.state_changed").await;
    let steps: Vec<(Value, Value)> = moved
        .iter()
        .map(|e| (e.payload["from"].clone(), e.payload["to"].clone()))
        .collect();
    assert_eq!(
        steps,
        vec![
            ("open".into(), "published".into()),
            ("published".into(), "integrated".into())
        ]
    );

    // The next run with work starts a new change; the read shows it.
    let third = running(&store, agent, 1, 50).await;
    finish(&store, third, 60, committed(&"e".repeat(40))).await;
    let newer = change_of(&store, 1).await.unwrap();
    assert_ne!(newer.id, id);
    assert_eq!(newer.state, ChangeState::Open);
    assert_eq!(newer.revisions.len(), 1);
    assert_eq!(events_of(&store, "change.created").await.len(), 2);
    assert_green(&store).await;

    let missing = store
        .write(|tx| changes::set_state(tx, 70, None, 999, ChangeState::Abandoned))
        .await
        .unwrap_err();
    assert!(matches!(rejection(missing), Rejection::NotFound(_)));
}

#[tokio::test]
async fn a_revision_is_never_changed_and_one_change_per_task_is_active() {
    let (_dir, store, agent) = world().await;
    let run = running(&store, agent, 1, 10).await;
    finish(&store, run, 20, committed(&"c".repeat(40))).await;
    let edited = store
        .write(|tx| {
            tx.execute("UPDATE change_revision SET revision = 'x'", [])?;
            Ok(())
        })
        .await;
    assert!(edited.is_err(), "revisions are immutable");
    let second = store
        .write(|tx| {
            tx.execute(
                "INSERT INTO change (issue_id, project_id, provider, identifier, state, created, updated)
                 SELECT issue_id, project_id, 'git', 'other', 'open', 1, 1 FROM change",
                [],
            )?;
            Ok(())
        })
        .await;
    assert!(second.is_err(), "one active change per task");
}

#[tokio::test]
async fn the_read_of_an_unknown_task_is_not_found() {
    let (_dir, store, _) = world().await;
    let err = store
        .read(|c| changes::for_issue(c, "AA", 99))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::NotFound(_)));
}
