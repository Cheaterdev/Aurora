//! The marker of a limit stop: who is told, what takes it down and who may.

use serde_json::json;

use super::*;
use crate::{Rejection, notifications};

const OPEN: &str = "SELECT COUNT(*) FROM workflow_firing WHERE marker = 'open'";
const MARKED: &str = "SELECT COALESCE(MAX(id), 0) FROM workflow_firing WHERE marker = 'open'";
const TOLD: &str = "SELECT COUNT(*) FROM notification WHERE kind = 'workflow_limit'";

fn person(user_id: i64, role: Role) -> Principal {
    Principal {
        user_id,
        role,
        scope: Scope::Write,
    }
}

/// A run loop stopped at its round limit, with a member beside the owner.
async fn stopped() -> (tempfile::TempDir, Store, i64) {
    let (dir, store) = world(0).await;
    store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (2, 'member', 'human', 'member')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    rebuild(
        &store,
        json!({"max_runs_per_day": 50}),
        again("run.finished"),
    )
    .await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    for round in 1..=3 {
        finish(&store, 1, round * 100 + 1).await;
        run_engine(&store, (round + 1) * 100).await;
    }
    let id = number(&store, MARKED).await;
    (dir, store, id)
}

async fn dismiss(
    store: &Store,
    actor: Principal,
    project: &'static str,
    id: i64,
) -> Result<engine::Firing, StoreError> {
    store
        .write(move |tx| engine::dismiss(tx, 900, &actor, project, id))
        .await
}

