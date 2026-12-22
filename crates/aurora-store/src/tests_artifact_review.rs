//! Review of artifact revisions: decisions, history, agents, the completion
//! gate, comments and the inbox.

use crate::artifact_review::{self, ApprovalState, Verdict};
use crate::artifacts::{self, Content, NewArtifact, NewRevision, hash_of};
use crate::auth::{Principal, Role, Scope};
use crate::completion::{self, Plan, PolicyPatch, Refusal};
use crate::events::{self, EventFilter};
use crate::projects::{Rejection, StateType};
use crate::tests_support::issues::{NewIssue, create_issue};
use crate::tests_support::projects::{create_issue_type, create_project};
use crate::{Store, StoreError, comments, inbox, reviews};

const OWNER: Principal = principal(1, Role::Owner, Scope::Write);
const ANN: Principal = principal(2, Role::Member, Scope::Write);
const BOT: Principal = principal(7, Role::Agent, Scope::Write);
const READER: Principal = principal(2, Role::Member, Scope::Read);

const fn principal(user_id: i64, role: Role, scope: Scope) -> Principal {
    Principal {
        user_id,
        role,
        scope,
    }
}

/// Users 1 Owner, 2 ann, 7 bot; project TRK with issue 1 and 2 in a started
/// column; returns the store and the completed column's id.
async fn setup() -> (tempfile::TempDir, Store, i64) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let done = store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role, disabled) VALUES
                    (1, 'Owner', 'human', 'owner', 0),
                    (2, 'ann', 'human', 'member', 0),
                    (7, 'bot', 'agent', 'agent', 0);",
            )?;
            let detail = create_project(tx, 1, "TRK", "TRK", None)?;
            create_issue_type(tx, 1, "TRK", "Task")?;
            let find = |state: StateType| {
                detail
                    .columns
                    .iter()
                    .find(|c| c.state_type == state)
                    .map(|c| c.id)
                    .unwrap()
            };
            let started = find(StateType::Started);
            for title in ["one", "two"] {
                create_issue(
                    tx,
                    2,
                    "TRK",
                    NewIssue {
                        title: title.into(),
                        column_id: Some(started),
                        ..NewIssue::default()
                    },
                )?;
            }
            Ok(find(StateType::Completed))
        })
        .await
        .unwrap();
    (dir, store, done)
}

fn revision(bytes: &[u8]) -> NewRevision {
    NewRevision {
        content: Content::File {
            sha256: hash_of(bytes),
            size: bytes.len() as i64,
        },
        media_type: "image/png".into(),
        run_id: None,
        source_revision: None,
    }
}

async fn add(s: &Store, issue: i64, name: &str, bytes: &'static [u8]) -> artifacts::Artifact {
    let name = name.to_string();
    s.write(move |tx| {
        artifacts::add_artifact(
            tx,
            100,
            &ANN,
            "TRK",
            issue,
            NewArtifact {
                name,
                kind: None,
                revision: revision(bytes),
            },
        )
    })
    .await
    .unwrap()
}

async fn add_next(s: &Store, id: i64, bytes: &'static [u8]) {
    s.write(move |tx| artifacts::add_revision(tx, 200, &ANN, "TRK", id, revision(bytes)))
        .await
        .unwrap();
}

async fn decide(
    s: &Store,
    who: Principal,
    artifact: i64,
    number: i64,
    verdict: Verdict,
    reason: Option<&'static str>,
) -> Result<artifact_review::Decided, StoreError> {
    s.write(move |tx| {
        artifact_review::decide(tx, 300, &who, "TRK", artifact, number, verdict, reason)
    })
    .await
}

async fn state(s: &Store, artifact: i64, number: i64) -> ApprovalState {
    s.read(move |c| {
        Ok(artifacts::get_revision(c, "TRK", artifact, number)?
            .1
            .review_state)
    })
    .await
    .unwrap()
}

async fn log(s: &Store, kind: &'static str) -> usize {
    s.read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == kind)
        .count()
}

