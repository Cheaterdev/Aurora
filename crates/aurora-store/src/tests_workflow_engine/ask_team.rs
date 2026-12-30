//! Action blocks that ask a team for advice.

use serde_json::{Value, json};

use super::*;
use crate::runs::{Outcome, RunStatus};

/// A block on the owner's card changes that asks `helper`.
fn ask() -> Value {
    json!({"key": "ask", "on": "issue.updated", "settle_seconds": 0,
           "condition": {"field": "actor_id", "op": "eq",
                         "value": crate::tests_support::TEST_USER_ID},
           "action": {"kind": "ask_team", "agent": "helper",
                      "question": "Is {issue} sound? @scout"}})
}

/// Replaces the workflow of [`world`] by one of these blocks.
async fn rules(store: &Store, links: Value, budget: Value) -> Result<(), StoreError> {
    run_engine(store, 10).await;
    store
        .write(move |tx| {
            workflows::set_enabled(tx, 20, &owner(), "TRK", "build", false)?;
            let definition = json!({"name": "rules", "budget": budget, "links": links});
            workflows::create_workflow(tx, 21, &owner(), "TRK", Draft { definition })?;
            workflows::set_enabled(tx, 22, &owner(), "TRK", "rules", true)?;
            Ok(())
        })
        .await
}

/// The workflow also reacts to comments and finished runs, which neither the
/// question nor its answer may set off.
fn listeners() -> [Value; 2] {
    ["comment.created", "run.finished"].map(|on| {
        json!({"key": on.replace('.', "-"), "on": on, "settle_seconds": 0, "round_limit": 3,
               "condition": {"field": "actor_id", "op": "ne", "value": 999},
               "action": {"kind": "comment", "text": "heard"}})
    })
}

#[tokio::test]
async fn a_block_asks_a_team_that_only_answers_and_proposes() {
    let (_dir, store) = world(0).await;
    more_agents(&store).await;
    let [comments, finished] = listeners();
    rules(
        &store,
        json!([ask(), comments, finished]),
        json!({"max_runs_per_day": 5}),
    )
    .await
    .unwrap();
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM run r JOIN workflow_firing f ON f.run_id = r.id
             JOIN comment c ON c.id = r.question_id
             JOIN agent a ON a.id = r.agent_id JOIN api_key k ON k.id = r.key_id
             WHERE a.user_id = 4 AND r.workflow_link = 'ask' AND r.workflow_node IS NULL
               AND r.worktree_path IS NULL AND k.scope = 'read'
               AND c.body = 'Asking the helper team for advice: Is TRK-1 sound? @scout'"
        )
        .await,
        1
    );
    store
        .write(|tx| {
            let run = tx.query_row("SELECT id FROM run", [], |r| r.get(0))?;
            let said = "Fine.\nPROPOSE: Cover it | No test does. | A test fails without it.";
            let mut outcome = Outcome::new(RunStatus::Succeeded);
            outcome.answer = Some(said.into());
            runs::finish_run(tx, 40, None, run, outcome)?;
            Ok(())
        })
        .await
        .unwrap();
    run_engine(&store, 200).await;
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(number(&store, FIRINGS).await, 1);
    assert_eq!(number(&store, "SELECT COUNT(*) FROM comment").await, 2);
    // The helper team may not create cards: its proposal stays words.
    assert_eq!(number(&store, "SELECT COUNT(*) FROM issue").await, 1);
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM issue WHERE number = 1 AND title = 'two' AND assignee_id IS NULL
               AND workflow_id IS NULL"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn the_run_budget_counts_advice() {
    let (_dir, store) = world(0).await;
    more_agents(&store).await;
    rules(&store, json!([ask()]), json!({"max_runs_per_day": 1}))
        .await
        .unwrap();
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    retitle(&store, "three").await;
    run_engine(&store, 200).await;
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM comment WHERE body LIKE 'Asking%'"
        )
        .await,
        1
    );
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM workflow_firing
             WHERE state = 'stopped_limit' AND reason LIKE '%max_runs_per_day%'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a_definition_names_a_team_and_a_question_and_starts_one_run() {
    let start = json!({"key": "go", "after": "ask",
                       "action": {"kind": "start_agent", "agent": "bot"}});
    let mut wrong = ask();
    wrong["action"] = json!({"kind": "ask_team", "agent": "@card", "question": ""});
    for links in [json!([wrong]), json!([ask(), start])] {
        let (_dir, store) = world(0).await;
        more_agents(&store).await;
        let refused = rules(&store, links, json!({"max_runs_per_day": 5})).await;
        assert!(
            matches!(refused, Err(StoreError::Rejected(_))),
            "{refused:?}"
        );
    }
}
