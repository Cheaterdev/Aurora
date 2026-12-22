//! Migration 0084 and the review gate on integration: refused without a
//! current approval, after changes were requested or a rejection, and on a
//! newer unreviewed revision; allowed after approval; an agent's approval
//! ignored unless the setting is on; the owner's override recorded.

use crate::auth::Principal;
use crate::changes;
use crate::events::{self, EventFilter};
use crate::gates::{self, Operation, Subject};
use crate::projects::Rejection;
use crate::review_gate::{self, GATE, ReviewApproval};
use crate::reviews::{self, Verdict};
use crate::tests_reviews::{
    MIA, REX, SECOND, World, agent, ask, decide, member, open, owner, run_with_commit, world,
};
use crate::tests_support::TEST_USER_ID;
use crate::{Store, StoreError};

/// The reasons the review gate gives for the task's change now.
async fn blocks(store: &Store) -> Vec<String> {
    store
        .read(|c| {
            let change = changes::for_issue(c, "AA", 1)?.unwrap();
            let decision = gates::evaluate_with(
                &[&ReviewApproval],
                c,
                Operation::Integrate,
                Subject::Change {
                    project_id: 1,
                    change_id: change.id,
                },
            )?;
            Ok(decision
                .blocks
                .into_iter()
                .map(|b| b.block.reason)
                .collect())
        })
        .await
        .unwrap()
}

async fn set_required(store: &Store, by: Principal, on: bool) -> Result<bool, StoreError> {
    store
        .write(move |tx| review_gate::set_required(tx, 300, &by, "AA", on))
        .await
}

async fn override_it(store: &Store, by: Principal, why: &'static str) -> Result<bool, StoreError> {
    store
        .write(move |tx| review_gate::override_review(tx, 310, &by, "AA", 1, why))
        .await
}

/// A review of the first revision with Mia (person) and Rex (agent) asked.
async fn asked(w: &World) -> i64 {
    let review = open(&w.store, owner()).await.unwrap();
    ask(&w.store, owner(), review.id, MIA).await.unwrap();
    ask(&w.store, owner(), review.id, REX).await.unwrap();
    review.id
}

#[tokio::test]
async fn review_is_required_by_default_and_the_setting_is_the_owners_alone() {
    let w = world(None).await;
    let refused = set_required(&w.store, member(MIA), false)
        .await
        .unwrap_err();
    assert!(matches!(
        refused,
        StoreError::Rejected(Rejection::Forbidden(_))
    ));
    assert_eq!(blocks(&w.store).await.len(), 1, "on by default");
    assert!(set_required(&w.store, owner(), false).await.unwrap());
    assert!(!set_required(&w.store, owner(), false).await.unwrap());
    assert!(blocks(&w.store).await.is_empty(), "setting off");
    assert!(set_required(&w.store, owner(), true).await.unwrap());
    assert_eq!(blocks(&w.store).await.len(), 1);
}

#[tokio::test]
async fn refused_without_a_review_allowed_after_a_persons_approval() {
    let w = world(None).await;
    let why = blocks(&w.store).await;
    assert!(why[0].contains("has not been reviewed"), "{why:?}");
    assert!(why[0].contains("only the owner can override"), "{why:?}");

    let review = asked(&w).await;
    assert_eq!(blocks(&w.store).await.len(), 1, "asked, not decided");
    decide(&w.store, member(MIA), review, Verdict::Approve)
        .await
        .unwrap();
    assert!(blocks(&w.store).await.is_empty());
}

#[tokio::test]
async fn the_owner_alone_approves_a_run_they_started() {
    let w = world(Some(TEST_USER_ID)).await;
    let review = asked(&w).await;
    let approved = decide(&w.store, owner(), review, Verdict::Approve)
        .await
        .unwrap();
    assert_eq!(approved.decisions[0].actor_id, TEST_USER_ID);
    assert!(blocks(&w.store).await.is_empty());

    let w = world(Some(MIA)).await;
    let review = asked(&w).await;
    for by in [member(MIA), agent(w.bot)] {
        let refused = decide(&w.store, by, review, Verdict::Approve).await;
        assert!(matches!(
            refused.unwrap_err(),
            StoreError::Rejected(Rejection::Forbidden(_))
        ));
    }
    assert_eq!(blocks(&w.store).await.len(), 1);
}

