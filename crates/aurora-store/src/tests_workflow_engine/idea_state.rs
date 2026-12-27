//! A workflow neither starts a run on an idea nor moves it out of that state.

use serde_json::json;

use super::*;

async fn put_in_idea(store: &Store) {
    store
        .write(|tx| {
            let state = crate::projects::StateType::Idea;
            let column_id =
                crate::projects::create_column(tx, 8, &owner(), "TRK", "Idea", state)?.id;
            let target = MoveTarget {
                column_id,
                ..MoveTarget::default()
            };
            crate::issues::move_issue(tx, 9, &owner(), "TRK", 1, target)?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_workflow_starts_no_run_on_an_idea() {
    let (_dir, store) = world(0).await;
    put_in_idea(&store).await;
    retitle(&store, "changed").await;
    run_engine(&store, 100).await;
    assert_eq!(number(&store, RUNS).await, 0);
    let (_, reason) = state(&store).await;
    assert!(reason.contains("still an idea"), "{reason}");
}

#[tokio::test]
async fn a_workflow_does_not_move_a_card_out_of_the_idea_state() {
    let (_dir, store) = world(0).await;
    put_in_idea(&store).await;
    store
        .write(|tx| {
            let started: i64 = tx.query_row(
                "SELECT id FROM \"column\" WHERE state_type = 'started'",
                [],
                |r| r.get(0),
            )?;
            let current = workflows::enabled_workflows(tx, "TRK")?.remove(0);
            let definition = json!({
                "name": "build",
                "budget": {"max_runs_per_day": 5},
                "nodes": [{"key": "build", "role": "Builder", "agent": "bot",
                           "rights": ["read", "move"]}],
                "links": [{"key": "forward", "on": "issue.updated", "settle_seconds": 0,
                           "round_limit": 5, "to": "build",
                           "action": {"kind": "move", "column_id": started}}]
            });
            let edit = workflows::Edit {
                version: current.version,
                definition,
            };
            workflows::update_workflow(tx, 20, &owner(), "TRK", "build", edit)?;
            Ok(())
        })
        .await
        .unwrap();
    retitle(&store, "changed").await;
    run_engine(&store, 100).await;
    let idea = "SELECT COUNT(*) FROM issue i JOIN \"column\" c ON c.id = i.column_id
                WHERE i.number = 1 AND c.state_type = 'idea'";
    assert_eq!(number(&store, idea).await, 1);
    let (_, reason) = state(&store).await;
    assert!(reason.contains("only a person"), "{reason}");
}
