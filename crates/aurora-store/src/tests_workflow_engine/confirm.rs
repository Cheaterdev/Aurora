//! Links that wait for a person: confirming, rejecting and what the board did
//! meanwhile.

use serde_json::json;

use super::*;
use crate::{Rejection, notifications};

const WAITING: &str = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'waiting'";
const FIRING: &str = "SELECT MAX(id) FROM workflow_firing";
const ASKED: &str = "SELECT COUNT(*) FROM notification WHERE kind = 'confirmation'";

/// [`world`] with its link waiting for confirmation and a member beside the
/// owner, after one change to the card.
async fn asked() -> (tempfile::TempDir, Store, i64) {
    let (dir, store) = world(0).await;
    store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (2, 'member', 'human', 'member')",
                [],
            )?;
            let current = workflows::enabled_workflows(tx, "TRK")?.remove(0);
            let mut definition = serde_json::to_value(&current.definition)?;
            definition["links"][0]["requires_confirmation"] = json!(true);
            let edit = workflows::Edit {
                version: current.version,
                definition,
            };
            workflows::update_workflow(tx, 7, &owner(), "TRK", "build", edit)?;
            Ok(())
        })
        .await
        .unwrap();
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    let id = number(&store, FIRING).await;
    (dir, store, id)
}

async fn answer(
    store: &Store,
    actor: Principal,
    project: &'static str,
    id: i64,
    yes: bool,
) -> Result<engine::Firing, StoreError> {
    store
        .write(move |tx| {
            if yes {
                engine::confirm(tx, 200, &actor, project, id)
            } else {
                engine::reject(tx, 200, &actor, project, id)
            }
        })
        .await
}

fn member() -> Principal {
    Principal {
        user_id: 2,
        role: Role::Member,
        scope: Scope::Write,
    }
}

#[tokio::test]
async fn a_waiting_link_asks_owners_and_members_and_does_nothing() {
    let (_dir, store, id) = asked().await;
    run_engine(&store, 1_000_000).await;
    assert_eq!(number(&store, RUNS).await, 0);
    assert_eq!(number(&store, WAITING).await, 1);
    let people = "SELECT COUNT(*) FROM user WHERE role IN ('owner', 'member')";
    assert_eq!(number(&store, ASKED).await, number(&store, people).await);
    let ours = "SELECT COUNT(*) FROM notification WHERE user_id IN (1, 2)";
    assert_eq!(number(&store, ours).await, 2);
    let agents = "SELECT COUNT(*) FROM notification WHERE user_id = 3";
    assert_eq!(number(&store, agents).await, 0);
    let (listed, waiting) = store
        .read(|c| Ok((notifications::list(c, 2)?, engine::waiting(c, "TRK", 1)?)))
        .await
        .unwrap();
    assert_eq!(listed[0].kind, "confirmation");
    assert_eq!(listed[0].firing_id, Some(id));
    assert_eq!((listed[0].run_id, listed[0].outcome), (None, None));
    assert_eq!(listed[0].issue, "TRK-1");
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].action, "start a run of agent bot (node build)");
}

#[tokio::test]
async fn a_confirmed_link_acts_exactly_once() {
    let (_dir, store, id) = asked().await;
    let firing = answer(&store, member(), "TRK", id, true).await.unwrap();
    assert_eq!(firing.state, "pending");
    assert_eq!(number(&store, RUNS).await, 0);
    for yes in [true, false] {
        let again = answer(&store, owner(), "TRK", id, yes).await;
        assert!(
            matches!(again, Err(StoreError::Rejected(Rejection::Conflict(_)))),
            "{again:?}"
        );
    }
    run_engine(&store, 300).await;
    run_engine(&store, 400).await;
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(state(&store).await.0, "fired");
    let late = answer(&store, owner(), "TRK", id, true).await;
    assert!(late.is_err(), "{late:?}");
}

#[tokio::test]
async fn a_rejected_link_stops_its_path() {
    let (_dir, store, id) = asked().await;
    let firing = answer(&store, member(), "TRK", id, false).await.unwrap();
    assert_eq!(firing.state, "rejected");
    assert_eq!(firing.reason, "rejected by member");
    run_engine(&store, 1_000_000).await;
    assert_eq!(number(&store, RUNS).await, 0);
    assert!(answer(&store, owner(), "TRK", id, true).await.is_err());
    assert_eq!(state(&store).await.0, "rejected");
}

#[tokio::test]
async fn only_a_person_answers_and_only_in_the_firings_project() {
    let (_dir, store, id) = asked().await;
    let agent = Principal {
        user_id: 3,
        role: Role::Agent,
        scope: Scope::Write,
    };
    store
        .write(|tx| {
            projects::create_project(tx, 150, "OTH", "Other", None)?;
            Ok(())
        })
        .await
        .unwrap();
    for yes in [true, false] {
        let refused = answer(&store, agent, "TRK", id, yes).await;
        assert!(
            matches!(refused, Err(StoreError::Rejected(Rejection::Forbidden(_)))),
            "{refused:?}"
        );
        let elsewhere = answer(&store, member(), "OTH", id, yes).await;
        assert!(
            matches!(elsewhere, Err(StoreError::Rejected(Rejection::NotFound(_)))),
            "{elsewhere:?}"
        );
    }
    assert_eq!(number(&store, WAITING).await, 1);
}

#[tokio::test]
async fn a_confirmation_of_a_card_closed_meanwhile_is_stale() {
    // Closed before the answer, and between the answer and the engine.
    for closed_first in [true, false] {
        let (_dir, store, id) = asked().await;
        if closed_first {
            close(&store).await;
            run_engine(&store, 150).await;
        }
        answer(&store, owner(), "TRK", id, true).await.unwrap();
        if !closed_first {
            close(&store).await;
        }
        run_engine(&store, 300_000).await;
        assert_eq!(number(&store, RUNS).await, 0);
        let (state, reason) = state(&store).await;
        assert_eq!(state, "skipped_stale", "{closed_first}");
        assert!(reason.contains("moved or closed"), "{reason}");
    }
}

#[tokio::test]
async fn a_newer_question_replaces_the_older_but_not_a_confirmed_one() {
    let (_dir, store, first) = asked().await;
    retitle(&store, "three").await;
    run_engine(&store, 150).await;
    assert_eq!(number(&store, WAITING).await, 1);
    assert!(answer(&store, owner(), "TRK", first, true).await.is_err());
    let second = number(&store, FIRING).await;
    answer(&store, owner(), "TRK", second, true).await.unwrap();
    retitle(&store, "four").await;
    run_engine(&store, 300).await;
    // The confirmed one acted; the later change asks anew.
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(number(&store, FIRINGS).await, 3);
    assert_eq!(number(&store, WAITING).await, 1);
}
