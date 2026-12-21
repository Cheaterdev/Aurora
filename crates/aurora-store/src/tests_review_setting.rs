//! Migration 0083 and the "agent approvals count" setting: off by default,
//! the owner's alone, one event per change, and `revision_approved` for a
//! person's and an agent's approval with the setting off and on.

use crate::events::{self, EventFilter};
use crate::projects::Rejection;
use crate::reviews::{self, ActorKind, Review, Verdict};
use crate::tests_reviews::{MIA, REX, World, agent, ask, decide, member, open, owner, world};
use crate::{Store, StoreError};

async fn decide_as(store: &Store, by: crate::auth::Principal, review: i64, v: Verdict) -> Review {
    decide(store, by, review, v).await.unwrap()
}

async fn set(store: &Store, by: crate::auth::Principal, on: bool) -> Result<bool, StoreError> {
    store
        .write(move |tx| reviews::set_agent_approvals_count(tx, 200, &by, "AA", on))
        .await
}

async fn counts(store: &Store) -> bool {
    store
        .read(|c| reviews::agent_approvals_count(c, 1))
        .await
        .unwrap()
}

async fn approved(store: &Store, revision_id: i64) -> bool {
    store
        .read(move |c| reviews::revision_approved(c, revision_id))
        .await
        .unwrap()
}

/// A review with Mia (person) and Rex (agent) asked; its revision's row id.
async fn asked(w: &World) -> (i64, i64) {
    let review = open(&w.store, owner()).await.unwrap();
    ask(&w.store, owner(), review.id, MIA).await.unwrap();
    ask(&w.store, owner(), review.id, REX).await.unwrap();
    (review.id, review.revision_id)
}

#[tokio::test]
async fn the_setting_is_off_by_default_and_the_owners_alone() {
    let w = world(None).await;
    assert!(!counts(&w.store).await);

    let refused = set(&w.store, member(MIA), true).await.unwrap_err();
    assert!(matches!(
        refused,
        StoreError::Rejected(Rejection::Forbidden(_))
    ));
    let refused = set(&w.store, agent(REX), true).await.unwrap_err();
    assert!(matches!(
        refused,
        StoreError::Rejected(Rejection::Forbidden(_))
    ));
    assert!(!counts(&w.store).await);

    assert!(set(&w.store, owner(), true).await.unwrap());
    assert!(counts(&w.store).await);
    // The same value again changes nothing and writes no event.
    assert!(!set(&w.store, owner(), true).await.unwrap());
    assert!(set(&w.store, owner(), false).await.unwrap());
    assert!(!counts(&w.store).await);

    let events = w
        .store
        .read(|c| events::read_events(c, 0, Some(5000), &EventFilter::default()))
        .await
        .unwrap();
    let changes: Vec<_> = events
        .iter()
        .filter(|e| e.payload.get("agent_approvals_count").is_some())
        .map(|e| e.payload["agent_approvals_count"].as_bool())
        .collect();
    assert_eq!(changes, vec![Some(true), Some(false)]);
}

#[tokio::test]
async fn a_person_approval_counts_with_the_setting_off_and_on() {
    let w = world(None).await;
    let (review, revision) = asked(&w).await;
    assert!(!approved(&w.store, revision).await, "no decision yet");

    decide_as(&w.store, member(MIA), review, Verdict::Approve).await;
    assert!(approved(&w.store, revision).await);
    set(&w.store, owner(), true).await.unwrap();
    assert!(approved(&w.store, revision).await);
}

#[tokio::test]
async fn an_agent_approval_counts_only_while_the_setting_is_on() {
    let w = world(None).await;
    let (review, revision) = asked(&w).await;

    let after = decide_as(&w.store, agent(REX), review, Verdict::Approve).await;
    assert_eq!(after.agent_approvals, 1);
    assert_eq!(after.person_approvals, 0);
    assert_eq!(after.decisions[0].actor_kind, ActorKind::Agent);
    assert_eq!(after.state, reviews::ReviewState::Open);

    assert!(!approved(&w.store, revision).await, "setting off");
    set(&w.store, owner(), true).await.unwrap();
    assert!(approved(&w.store, revision).await, "setting on");
    // Turning it on never rewrites the review: its own state stays as it was
    // and the approval is still shown as an agent's.
    let shown = w
        .store
        .read(|c| reviews::for_issue(c, "AA", 1))
        .await
        .unwrap();
    assert_eq!(shown[0].state, reviews::ReviewState::Open);
    assert_eq!(shown[0].person_approvals, 0);
    assert_eq!(shown[0].agent_approvals, 1);
    set(&w.store, owner(), false).await.unwrap();
    assert!(!approved(&w.store, revision).await);
}

#[tokio::test]
async fn a_standing_objection_beats_any_approval() {
    let w = world(None).await;
    let (review, revision) = asked(&w).await;
    set(&w.store, owner(), true).await.unwrap();

    decide_as(&w.store, agent(REX), review, Verdict::Approve).await;
    assert!(approved(&w.store, revision).await);
    decide_as(&w.store, member(MIA), review, Verdict::RequestChanges).await;
    assert!(!approved(&w.store, revision).await);
    // Mia's newest decision counts: she approves after all.
    decide_as(&w.store, member(MIA), review, Verdict::Approve).await;
    assert!(approved(&w.store, revision).await);
    decide_as(&w.store, owner(), review, Verdict::Reject).await;
    assert!(!approved(&w.store, revision).await);
}

#[tokio::test]
async fn a_revision_with_no_review_is_not_approved() {
    let w = world(None).await;
    set(&w.store, owner(), true).await.unwrap();
    assert!(!approved(&w.store, 1).await);
}

#[tokio::test]
async fn migration_0083_adds_the_column_off() {
    let w = world(None).await;
    let value: i64 = w
        .store
        .read(|c| {
            Ok(
                c.query_row("SELECT agent_approvals_count FROM project", [], |r| {
                    r.get(0)
                })?,
            )
        })
        .await
        .unwrap();
    assert_eq!(value, 0);
    assert!(
        crate::migrations::MIGRATIONS
            .iter()
            .any(|m| m.version == 83)
    );
}
