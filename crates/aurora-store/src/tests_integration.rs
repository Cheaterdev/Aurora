//! Migration 0079 and integrating a task's change, the store's half: the
//! setting (off by default, the owner's), the gate and "why is this
//! blocked", repeat-safe attempts by request id, the recorded outcome with
//! its events, a kill in the middle, and replay agreement.

use serde_json::Value;

use crate::agents::{self, NewAgent};
use crate::auth::{Principal, Role, Scope};
use crate::changes::{self, ChangeState};
use crate::events::{self, EventFilter};
use crate::integration::{self, AttemptState, Begun, OFF_REASON, Outcome};
use crate::migrations::MIGRATIONS;
use crate::outcome::RepoEvidence;
use crate::projects::{ProjectPatch, Rejection};
use crate::runs::{
    NewRun, Outcome as RunOutcome, RunReason, RunStatus, WorktreeEnd, create_run, finish_run,
    mark_running,
};
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::{TEST_USER_ID, projects, test_actor};
use crate::why_blocked;
use crate::{OpenOptions, Store, StoreError, invariants, replay};

const HEAD: &str = "1111111111111111111111111111111111111111";
const NEWER: &str = "2222222222222222222222222222222222222222";
const MERGED: &str = "3333333333333333333333333333333333333333";

fn abs(name: &str) -> String {
    std::env::temp_dir()
        .join(format!("aurora-tests-{name}"))
        .display()
        .to_string()
}

