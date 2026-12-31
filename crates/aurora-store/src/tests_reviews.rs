//! Migration 0080 and reviews of a task's change: every state move, repeats
//! that change nothing, approvals that never carry to a new revision, the
//! own-work rule, an agent's decision kept apart from a person's, who may
//! decide, a kill between the decision and its event, and replay agreement.

use std::time::Duration;

use crate::agents::{self, NewAgent};
use crate::auth::{Principal, Role, Scope};
use crate::events::{self, EventFilter};
use crate::migrations::MIGRATIONS;
use crate::outcome::{RepoEvidence, Statement};
use crate::projects::{ProjectPatch, Rejection};
use crate::request_log::{self, Reply, RequestKey};
use crate::reviews::{self, ActorKind, Review, ReviewState, Verdict};
use crate::runs::{
    NewRun, Outcome as RunOutcome, RunReason, RunStatus, WorktreeEnd, create_run, finish_run,
    mark_running,
};
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::{TEST_USER_ID, projects, test_actor};
use crate::{OpenOptions, Store, StoreError, invariants, replay};

const FIRST: &str = "1111111111111111111111111111111111111111";
pub(crate) const SECOND: &str = "2222222222222222222222222222222222222222";

/// A person member (Mia), a second person member (Ned), a disabled person,
/// and an agent user that is not the run's agent (Rex).
pub(crate) const MIA: i64 = 501;
pub(crate) const NED: i64 = 502;
pub(crate) const GONE: i64 = 503;
pub(crate) const REX: i64 = 504;

fn abs(name: &str) -> String {
    std::env::temp_dir()
        .join(format!("aurora-tests-{name}"))
        .display()
        .to_string()
}

pub(crate) struct World {
    pub(crate) store: Store,
    _dir: tempfile::TempDir,
    agent: i64,
    /// The user of the agent that makes the runs.
    pub(crate) bot: i64,
}

/// Project AA with issue 1, an agent `bot` and the users above. When
/// `started_by` is set, the first run was started by that user.
pub(crate) async fn world(started_by: Option<i64>) -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (agent, bot) = store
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
            for (id, name, kind, role, disabled) in [
                (MIA, "Mia", "human", "member", 0),
                (NED, "Ned", "human", "member", 0),
                (GONE, "Gone", "human", "member", 1),
                (REX, "Rex", "agent", "agent", 0),
            ] {
                tx.execute(
                    "INSERT INTO user (id, name, kind, role, disabled) VALUES (?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![id, name, kind, role, disabled],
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
                    repo_path: Some(Some(abs("reviews-repo"))),
                    base_branch: Some(Some("main".into())),
                    ..ProjectPatch::default()
                },
            )?;
            Ok((agent.id, agent.user_id))
        })
        .await
        .unwrap();
    let world = World {
        _dir: dir,
        store,
        agent,
        bot,
    };
    run_with_commit(&world, 10, FIRST, started_by).await;
    world
}

pub(crate) async fn run_with_commit(
    w: &World,
    at: i64,
    head: &'static str,
    started_by: Option<i64>,
) {
    run_stating(w, at, head, started_by, None).await;
}