fn rejection(err: StoreError) -> Rejection {
    match err {
        StoreError::Rejected(r) => r,
        other => panic!("expected a rejection, got {other}"),
    }
}

async fn policy_on(s: &Store) {
    s.write(|tx| {
        completion::set_policy(
            tx,
            400,
            &OWNER,
            "TRK",
            PolicyPatch {
                require_artifacts_approved: Some(true),
                ..PolicyPatch::default()
            },
        )
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_new_revision_is_pending_and_earlier_decisions_stay_in_history() {
    let (_dir, s, _) = setup().await;
    let a = add(&s, 1, "logo.png", b"one").await;
    assert_eq!(state(&s, a.id, 1).await, ApprovalState::Pending);

    let done = decide(&s, ANN, a.id, 1, Verdict::Approve, Some("looks right"))
        .await
        .unwrap();
    assert_eq!(done.state, ApprovalState::Approved);
    assert!(done.counted);
    assert_eq!(state(&s, a.id, 1).await, ApprovalState::Approved);

    add_next(&s, a.id, b"two").await;
    assert_eq!(state(&s, a.id, 2).await, ApprovalState::Pending);
    assert_eq!(state(&s, a.id, 1).await, ApprovalState::Approved);

    // The old revision takes no more decisions; the new one does.
    let err = decide(&s, ANN, a.id, 1, Verdict::Reject, None)
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));
    decide(&s, OWNER, a.id, 2, Verdict::Reject, Some("too dark"))
        .await
        .unwrap();
    assert_eq!(state(&s, a.id, 2).await, ApprovalState::Rejected);

    let history = s
        .read(move |c| {
            let (_, first) = artifacts::get_revision(c, "TRK", a.id, 1)?;
            artifact_review::decisions(c, first.id)
        })
        .await
        .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].reason.as_deref(), Some("looks right"));
    assert_eq!(log(&s, "artifact.revision_decided").await, 2);
}

#[tokio::test]
async fn deciding_the_same_way_again_changes_nothing() {
    let (_dir, s, _) = setup().await;
    let a = add(&s, 1, "logo.png", b"one").await;
    let first = decide(&s, ANN, a.id, 1, Verdict::Approve, None)
        .await
        .unwrap();
    let again = decide(&s, ANN, a.id, 1, Verdict::Approve, None)
        .await
        .unwrap();
    assert!(first.decision_id.is_some());
    assert_eq!(again.decision_id, None);
    assert_eq!(again.state, ApprovalState::Approved);
    assert_eq!(log(&s, "artifact.revision_decided").await, 1);
}

#[tokio::test]
async fn an_agents_decision_is_recorded_but_ignored_unless_the_project_counts_it() {
    let (_dir, s, _) = setup().await;
    let a = add(&s, 1, "logo.png", b"one").await;
    let done = decide(&s, BOT, a.id, 1, Verdict::Approve, None)
        .await
        .unwrap();
    assert!(!done.counted);
    assert_eq!(state(&s, a.id, 1).await, ApprovalState::Pending);
    let seen = s
        .read(move |c| {
            let (_, r) = artifacts::get_revision(c, "TRK", a.id, 1)?;
            artifact_review::decisions(c, r.id)
        })
        .await
        .unwrap();
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].counted);

    s.write(|tx| reviews::set_agent_approvals_count(tx, 310, &OWNER, "TRK", true))
        .await
        .unwrap();
    add_next(&s, a.id, b"two").await;
    let done = decide(&s, BOT, a.id, 2, Verdict::Approve, None)
        .await
        .unwrap();
    assert!(done.counted);
    assert_eq!(state(&s, a.id, 2).await, ApprovalState::Approved);
}

#[tokio::test]
async fn a_read_only_key_cannot_decide_or_comment() {
    let (_dir, s, _) = setup().await;
    let a = add(&s, 1, "logo.png", b"one").await;
    let err = decide(&s, READER, a.id, 1, Verdict::Approve, None)
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Forbidden(_)));
    let err = s
        .write(move |tx| artifact_review::add_comment(tx, 310, &READER, "TRK", a.id, 1, "hi"))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Forbidden(_)));
    assert_eq!(state(&s, a.id, 1).await, ApprovalState::Pending);
}