/// Project AA with a repository and base branch `main`, issue 1 with a
/// change of two revisions (the newer one is `NEWER`).
async fn world() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let repo = abs("integration-repo");
    let agent = store
        .write(move |tx| {
            let actor = test_actor(tx);
            projects::create_project(tx, 1, "AA", "Tracker", None)?;
            projects::create_issue_type(tx, 1, "AA", "Task")?;
            issues::create_issue(
                tx,
                2,
                "AA",
                NewIssue {
                    title: "work".into(),
                    ..NewIssue::default()
                },
            )?;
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
    for (at, head) in [(10, HEAD), (20, NEWER)] {
        run_with_commit(&store, agent, at, head).await;
    }
    (dir, store)
}

async fn run_with_commit(store: &Store, agent: i64, at: i64, head: &'static str) {
    let root = abs("integration-data");
    let id = store
        .write(move |tx| {
            create_run(
                tx,
                at,
                None,
                NewRun {
                    agent_id: agent,
                    project: "AA".into(),
                    number: 1,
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
    store
        .write(move |tx| {
            let mut outcome = RunOutcome::new(RunStatus::Succeeded);
            outcome.worktree = Some(
                WorktreeEnd::kept(true, 1, 1, None)
                    .with_files(vec!["a.rs".into()], false)
                    .with_evidence(RepoEvidence {
                        head: head.into(),
                        head_moved: true,
                        commit_count: 1,
                        last_commit: Some(head.into()),
                        last_subject: Some("work".into()),
                        ..RepoEvidence::default()
                    }),
            );
            finish_run(tx, at + 2, None, id, outcome)
        })
        .await
        .unwrap();
}

fn owner() -> Principal {
    Principal {
        user_id: TEST_USER_ID,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

async fn allow(store: &Store, on: bool) -> bool {
    store
        .write(move |tx| {
            // These tests are about integration; review has its own.
            crate::review_gate::set_required(tx, 29, &owner(), "AA", false)?;
            integration::set_allowed(tx, 30, &owner(), "AA", on)
        })
        .await
        .unwrap()
}

async fn begin(store: &Store, request_id: &'static str) -> Result<Begun, StoreError> {
    store
        .write(move |tx| integration::begin(tx, 40, &owner(), "AA", 1, request_id))
        .await
}

async fn go(store: &Store, request_id: &'static str) -> integration::Plan {
    match begin(store, request_id).await.unwrap() {
        Begun::Go(plan) => plan,
        other => panic!("expected to go ahead, got {other:?}"),
    }
}

async fn finish(store: &Store, attempt: i64, outcome: Outcome) -> integration::Attempt {
    store
        .write(move |tx| integration::finish(tx, 50, Some(TEST_USER_ID), attempt, outcome))
        .await
        .unwrap()
}

async fn change(store: &Store) -> changes::Change {
    store
        .read(|c| changes::for_issue(c, "AA", 1))
        .await
        .unwrap()
        .unwrap()
}

async fn events_of(store: &Store, prefix: &'static str) -> Vec<events::Event> {
    store
        .read(move |c| {
            events::read_events(
                c,
                0,
                Some(500),
                &EventFilter {
                    kind_prefix: Some(prefix.to_string()),
                    ..EventFilter::default()
                },
            )
        })
        .await
        .unwrap()
}

async fn count(store: &Store, sql: &'static str) -> i64 {
    store
        .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
        .await
        .unwrap()
}

async fn checks_green(store: &Store) {
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
    let log = store
        .read(|c| events::read_events(c, 0, Some(5000), &EventFilter::default()))
        .await
        .unwrap();
    let from_log = replay::replay(&log).unwrap();
    let from_tables = store.read(replay::table_snapshot).await.unwrap();
    assert_eq!(replay::diff(&from_log, &from_tables), Vec::<String>::new());
}

#[tokio::test]
async fn a_version_seventy_eight_database_gets_the_setting_off_and_no_attempts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..78]).unwrap();
    assert_eq!(old.schema_version(), 78);
    old.write(|tx| projects::create_project(tx, 1, "AA", "Tracker", None))
        .await
        .unwrap();
    old.close().await;
    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    assert_eq!(
        count(&store, "SELECT allow_integration FROM project").await,
        0
    );
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM change_integration").await,
        0
    );
}

#[tokio::test]
async fn integration_is_off_by_default_and_only_the_owner_turns_it_on() {
    let (_dir, store) = world().await;
    assert!(!store.read(|c| integration::allowed(c, 1)).await.unwrap());
    let member = Principal {
        role: Role::Member,
        ..owner()
    };
    let err = store
        .write(move |tx| integration::set_allowed(tx, 30, &member, "AA", true))
        .await
        .unwrap_err();
    assert!(
        matches!(err, StoreError::Rejected(Rejection::Forbidden(_))),
        "{err}"
    );
    assert!(allow(&store, true).await);
    assert!(!allow(&store, true).await, "a repeat writes nothing");
    let updates = events_of(&store, "project.updated").await;
    let last = &updates.last().unwrap().payload;
    assert_eq!(last, &serde_json::json!({ "allow_integration": true }));
    assert_eq!(
        updates
            .iter()
            .filter(|e| e.payload.get("allow_integration").is_some())
            .count(),
        1
    );
    checks_green(&store).await;
}

#[tokio::test]
async fn a_blocked_attempt_changes_nothing_and_shows_why_until_the_setting_is_on() {
    let (_dir, store) = world().await;
    let nothing = store
        .read(|c| why_blocked::for_issue(c, "AA", 1))
        .await
        .unwrap();
    assert!(nothing.blocks.is_empty(), "not asked before anyone tried");

    let Begun::Blocked(blocks) = begin(&store, "req-00000001").await.unwrap() else {
        panic!("expected a block");
    };
    assert_eq!(blocks.len(), 2, "the setting, and no review yet");
    assert_eq!(blocks[0].gate, "integration_setting");
    assert_eq!(blocks[1].gate, "review_approval");
    assert_eq!(blocks[0].block.reason, OFF_REASON);
    assert_eq!(change(&store).await.state, ChangeState::Open);
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM change_integration").await,
        0
    );
    assert!(events_of(&store, "change.integrated").await.is_empty());
    let decided = events_of(&store, "gate.decided").await;
    let decided = decided.last().unwrap();
    assert_eq!(decided.entity_kind, "change");
    assert_eq!(decided.payload["operation"], "integrate");
    assert_eq!(decided.payload["outcome"], "blocked");

    let why = store
        .read(|c| why_blocked::for_issue(c, "AA", 1))
        .await
        .unwrap();
    assert_eq!(why.blocks.len(), 2, "{why:?}");
    let shown = serde_json::to_value(&why.blocks[0]).unwrap();
    assert_eq!(shown["operation"], "integrate");
    assert_eq!(shown["about"]["kind"], "integration");
    assert_eq!(shown["about"]["target"], "main");
    assert_eq!(shown["owner"], "version_control");
    assert_eq!(shown["reason"], OFF_REASON);

    // A repeat is blocked the same way and records nothing new.
    let before = events_of(&store, "gate.decided").await.len();
    assert!(matches!(
        begin(&store, "req-00000001").await.unwrap(),
        Begun::Blocked(_)
    ));
    assert_eq!(events_of(&store, "gate.decided").await.len(), before);

    allow(&store, true).await;
    let why = store
        .read(|c| why_blocked::for_issue(c, "AA", 1))
        .await
        .unwrap();
    assert!(why.blocks.is_empty(), "asked live: {why:?}");
    checks_green(&store).await;
}

#[tokio::test]
async fn an_integration_is_recorded_once_with_its_events_and_a_repeat_answers_the_same() {
    let (_dir, store) = world().await;
    allow(&store, true).await;
    let plan = go(&store, "req-00000001").await;
    assert_eq!(plan.repo, abs("integration-repo"));
    assert_eq!(plan.attempt.target, "main");
    assert_eq!(plan.attempt.revision, NEWER, "the newest revision");
    assert_eq!(plan.attempt.state, AttemptState::Pending);
    assert_eq!(change(&store).await.state, ChangeState::Open);

    let done = finish(&store, plan.attempt.id, Outcome::Integrated(MERGED.into())).await;
    assert_eq!(done.state, AttemptState::Integrated);
    assert_eq!(done.result.as_deref(), Some(MERGED));
    assert_eq!(change(&store).await.state, ChangeState::Integrated);
    let integrated = events_of(&store, "change.integrated").await;
    assert_eq!(integrated.len(), 1);
    let payload: &Value = &integrated[0].payload;
    assert_eq!(payload["request_id"], "req-00000001");
    assert_eq!(payload["target"], "main");
    assert_eq!(payload["revision"], NEWER);
    assert_eq!(payload["result"], MERGED);
    assert_eq!(payload["number"], 1);
    let moved = events_of(&store, "change.state_changed").await;
    assert_eq!(moved.len(), 1);
    assert_eq!(moved[0].payload["to"], "integrated");

    // The same request again: answered as recorded, nothing written.
    let Begun::Done(again) = begin(&store, "req-00000001").await.unwrap() else {
        panic!("expected the recorded answer");
    };
    assert_eq!(again, done);
    assert_eq!(
        finish(&store, plan.attempt.id, Outcome::Integrated(NEWER.into())).await,
        done
    );
    // Created, two revisions, the state moved, integrated.
    assert_eq!(events_of(&store, "change.").await.len(), 1 + 2 + 1 + 1);

    // A new request for a change no longer worked on.
    let err = begin(&store, "req-00000002").await.unwrap_err();
    assert!(
        matches!(err, StoreError::Rejected(Rejection::Conflict(_))),
        "{err}"
    );
    checks_green(&store).await;
}

#[tokio::test]
async fn a_conflict_keeps_the_change_open_with_the_files_and_a_new_request_tries_again() {
    let (_dir, store) = world().await;
    allow(&store, true).await;
    let plan = go(&store, "req-00000001").await;
    let files = vec!["b.rs".to_string(), "a.rs".to_string(), "b.rs".to_string()];
    let stopped = finish(&store, plan.attempt.id, Outcome::Conflicts(files)).await;
    assert_eq!(stopped.state, AttemptState::Conflict);
    assert_eq!(stopped.files, ["a.rs", "b.rs"]);
    assert_eq!(change(&store).await.state, ChangeState::Open);
    let conflicted = events_of(&store, "change.conflicted").await;
    assert_eq!(conflicted.len(), 1);
    assert_eq!(
        conflicted[0].payload["files"],
        serde_json::json!(["a.rs", "b.rs"])
    );
    assert!(events_of(&store, "change.state_changed").await.is_empty());
    let latest = store
        .read(move |c| integration::latest(c, plan.attempt.change_id))
        .await
        .unwrap();
    assert_eq!(latest, Some(stopped.clone()));

    let Begun::Done(again) = begin(&store, "req-00000001").await.unwrap() else {
        panic!("expected the recorded conflict");
    };
    assert_eq!(again, stopped);
    let retry = go(&store, "req-00000002").await;
    assert_ne!(retry.attempt.id, plan.attempt.id);
    checks_green(&store).await;
}

#[tokio::test]
async fn a_failed_or_cut_off_attempt_goes_ahead_again_under_the_same_request_id() {
    let (_dir, store) = world().await;
    allow(&store, true).await;
    let plan = go(&store, "req-00000001").await;
    let failed = finish(
        &store,
        plan.attempt.id,
        Outcome::Failed("the branch main is checked out in the repository".into()),
    )
    .await;
    assert_eq!(failed.state, AttemptState::Failed);
    assert!(failed.message.unwrap().contains("checked out"));
    assert_eq!(change(&store).await.state, ChangeState::Open);

    // Failed: the same attempt again, pending, without its old message.
    let resumed = go(&store, "req-00000001").await;
    assert_eq!(resumed.attempt.id, plan.attempt.id);
    assert_eq!(resumed.attempt.state, AttemptState::Pending);
    assert_eq!(resumed.attempt.message, None);
    // Pending (the process stopped before the answer): the same again, even
    // with the setting turned off since, because the branch may have moved.
    allow(&store, false).await;
    let resumed = go(&store, "req-00000001").await;
    assert_eq!(resumed.attempt.id, plan.attempt.id);
    finish(&store, plan.attempt.id, Outcome::Integrated(MERGED.into())).await;
    assert_eq!(change(&store).await.state, ChangeState::Integrated);
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM change_integration").await,
        1
    );
    checks_green(&store).await;
}

#[tokio::test]
async fn bad_requests_are_refused_before_anything_is_written() {
    let (_dir, store) = world().await;
    allow(&store, true).await;
    let err = begin(&store, "short").await.unwrap_err();
    assert!(
        matches!(err, StoreError::Rejected(Rejection::Invalid(_))),
        "{err}"
    );
    let err = store
        .write(|tx| integration::begin(tx, 40, &owner(), "AA", 99, "req-00000001"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, StoreError::Rejected(Rejection::NotFound(_))),
        "{err}"
    );
    store
        .write(|tx| {
            tx.execute("UPDATE project SET repo_path = NULL", [])?;
            Ok(())
        })
        .await
        .unwrap();
    let err = begin(&store, "req-00000001").await.unwrap_err();
    assert!(
        matches!(err, StoreError::Rejected(Rejection::Invalid(_))),
        "{err}"
    );
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM change_integration").await,
        0
    );
}