/// [`run_with_commit`] whose agent states a result.
pub(crate) async fn run_stating(
    w: &World,
    at: i64,
    head: &'static str,
    started_by: Option<i64>,
    statement: Option<Statement>,
) {
    let root = abs("reviews-data");
    let agent = w.agent;
    let id = w
        .store
        .write(move |tx| {
            create_run(
                tx,
                at,
                started_by,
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
    w.store
        .write(move |tx| mark_running(tx, at + 1, id, 5))
        .await
        .unwrap();
    w.store
        .write(move |tx| {
            let mut outcome = RunOutcome::new(RunStatus::Succeeded);
            outcome.statement = statement;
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

pub(crate) fn owner() -> Principal {
    Principal {
        user_id: TEST_USER_ID,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

pub(crate) fn member(user_id: i64) -> Principal {
    Principal {
        user_id,
        role: Role::Member,
        scope: Scope::Write,
    }
}

pub(crate) fn agent(user_id: i64) -> Principal {
    Principal {
        user_id,
        role: Role::Agent,
        scope: Scope::Write,
    }
}

pub(crate) async fn open(store: &Store, by: Principal) -> Result<Review, StoreError> {
    store
        .write(move |tx| reviews::open(tx, 100, &by, "AA", 1, None))
        .await
}

pub(crate) async fn ask(
    store: &Store,
    by: Principal,
    review: i64,
    user: i64,
) -> Result<Review, StoreError> {
    store
        .write(move |tx| reviews::request_reviewer(tx, 110, &by, "AA", 1, review, user))
        .await
}

pub(crate) async fn decide(
    store: &Store,
    by: Principal,
    review: i64,
    verdict: Verdict,
) -> Result<Review, StoreError> {
    store
        .write(move |tx| reviews::decide(tx, 120, &by, "AA", 1, review, verdict, Some(" why ")))
        .await
        .map(|(review, _)| review)
}

async fn list(store: &Store) -> Vec<Review> {
    store
        .read(|c| reviews::for_issue(c, "AA", 1))
        .await
        .unwrap()
}

pub(crate) async fn events_of(store: &Store, kind: &'static str) -> Vec<events::Event> {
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

pub(crate) async fn count(store: &Store, sql: &'static str) -> i64 {
    store
        .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
        .await
        .unwrap()
}

pub(crate) async fn checks_green(store: &Store) {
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

fn rejection(result: Result<Review, StoreError>) -> Rejection {
    match result {
        Err(StoreError::Rejected(r)) => r,
        other => panic!("expected a rejection, got {other:?}"),
    }
}

fn forbidden(result: Result<Review, StoreError>) -> String {
    match rejection(result) {
        Rejection::Forbidden(reason) => reason,
        other => panic!("expected forbidden, got {other:?}"),
    }
}

#[tokio::test]
async fn a_version_seventy_nine_database_gets_empty_review_tables() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..79]).unwrap();
    assert_eq!(old.schema_version(), 79);
    old.close().await;
    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    assert_eq!(count(&store, "SELECT COUNT(*) FROM review").await, 0);
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM review_reviewer").await,
        0
    );
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM review_decision").await,
        0
    );
}

#[tokio::test]
async fn opening_and_asking_twice_changes_nothing() {
    let w = world(None).await;
    let review = open(&w.store, owner()).await.unwrap();
    assert_eq!(review.state, ReviewState::Open);
    assert_eq!(review.revision, FIRST);
    assert!(review.current);
    assert_eq!(review.opened_by, Some(TEST_USER_ID));
    assert_eq!(open(&w.store, member(MIA)).await.unwrap().id, review.id);
    assert_eq!(events_of(&w.store, "review.opened").await.len(), 1);

    ask(&w.store, owner(), review.id, MIA).await.unwrap();
    let again = ask(&w.store, member(NED), review.id, MIA).await.unwrap();
    assert_eq!(again.reviewers.len(), 1);
    assert_eq!(again.reviewers[0].requested_by, Some(TEST_USER_ID));
    assert_eq!(again.reviewers[0].kind, ActorKind::Person);
    assert_eq!(
        events_of(&w.store, "review.reviewer_requested").await.len(),
        1
    );

    let rex = ask(&w.store, owner(), review.id, REX).await.unwrap();
    assert_eq!(rex.reviewers[1].kind, ActorKind::Agent);
    assert!(matches!(
        rejection(ask(&w.store, owner(), review.id, 9999).await),
        Rejection::NotFound(_)
    ));
    assert!(matches!(
        rejection(ask(&w.store, owner(), review.id, GONE).await),
        Rejection::Invalid(_)
    ));
    let named_old = w
        .store
        .write(|tx| reviews::open(tx, 100, &owner(), "AA", 1, Some("feedface")))
        .await;
    assert!(matches!(rejection(named_old), Rejection::NotFound(_)));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn each_decision_moves_the_state_and_reject_is_final() {
    let w = world(None).await;
    let id = open(&w.store, owner()).await.unwrap().id;
    ask(&w.store, owner(), id, MIA).await.unwrap();
    ask(&w.store, owner(), id, NED).await.unwrap();

    let r = decide(&w.store, member(MIA), id, Verdict::Approve)
        .await
        .unwrap();
    assert_eq!(r.state, ReviewState::Approved);
    assert_eq!(r.person_approvals, 1);
    assert_eq!(r.decisions[0].note.as_deref(), Some("why"));

    let r = decide(&w.store, member(NED), id, Verdict::RequestChanges)
        .await
        .unwrap();
    assert_eq!(r.state, ReviewState::ChangesRequested);

    // Ned's newest decision replaces his request for changes.
    let r = decide(&w.store, member(NED), id, Verdict::Approve)
        .await
        .unwrap();
    assert_eq!(r.state, ReviewState::Approved);
    assert_eq!(r.person_approvals, 2);
    assert_eq!(r.decisions.len(), 3);

    let r = decide(&w.store, owner(), id, Verdict::Reject)
        .await
        .unwrap();
    assert_eq!(r.state, ReviewState::Rejected);
    assert!(matches!(
        rejection(decide(&w.store, member(MIA), id, Verdict::Approve).await),
        Rejection::Conflict(_)
    ));

    let moves: Vec<(String, String)> = events_of(&w.store, "review.decision_recorded")
        .await
        .iter()
        .map(|e| {
            (
                e.payload["from"].as_str().unwrap().to_string(),
                e.payload["to"].as_str().unwrap().to_string(),
            )
        })
        .collect();
    let expected = [
        ("open", "approved"),
        ("approved", "changes_requested"),
        ("changes_requested", "approved"),
        ("approved", "rejected"),
    ];
    assert_eq!(
        moves,
        expected
            .iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect::<Vec<_>>()
    );
    checks_green(&w.store).await;
}

#[tokio::test]
async fn approvals_do_not_carry_to_a_new_revision() {
    let w = world(None).await;
    let first = open(&w.store, owner()).await.unwrap();
    ask(&w.store, owner(), first.id, MIA).await.unwrap();
    decide(&w.store, member(MIA), first.id, Verdict::Approve)
        .await
        .unwrap();

    run_with_commit(&w, 20, SECOND, None).await;
    let all = list(&w.store).await;
    assert_eq!(all.len(), 2, "the new revision got its own review");
    let (old, new) = (&all[0], &all[1]);
    assert_eq!(old.state, ReviewState::Approved);
    assert!(!old.current);
    assert_eq!(new.revision, SECOND);
    assert_eq!(new.state, ReviewState::Open);
    assert!(new.decisions.is_empty());
    assert_eq!(new.person_approvals, 0);
    assert_eq!(new.opened_by, None, "opened by Aurora");
    assert_eq!(
        new.reviewers.iter().map(|r| r.user_id).collect::<Vec<_>>(),
        vec![MIA]
    );
    let opened = events_of(&w.store, "review.opened").await;
    assert_eq!(opened.len(), 2);
    assert_eq!(opened[1].payload["automatic"], true);
    assert_eq!(opened[1].actor, None);

    assert!(matches!(
        rejection(decide(&w.store, member(MIA), old.id, Verdict::Approve).await),
        Rejection::Conflict(_)
    ));
    assert!(matches!(
        rejection(ask(&w.store, owner(), old.id, NED).await),
        Rejection::Conflict(_)
    ));
    let opened_again = open(&w.store, owner()).await.unwrap();
    assert_eq!(opened_again.id, new.id);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_change_without_reviewers_gets_no_review_by_itself() {
    let w = world(None).await;
    run_with_commit(&w, 20, SECOND, None).await;
    assert!(list(&w.store).await.is_empty());
    let first = open(&w.store, owner()).await.unwrap();
    assert_eq!(first.revision, SECOND);
    assert!(first.reviewers.is_empty());
    checks_green(&w.store).await;
}

#[tokio::test]
async fn nobody_approves_their_own_work() {
    let w = world(Some(MIA)).await;
    let id = open(&w.store, owner()).await.unwrap().id;
    ask(&w.store, owner(), id, MIA).await.unwrap();
    ask(&w.store, owner(), id, w.bot).await.unwrap();

    let reason = forbidden(decide(&w.store, member(MIA), id, Verdict::Approve).await);
    assert!(reason.contains("own work"), "{reason}");
    let reason = forbidden(decide(&w.store, agent(w.bot), id, Verdict::Approve).await);
    assert!(reason.contains("own work"), "{reason}");
    // Asking for changes to one's own work is fine.
    let r = decide(&w.store, member(MIA), id, Verdict::RequestChanges)
        .await
        .unwrap();
    assert_eq!(r.state, ReviewState::ChangesRequested);
    assert_eq!(
        count(&w.store, "SELECT COUNT(*) FROM review_decision").await,
        1
    );
    checks_green(&w.store).await;
}

#[tokio::test]
async fn an_agents_approval_is_stored_as_an_agents_and_never_approves() {
    let w = world(None).await;
    let id = open(&w.store, owner()).await.unwrap().id;
    ask(&w.store, owner(), id, REX).await.unwrap();
    let r = decide(&w.store, agent(REX), id, Verdict::Approve)
        .await
        .unwrap();
    assert_eq!(r.state, ReviewState::Open, "an agent alone never approves");
    assert_eq!((r.agent_approvals, r.person_approvals), (1, 0));
    assert_eq!(r.decisions[0].actor_kind, ActorKind::Agent);
    let event = &events_of(&w.store, "review.decision_recorded").await[0];
    assert_eq!(event.payload["actor_kind"], "agent");

    // Even a principal claiming to be a person is stored with the user's
    // own kind, and the database refuses a decision stored with another.
    let claimed = Principal {
        user_id: REX,
        role: Role::Owner,
        scope: Scope::Write,
    };
    let r = decide(&w.store, claimed, id, Verdict::Approve)
        .await
        .unwrap();
    assert_eq!(r.decisions[1].actor_kind, ActorKind::Agent);
    assert_eq!(r.state, ReviewState::Open);
    let forged = w
        .store
        .write(move |tx| {
            Ok(tx.execute(
                "INSERT INTO review_decision (review_id, actor_id, actor_kind, decision, created)
                 VALUES (?1, ?2, 'person', 'approve', 1)",
                [id, REX],
            )?)
        })
        .await;
    assert!(
        forged.is_err(),
        "an agent's decision cannot be stored as a person's"
    );

    // A person's approval then approves; the agent's stays counted apart.
    ask(&w.store, owner(), id, MIA).await.unwrap();
    let r = decide(&w.store, member(MIA), id, Verdict::Approve)
        .await
        .unwrap();
    assert_eq!(r.state, ReviewState::Approved);
    assert_eq!((r.agent_approvals, r.person_approvals), (1, 1));
    // An agent asking for changes still holds a review back.
    let r = decide(&w.store, agent(REX), id, Verdict::RequestChanges)
        .await
        .unwrap();
    assert_eq!(r.state, ReviewState::ChangesRequested);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn who_may_decide() {
    let w = world(None).await;
    let id = open(&w.store, owner()).await.unwrap().id;
    ask(&w.store, owner(), id, REX).await.unwrap();

    // Not asked: a member may neither approve nor ask for changes.
    forbidden(decide(&w.store, member(NED), id, Verdict::Approve).await);
    forbidden(decide(&w.store, member(NED), id, Verdict::RequestChanges).await);
    // An agent, even a requested reviewer, may not reject.
    forbidden(decide(&w.store, agent(REX), id, Verdict::Reject).await);
    // A read-only key decides nothing.
    let read_only = Principal {
        scope: Scope::Read,
        ..owner()
    };
    forbidden(decide(&w.store, read_only, id, Verdict::Approve).await);
    forbidden(open(&w.store, read_only).await);
    assert_eq!(
        count(&w.store, "SELECT COUNT(*) FROM review_decision").await,
        0
    );
    // The owner approves without being asked.
    let r = decide(&w.store, owner(), id, Verdict::Approve)
        .await
        .unwrap();
    assert_eq!(r.state, ReviewState::Approved);
    // A member with write access may reject without being asked.
    let r = decide(&w.store, member(NED), id, Verdict::Reject)
        .await
        .unwrap();
    assert_eq!(r.state, ReviewState::Rejected);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_repeated_decision_request_records_one_decision() {
    let w = world(None).await;
    let id = open(&w.store, owner()).await.unwrap().id;
    ask(&w.store, owner(), id, MIA).await.unwrap();
    for _ in 0..2 {
        w.store
            .write(move |tx| {
                let key = RequestKey::new(MIA, "decide-0001", &[b"test", b"approve"])?;
                request_log::run(tx, Some(&key), 130, Duration::from_secs(3600), || {
                    let (review, _) = reviews::decide(
                        tx,
                        130,
                        &member(MIA),
                        "AA",
                        1,
                        id,
                        Verdict::Approve,
                        None,
                    )?;
                    Ok(Reply::new(200, serde_json::to_string(&review)?))
                })
            })
            .await
            .unwrap();
    }
    assert_eq!(
        count(&w.store, "SELECT COUNT(*) FROM review_decision").await,
        1
    );
    assert_eq!(
        events_of(&w.store, "review.decision_recorded").await.len(),
        1
    );
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_decision_on_a_finished_change_or_a_bad_note_is_refused() {
    let w = world(None).await;
    let id = open(&w.store, owner()).await.unwrap().id;
    let long = "x".repeat(reviews::MAX_NOTE_CHARS + 1);
    let too_long = w
        .store
        .write(move |tx| {
            reviews::decide(tx, 1, &owner(), "AA", 1, id, Verdict::Approve, Some(&long))
                .map(|(r, _)| r)
        })
        .await;
    assert!(matches!(rejection(too_long), Rejection::Invalid(_)));
    w.store
        .write(|tx| {
            let change = crate::changes::for_issue(tx, "AA", 1)?.unwrap();
            crate::changes::set_state(
                tx,
                140,
                Some(TEST_USER_ID),
                change.id,
                crate::changes::ChangeState::Abandoned,
            )
        })
        .await
        .unwrap();
    assert!(matches!(
        rejection(decide(&w.store, owner(), id, Verdict::Approve).await),
        Rejection::Conflict(_)
    ));
    assert!(matches!(
        rejection(open(&w.store, owner()).await),
        Rejection::Conflict(_)
    ));
    let review = w
        .store
        .read(move |c| reviews::get(c, "AA", 1, id))
        .await
        .unwrap();
    assert!(!review.current);
    checks_green(&w.store).await;
}

const KILL_DB: &str = "AURORA_REVIEW_KILL_DB";
const KILL_HELPER: &str = "tests_reviews::kill_helper_aborts_mid_decision";

/// Runs only as the child of the crash test below.
#[tokio::test]
async fn kill_helper_aborts_mid_decision() {
    let Ok(path) = std::env::var(KILL_DB) else {
        return;
    };
    let store = Store::open(path).unwrap();
    let id = list(&store).await[0].id;
    let _ = decide(&store, owner(), id, Verdict::Approve).await;
    // Reaching this line means the failpoint did not fire.
}

#[tokio::test]
async fn a_kill_between_the_decision_and_its_event_leaves_nothing_of_it() {
    let w = world(None).await;
    let id = open(&w.store, owner()).await.unwrap().id;
    let World {
        _dir: dir, store, ..
    } = w;
    store.close().await;
    let path = dir.path().join("test.db");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([KILL_HELPER, "--exact", "--test-threads=1", "--nocapture"])
        .env(KILL_DB, &path)
        .env("AURORA_TEST_FAILPOINT", "review_mid_decision")
        .status()
        .unwrap();
    assert!(!status.success(), "child must die abnormally, got {status}");

    let store = Store::open(&path).unwrap();
    assert_eq!(
        count(&store, "SELECT COUNT(*) FROM review_decision").await,
        0
    );
    assert_eq!(list(&store).await[0].state, ReviewState::Open);
    assert!(
        events_of(&store, "review.decision_recorded")
            .await
            .is_empty()
    );
    checks_green(&store).await;
    let r = decide(&store, owner(), id, Verdict::Approve).await.unwrap();
    assert_eq!(r.state, ReviewState::Approved);
    assert_eq!(events_of(&store, "review.decision_recorded").await.len(), 1);
    checks_green(&store).await;
}

/// The review requests in `user`'s inbox: (review, link) per signal.
async fn requests_of(store: &Store, user: Option<i64>) -> Vec<(Option<i64>, Option<String>)> {
    let items = store
        .read(move |c| crate::inbox::items(c, 1_000, None, user))
        .await
        .unwrap();
    let count = store
        .read(move |c| crate::inbox::count(c, 1_000, user))
        .await
        .unwrap();
    assert_eq!(count, items.len() as i64, "the count matches the list");
    items
        .iter()
        .flat_map(|item| &item.signals)
        .filter(|s| s.kind == crate::inbox::Kind::ReviewRequest)
        .map(|s| (s.review_id, s.link.clone()))
        .collect()
}

#[tokio::test]
async fn a_review_request_waits_in_the_requested_persons_inbox_until_settled() {
    let w = world(None).await;
    let first = open(&w.store, owner()).await.unwrap();
    assert!(requests_of(&w.store, Some(MIA)).await.is_empty());

    ask(&w.store, owner(), first.id, MIA).await.unwrap();
    ask(&w.store, owner(), first.id, MIA).await.unwrap();
    ask(&w.store, owner(), first.id, REX).await.unwrap();
    let link = Some("/p/AA/1/changes#change-review".to_string());
    assert_eq!(
        requests_of(&w.store, Some(MIA)).await,
        vec![(Some(first.id), link.clone())],
        "once, however often asked"
    );
    let items = w
        .store
        .read(|c| crate::inbox::items(c, 1_000, None, Some(MIA)))
        .await
        .unwrap();
    assert_eq!(items[0].kind, crate::inbox::Kind::ReviewRequest);
    assert!(
        items[0].reason.contains("asked you to review"),
        "{}",
        items[0].reason
    );
    assert!(
        requests_of(&w.store, Some(NED)).await.is_empty(),
        "only the asked person"
    );
    assert!(
        requests_of(&w.store, Some(REX)).await.is_empty(),
        "no item for an agent"
    );
    assert!(
        requests_of(&w.store, None).await.is_empty(),
        "personal, never shared"
    );

    run_with_commit(&w, 20, SECOND, None).await;
    let all = list(&w.store).await;
    let second = all[1].id;
    assert_eq!(
        requests_of(&w.store, Some(MIA)).await,
        vec![(Some(second), link)],
        "the newer revision replaces the old request, no duplicate"
    );

    decide(&w.store, member(MIA), second, Verdict::RequestChanges)
        .await
        .unwrap();
    assert!(
        requests_of(&w.store, Some(MIA)).await.is_empty(),
        "gone on decision"
    );
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_rejected_review_leaves_no_request() {
    let w = world(None).await;
    let review = open(&w.store, owner()).await.unwrap();
    ask(&w.store, owner(), review.id, MIA).await.unwrap();
    ask(&w.store, owner(), review.id, NED).await.unwrap();
    assert_eq!(requests_of(&w.store, Some(NED)).await.len(), 1);
    decide(&w.store, member(MIA), review.id, Verdict::Reject)
        .await
        .unwrap();
    assert!(requests_of(&w.store, Some(NED)).await.is_empty());
}