/// Edits the round limit of the workflow's last link.
async fn raise(store: &Store, actor: Principal, limit: i64) {
    store
        .write(move |tx| {
            let current = workflows::enabled_workflows(tx, "TRK")?.remove(0);
            workflows::set_enabled(tx, 901, &owner(), "TRK", "build", false)?;
            let mut definition = serde_json::to_value(&current.definition)?;
            let links = definition["links"].as_array_mut().expect("links");
            links.last_mut().expect("a link")["round_limit"] = json!(limit);
            let edit = workflows::Edit {
                version: current.version,
                definition,
            };
            workflows::update_workflow(tx, 902, &actor, "TRK", "build", edit)?;
            workflows::set_enabled(tx, 903, &owner(), "TRK", "build", true)?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_limit_stop_marks_the_card_and_tells_owners_and_members() {
    let (_dir, store, id) = stopped().await;
    assert_eq!(number(&store, OPEN).await, 1);
    let people = "SELECT COUNT(*) FROM user WHERE role IN ('owner', 'member')";
    assert_eq!(number(&store, TOLD).await, number(&store, people).await);
    // The owner and the member, neither of them assigned to the card.
    let ours = "SELECT COUNT(*) FROM notification WHERE user_id IN (1, 2)";
    assert_eq!(number(&store, ours).await, 2);
    let agents = "SELECT COUNT(*) FROM notification WHERE user_id = 3";
    assert_eq!(number(&store, agents).await, 0);
    let (listed, marked) = store
        .read(|c| {
            Ok((
                notifications::list(c, 2)?,
                engine::limit_markers(c, "TRK", 1)?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(listed[0].kind, "workflow_limit");
    assert_eq!(listed[0].firing_id, Some(id));
    assert_eq!((listed[0].run_id, listed[0].outcome), (None, None));
    let reason = listed[0].reason.as_deref().unwrap();
    assert!(
        reason.contains("waiting for a person: round limit of link \"again\""),
        "{reason}"
    );
    assert_eq!(marked.len(), 1);
    assert_eq!(marked[0].state, "stopped_limit");
}

#[tokio::test]
async fn a_second_stop_for_the_same_reason_adds_no_marker_and_tells_nobody_again() {
    let (_dir, store) = world(0).await;
    let mut link = again("comment.created");
    link.as_object_mut().unwrap().remove("from");
    rebuild(&store, json!({"max_runs_per_day": 50}), link).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    for round in 1..=3 {
        agent_comments(&store, round * 100 + 1).await;
        finish(&store, 1, round * 100 + 2).await;
        run_engine(&store, (round + 1) * 100).await;
    }
    let told = number(&store, TOLD).await;
    agent_comments(&store, 501).await;
    run_engine(&store, 600).await;
    assert_eq!(number(&store, STOPPED).await, 2);
    assert_eq!(number(&store, OPEN).await, 1);
    assert_eq!(number(&store, TOLD).await, told);
    // Once dismissed, the next stop is news again.
    let id = number(&store, MARKED).await;
    dismiss(&store, owner(), "TRK", id).await.unwrap();
    agent_comments(&store, 901).await;
    run_engine(&store, 1000).await;
    assert_eq!(number(&store, OPEN).await, 1);
    assert_eq!(number(&store, TOLD).await, told * 2);
}

#[tokio::test]
async fn only_a_person_dismisses_once_and_only_in_the_firings_project() {
    let (_dir, store, id) = stopped().await;
    store
        .write(|tx| {
            projects::create_project(tx, 850, "OTH", "Other", None)?;
            Ok(())
        })
        .await
        .unwrap();
    let refused = dismiss(&store, person(3, Role::Agent), "TRK", id).await;
    assert!(
        matches!(refused, Err(StoreError::Rejected(Rejection::Forbidden(_)))),
        "{refused:?}"
    );
    let elsewhere = dismiss(&store, owner(), "OTH", id).await;
    assert!(
        matches!(elsewhere, Err(StoreError::Rejected(Rejection::NotFound(_)))),
        "{elsewhere:?}"
    );
    assert_eq!(number(&store, OPEN).await, 1);
    let firing = dismiss(&store, person(2, Role::Member), "TRK", id)
        .await
        .unwrap();
    assert_eq!(firing.state, "stopped_limit");
    assert_eq!(number(&store, OPEN).await, 0);
    let again = dismiss(&store, owner(), "TRK", id).await;
    assert!(
        matches!(again, Err(StoreError::Rejected(Rejection::Conflict(_)))),
        "{again:?}"
    );
    let events = "SELECT COUNT(*) FROM event WHERE kind = 'workflow.dismissed'";
    assert_eq!(number(&store, events).await, 1);
    // Dismissing retries nothing.
    let runs = number(&store, RUNS).await;
    run_engine(&store, 1_000_000).await;
    assert_eq!(number(&store, RUNS).await, runs);
}

#[tokio::test]
async fn a_persons_edit_takes_the_marker_down_and_an_agents_does_not() {
    let (_dir, store, _) = stopped().await;
    store
        .write(|tx| {
            tx.execute("UPDATE agent SET manage_workflows = 1", [])?;
            Ok(())
        })
        .await
        .unwrap();
    raise(&store, person(3, Role::Agent), 3).await;
    assert_eq!(number(&store, OPEN).await, 1);
    raise(&store, person(2, Role::Member), 4).await;
    assert_eq!(number(&store, OPEN).await, 0);
    let resolved = "SELECT COUNT(*) FROM workflow_firing WHERE marker = 'resolved'";
    assert_eq!(number(&store, resolved).await, 1);
}

#[tokio::test]
async fn a_confirmed_link_that_then_hits_a_limit_tells_people_of_both() {
    let (_dir, store) = world(0).await;
    second_card(&store).await;
    store
        .write(|tx| {
            let current = workflows::enabled_workflows(tx, "TRK")?.remove(0);
            let mut definition = serde_json::to_value(&current.definition)?;
            definition["budget"] = json!({"max_runs_per_day": 1});
            definition["links"][0]["requires_confirmation"] = json!(true);
            let edit = workflows::Edit {
                version: current.version,
                definition,
            };
            workflows::update_workflow(tx, 35, &owner(), "TRK", "build", edit)?;
            Ok(())
        })
        .await
        .unwrap();
    retitle(&store, "three").await;
    retitle_second(&store, "four").await;
    run_engine(&store, 100).await;
    // Both are asked about while the budget is free; the second answer to act
    // finds it spent.
    for card in [1, 2] {
        store
            .write(move |tx| {
                let id = engine::waiting(tx, "TRK", card)?[0].id;
                engine::confirm(tx, 110, &owner(), "TRK", id)
            })
            .await
            .unwrap();
        run_engine(&store, 120 + card).await;
    }
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(number(&store, OPEN).await, 1);
    // The owner was told twice of the stopped firing: the question and the stop.
    let both = "SELECT COUNT(*) FROM notification n
                JOIN workflow_firing f ON f.id = n.firing_id AND f.marker = 'open'
                WHERE n.user_id = 1";
    assert_eq!(number(&store, both).await, 2);
}