#[tokio::test]
async fn refused_after_changes_were_requested_or_a_rejection() {
    let w = world(None).await;
    let review = asked(&w).await;
    decide(&w.store, member(MIA), review, Verdict::Approve)
        .await
        .unwrap();
    decide(&w.store, owner(), review, Verdict::RequestChanges)
        .await
        .unwrap();
    let why = blocks(&w.store).await;
    assert!(why[0].contains("changes were requested"), "{why:?}");

    decide(&w.store, owner(), review, Verdict::Reject)
        .await
        .unwrap();
    let why = blocks(&w.store).await;
    assert!(why[0].contains("was rejected"), "{why:?}");
}

#[tokio::test]
async fn refused_on_a_newer_revision_without_a_decision() {
    let w = world(None).await;
    let review = asked(&w).await;
    decide(&w.store, member(MIA), review, Verdict::Approve)
        .await
        .unwrap();
    assert!(blocks(&w.store).await.is_empty());

    run_with_commit(&w, 20, SECOND, None).await;
    let why = blocks(&w.store).await;
    assert_eq!(why.len(), 1);
    assert!(why[0].contains("no approval"), "{why:?}");
}

#[tokio::test]
async fn an_agents_approval_is_ignored_unless_the_setting_is_on() {
    let w = world(None).await;
    let review = asked(&w).await;
    decide(&w.store, agent(REX), review, Verdict::Approve)
        .await
        .unwrap();
    let why = blocks(&w.store).await;
    assert!(
        why[0].contains("agent's approval does not count"),
        "{why:?}"
    );

    w.store
        .write(|tx| reviews::set_agent_approvals_count(tx, 320, &owner(), "AA", true))
        .await
        .unwrap();
    assert!(blocks(&w.store).await.is_empty());
}

#[tokio::test]
async fn the_owner_overrides_one_revision_and_it_is_recorded() {
    let w = world(None).await;
    let refused = override_it(&w.store, member(MIA), "ship it").await;
    assert!(matches!(
        refused.unwrap_err(),
        StoreError::Rejected(Rejection::Forbidden(_))
    ));
    let empty = override_it(&w.store, owner(), "  ").await;
    assert!(matches!(
        empty.unwrap_err(),
        StoreError::Rejected(Rejection::Invalid(_))
    ));

    assert!(override_it(&w.store, owner(), "urgent fix").await.unwrap());
    assert!(
        !override_it(&w.store, owner(), "again").await.unwrap(),
        "a repeat changes nothing"
    );
    assert!(blocks(&w.store).await.is_empty());

    let log = w
        .store
        .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap();
    let overrides: Vec<_> = log
        .iter()
        .filter(|e| e.kind == gates::OVERRIDDEN_EVENT)
        .collect();
    assert_eq!(overrides.len(), 1);
    assert_eq!(overrides[0].payload["gate"], GATE);
    assert_eq!(overrides[0].payload["reason"], "urgent fix");
    assert_eq!(overrides[0].payload["operation"], "integrate");
    assert_eq!(overrides[0].actor, Some(TEST_USER_ID));

    run_with_commit(&w, 20, SECOND, None).await;
    assert_eq!(
        blocks(&w.store).await.len(),
        1,
        "a newer revision is blocked again"
    );
    let nothing = override_it(&w.store, owner(), "x").await;
    assert!(
        nothing.is_ok(),
        "the newer revision can be overridden itself"
    );
}

#[tokio::test]
async fn an_override_with_nothing_to_override_is_refused() {
    let w = world(None).await;
    set_required(&w.store, owner(), false).await.unwrap();
    let refused = override_it(&w.store, owner(), "why").await.unwrap_err();
    assert!(matches!(
        refused,
        StoreError::Rejected(Rejection::Conflict(_))
    ));
}
