//! A workflow pauses itself: a burst of people's changes, an edit of the plan
//! document, and a card in flight that a person closes, cancels or reassigns.

use super::*;
use crate::documents::{self, DocumentPatch, NewDocument};
use crate::issues::IssuePatch;
use crate::notifications;
use crate::workflows::PauseRequest;

const PAUSES: &str = "SELECT COUNT(*) FROM event WHERE kind = 'workflow.paused'";
/// The notifications of the owner about a pause.
const TOLD: &str =
    "SELECT COUNT(*) FROM notification WHERE kind = 'workflow_paused' AND user_id = 1";
const TITLES: [&str; 12] = ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"];

fn bot() -> Principal {
    Principal {
        user_id: 3,
        role: Role::Agent,
        scope: Scope::Write,
    }
}

async fn change(store: &Store, actor: Principal, now: i64, patch: IssuePatch) {
    store
        .write(move |tx| {
            crate::issues::update_issue(tx, now, &actor, "TRK", 1, patch)?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn rename(store: &Store, actor: Principal, now: i64, title: &str) {
    let patch = IssuePatch {
        title: Some(title.into()),
        ..Default::default()
    };
    change(store, actor, now, patch).await;
}

async fn current(store: &Store) -> workflows::Workflow {
    store
        .read(|c| workflows::get_workflow(c, &owner(), "TRK", "build"))
        .await
        .unwrap()
}

/// The reason of a pause no one made.
async fn reason(store: &Store) -> Option<String> {
    current(store).await.paused.map(|p| {
        assert_eq!((p.by, p.by_id), (None, None));
        p.reason
    })
}

async fn edit(
    store: &Store,
    field: &'static str,
    value: serde_json::Value,
) -> Result<(), StoreError> {
    store
        .write(move |tx| {
            let now = workflows::get_workflow(tx, &owner(), "TRK", "build")?;
            let mut definition = serde_json::to_value(&now.definition)?;
            definition[field] = value;
            let edit = workflows::Edit {
                version: now.version,
                definition,
            };
            workflows::update_workflow(tx, 7, &owner(), "TRK", "build", edit)?;
            Ok(())
        })
        .await
}

async fn resume(store: &Store) -> workflows::Resumed {
    store
        .write(|tx| workflows::resume(tx, 900_000, &owner(), "TRK", "build"))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_burst_of_peoples_changes_pauses_the_workflow() {
    let (_dir, store) = world(0).await;
    let burst = current(&store).await.definition.burst;
    assert_eq!((burst.changes, burst.window_seconds), (10, 300));
    // With the card's creation these are nine changes by a person.
    for title in &TITLES[..8] {
        rename(&store, owner(), 10, title).await;
    }
    run_engine(&store, 10).await;
    assert_eq!(reason(&store).await, None);
    let runs = number(&store, RUNS).await;

    rename(&store, owner(), 20, "tenth").await;
    run_engine(&store, 30).await;
    assert_eq!(
        reason(&store).await.as_deref(),
        Some("automatic: 10 changes by people to the board within 300 seconds, on TRK-1")
    );
    // The change that set it off is held too.
    assert_eq!(number(&store, RUNS).await, runs);
    let agents = "SELECT COUNT(*) FROM notification WHERE user_id = 3";
    assert_eq!(number(&store, agents).await, 0);
    assert_eq!(number(&store, TOLD).await, 1);
    let listed = store.read(|c| notifications::list(c, 1)).await.unwrap();
    assert_eq!(listed[0].issue, "TRK-1");
    let told = listed[0].reason.as_deref().unwrap();
    assert!(
        told.starts_with("workflow \"build\" paused: automatic: 10"),
        "{told}"
    );

    rename(&store, owner(), 40, "more").await;
    run_engine(&store, 50).await;
    let resumed = resume(&store).await;
    assert_eq!(resumed.changes.len(), 1);
    assert_eq!(resumed.changes[0].issue.as_deref(), Some("TRK-1"));
    assert_eq!(resumed.changes[0].by.as_deref(), Some("owner"));
    assert_eq!(resumed.omitted_changes, 0);
    // What came before the resume does not count towards the next burst.
    rename(&store, owner(), 60, "after").await;
    run_engine(&store, 900_001).await;
    assert_eq!(reason(&store).await, None);
    assert_eq!(number(&store, PAUSES).await, 1);
}

#[tokio::test]
async fn the_burst_limit_counts_only_people_within_the_window() {
    let (_dir, store) = world(0).await;
    let limit = json!({"changes": 3, "window_seconds": 60});
    edit(&store, "burst", limit).await.unwrap();
    for (title, now) in TITLES.iter().zip([100_000, 200_000, 300_000]) {
        rename(&store, owner(), now, title).await;
    }
    for (title, now) in TITLES[3..].iter().zip([300_001, 300_002, 300_003]) {
        rename(&store, bot(), now, title).await;
    }
    run_engine(&store, 300_010).await;
    assert_eq!(reason(&store).await, None);

    rename(&store, owner(), 330_000, "x").await;
    rename(&store, owner(), 359_000, "y").await;
    run_engine(&store, 359_001).await;
    let why = reason(&store).await.expect("paused");
    assert!(why.contains("3 changes by people"), "{why}");

    let wrong = json!({"changes": 0, "window_seconds": 60});
    assert!(edit(&store, "burst", wrong).await.is_err());
}

#[tokio::test]
async fn a_burst_never_pauses_a_paused_workflow() {
    let (_dir, store) = world(0).await;
    store
        .write(|tx| {
            let request = PauseRequest {
                reason: "replanning".into(),
                stop_runs: false,
            };
            workflows::pause(tx, 8, &owner(), "TRK", "build", request)
        })
        .await
        .unwrap();
    for title in TITLES {
        rename(&store, owner(), 10, title).await;
    }
    run_engine(&store, 100).await;
    let paused = current(&store).await.paused.expect("paused");
    assert_eq!(
        (paused.by.as_deref(), paused.reason.as_str()),
        (Some("owner"), "replanning")
    );
    assert_eq!(number(&store, PAUSES).await, 1);
    assert_eq!(number(&store, TOLD).await, 0);
    // The engine had not read them all before the resume in this case either.
    for title in TITLES {
        rename(&store, owner(), 200, title).await;
    }
    assert_eq!(resume(&store).await.changes.len(), 24);
    run_engine(&store, 900_001).await;
    assert_eq!(number(&store, PAUSES).await, 1);
}

#[tokio::test]
async fn a_persons_edit_of_the_plan_document_pauses() {
    let (_dir, store) = world(0).await;
    let (plan, other) = store
        .write(|tx| {
            let mut ids = Vec::new();
            for title in ["Plan", "Other"] {
                let new = NewDocument {
                    title: title.into(),
                    body: None,
                    parent: None,
                };
                ids.push(
                    documents::create_document(tx, 6, &owner(), "TRK", new)?
                        .document
                        .id,
                );
            }
            Ok((ids[0], ids[1]))
        })
        .await
        .unwrap();
    assert!(edit(&store, "plan_document", json!(999)).await.is_err());
    edit(&store, "plan_document", json!(plan)).await.unwrap();

    let write = async |actor: Principal, id: i64, body: &'static str| {
        store
            .write(move |tx| {
                let patch = DocumentPatch {
                    body: Some(body.into()),
                    ..Default::default()
                };
                documents::update_document(tx, 20, &actor, "TRK", id, patch)?;
                Ok(())
            })
            .await
            .unwrap();
    };
    write(bot(), plan, "by an agent").await;
    write(owner(), other, "another document").await;
    run_engine(&store, 30).await;
    assert_eq!(reason(&store).await, None);

    write(owner(), plan, "new plan").await;
    run_engine(&store, 40).await;
    assert_eq!(
        reason(&store).await,
        Some(format!(
            "automatic: owner edited the plan document (document {plan})"
        ))
    );
    assert_eq!(number(&store, TOLD).await, 1);
    let listed = store.read(|c| notifications::list(c, 1)).await.unwrap();
    assert_eq!(listed[0].issue, "");

    write(owner(), plan, "newer plan").await;
    let changes = resume(&store).await.changes;
    assert_eq!(changes.len(), 1);
    assert_eq!(
        (changes[0].kind.as_str(), changes[0].issue.as_deref()),
        ("document.updated", None)
    );
}

/// A world whose card has a run of the workflow in flight.
async fn in_flight() -> (tempfile::TempDir, Store) {
    let (dir, store) = world(0).await;
    rename(&store, owner(), 10, "go").await;
    run_engine(&store, 100).await;
    assert_eq!(number(&store, RUNS).await, 1);
    (dir, store)
}

async fn move_to(store: &Store, actor: Principal, state: &'static str) {
    store
        .write(move |tx| {
            let column: i64 = tx.query_row(
                "SELECT id FROM \"column\" WHERE state_type = ?1 ORDER BY id LIMIT 1",
                [state],
                |r| r.get(0),
            )?;
            let target = MoveTarget {
                column_id: column,
                ..MoveTarget::default()
            };
            crate::issues::move_issue(tx, 200, &actor, "TRK", 1, target)?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn closing_or_canceling_a_card_in_flight_pauses() {
    for (state, did) in [("completed", "closed"), ("canceled", "canceled")] {
        let (_dir, store) = in_flight().await;
        move_to(&store, owner(), "started").await;
        run_engine(&store, 300).await;
        assert_eq!(reason(&store).await, None);
        move_to(&store, owner(), state).await;
        run_engine(&store, 400).await;
        assert_eq!(
            reason(&store).await,
            Some(format!(
                "automatic: owner {did} TRK-1, which had run 1 of this workflow in flight"
            ))
        );
        assert_eq!(number(&store, TOLD).await, 1);
    }
}

#[tokio::test]
async fn reassigning_a_card_in_flight_pauses() {
    let (_dir, store) = in_flight().await;
    let patch = IssuePatch {
        assignee_id: Some(Some(1)),
        ..Default::default()
    };
    change(&store, owner(), 200, patch).await;
    run_engine(&store, 300).await;
    let why = reason(&store).await.expect("paused");
    assert!(why.contains("owner reassigned TRK-1"), "{why}");
}

#[tokio::test]
async fn closing_a_card_with_nothing_in_flight_does_not_pause() {
    // A trigger still settling is not in flight: it goes stale instead.
    let (_dir, store) = world(120).await;
    rename(&store, owner(), 10, "go").await;
    run_engine(&store, 100).await;
    move_to(&store, owner(), "completed").await;
    run_engine(&store, 500_000).await;
    assert_eq!(reason(&store).await, None);
    assert_eq!(state(&store).await.0, "skipped_stale");
}

#[tokio::test]
async fn an_agent_closing_a_card_in_flight_does_not_pause() {
    let (_dir, store) = in_flight().await;
    // The one way an agent may still close the card it is running on.
    move_to(&store, bot(), "canceled").await;
    run_engine(&store, 300).await;
    assert_eq!(reason(&store).await, None);
}