#[tokio::test]
async fn the_gate_is_off_by_default_and_names_the_artifact_when_on() {
    let (_dir, s, done) = setup().await;
    let a = add(&s, 1, "logo.png", b"one").await;
    let plan =
        |who: Principal| s.read(move |c| Ok(completion::plan_move(c, &who, "TRK", 1, done)?.0));

    assert_eq!(plan(BOT).await.unwrap(), Plan::Free);

    policy_on(&s).await;
    let Plan::Refuse(Refusal::Artifacts(open)) = plan(BOT).await.unwrap() else {
        panic!("an agent should be refused");
    };
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].name, "logo.png");
    assert!(
        Refusal::Artifacts(open)
            .message()
            .contains("\"logo.png\" (revision 1, pending)")
    );
    // A person can always move the card.
    assert_eq!(plan(ANN).await.unwrap(), Plan::Bypass);

    decide(&s, ANN, a.id, 1, Verdict::Approve, None)
        .await
        .unwrap();
    assert_eq!(plan(BOT).await.unwrap(), Plan::Free);

    // A new revision needs its own approval; a rejected one refuses too.
    add_next(&s, a.id, b"two").await;
    assert!(matches!(
        plan(BOT).await.unwrap(),
        Plan::Refuse(Refusal::Artifacts(_))
    ));
    decide(&s, ANN, a.id, 2, Verdict::Reject, None)
        .await
        .unwrap();
    assert!(matches!(
        plan(BOT).await.unwrap(),
        Plan::Refuse(Refusal::Artifacts(_))
    ));
    // A card without artifacts is not held.
    let free = s
        .read(move |c| Ok(completion::plan_move(c, &BOT, "TRK", 2, done)?.0))
        .await
        .unwrap();
    assert_eq!(free, Plan::Free);
}

#[tokio::test]
async fn comments_on_a_revision_stay_out_of_the_cards_discussion() {
    let (_dir, s, _) = setup().await;
    let a = add(&s, 1, "logo.png", b"one").await;
    s.write(move |tx| {
        artifact_review::add_comment(tx, 310, &ANN, "TRK", a.id, 1, "the corner is cut off")
    })
    .await
    .unwrap();
    let (on_revision, on_card, on_other) = s
        .read(move |c| {
            Ok((
                artifact_review::list_comments(c, "TRK", a.id, 1)?,
                comments::list_comments(c, "TRK", 1)?,
                comments::list_comments(c, "TRK", 2)?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(on_revision.len(), 1);
    assert_eq!(on_revision[0].body, "the corner is cut off");
    assert!(on_card.is_empty());
    assert!(on_other.is_empty());
}

#[tokio::test]
async fn a_pending_revision_asks_for_review_in_the_inbox_until_decided() {
    let (_dir, s, _) = setup().await;
    let a = add(&s, 1, "logo.png", b"one").await;
    async fn waiting(s: &Store) -> Result<Vec<inbox::Item>, StoreError> {
        s.read(|c| inbox::items(c, 1_000_000, None, None)).await
    }
    let items = waiting(&s).await.unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].kind, inbox::Kind::ReviewRequest);
    assert!(items[0].reason.contains("logo.png"));
    assert_eq!(items[0].signals[0].review_id, None);

    decide(&s, ANN, a.id, 1, Verdict::Approve, None)
        .await
        .unwrap();
    assert!(waiting(&s).await.unwrap().is_empty());

    add_next(&s, a.id, b"two").await;
    assert_eq!(waiting(&s).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_decision_is_never_changed_in_the_database() {
    let (_dir, s, _) = setup().await;
    let a = add(&s, 1, "logo.png", b"one").await;
    decide(&s, ANN, a.id, 1, Verdict::Approve, None)
        .await
        .unwrap();
    let outcome = s
        .write(|tx| {
            tx.execute("UPDATE artifact_decision SET decision = 'reject'", [])?;
            Ok(())
        })
        .await;
    assert!(outcome.is_err());
}