const KILL_DB: &str = "AURORA_INTEGRATION_KILL_DB";
const KILL_HELPER: &str = "tests_integration::kill_helper_aborts_mid_finish";

/// Runs only as the child of the crash test below.
#[tokio::test]
async fn kill_helper_aborts_mid_finish() {
    let Ok(path) = std::env::var(KILL_DB) else {
        return;
    };
    let store = Store::open(path).unwrap();
    let Ok(Begun::Go(plan)) = begin(&store, "req-00000001").await else {
        return;
    };
    finish(&store, plan.attempt.id, Outcome::Integrated(MERGED.into())).await;
    // Reaching this line means the failpoint did not fire.
}

#[tokio::test]
async fn a_kill_while_recording_the_outcome_leaves_it_pending_and_a_repeat_records_it_once() {
    let (dir, store) = world().await;
    allow(&store, true).await;
    store.close().await;
    let path = dir.path().join("test.db");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([KILL_HELPER, "--exact", "--test-threads=1", "--nocapture"])
        .env(KILL_DB, &path)
        .env("AURORA_TEST_FAILPOINT", "integration_mid_finish")
        .status()
        .unwrap();
    assert!(!status.success(), "child must die abnormally, got {status}");

    let store = Store::open(&path).unwrap();
    assert_eq!(change(&store).await.state, ChangeState::Open);
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM change_integration WHERE state = 'pending'"
        )
        .await,
        1
    );
    assert!(events_of(&store, "change.integrated").await.is_empty());
    assert!(events_of(&store, "change.state_changed").await.is_empty());
    let plan = go(&store, "req-00000001").await;
    finish(&store, plan.attempt.id, Outcome::Integrated(MERGED.into())).await;
    finish(&store, plan.attempt.id, Outcome::Integrated(MERGED.into())).await;
    assert_eq!(events_of(&store, "change.integrated").await.len(), 1);
    assert_eq!(change(&store).await.state, ChangeState::Integrated);
    checks_green(&store).await;
}
