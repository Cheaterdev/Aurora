//! Blocks that start the team which has the card.

use serde_json::json;

use super::*;
use crate::comments::NewComment;
use crate::issues::{IssuePatch, MoveTarget};

const HELPER: i64 = 4;
const SCOUT: i64 = 5;

async fn column(store: &Store, state: &'static str) -> i64 {
    store
        .read(move |c| {
            Ok(c.query_row(
                "SELECT id FROM \"column\" WHERE state_type = ?1 ORDER BY position LIMIT 1",
                [state],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap()
}

/// [`world`] with `helper` and `scout`, cards 2 and 3, and the workflow `todo`
/// alone on: a card moved to the first unstarted column starts its team.
async fn teams(settle: i64) -> (tempfile::TempDir, Store) {
    let (dir, store) = world(0).await;
    more_agents(&store).await;
    let todo = column(&store, "unstarted").await;
    run_engine(&store, 10).await;
    store
        .write(move |tx| {
            workflows::set_enabled(tx, 20, &owner(), "TRK", "build", false)?;
            for title in ["two", "three"] {
                let new = NewIssue {
                    title: title.into(),
                    ..NewIssue::default()
                };
                issues::create_issue(tx, 20, "TRK", new)?;
            }
            let go = json!({"key": "go", "on": "issue.moved", "settle_seconds": settle,
                "condition": {"field": "to_column_id", "op": "eq", "value": todo},
                "action": {"kind": "start_agent", "agent": workflows::CARD_TEAM}});
            let definition = json!({"name": "todo", "budget": {"max_runs_per_day": 9},
                                    "links": [go]});
            workflows::create_workflow(tx, 21, &owner(), "TRK", Draft { definition })?;
            workflows::set_enabled(tx, 22, &owner(), "TRK", "todo", true)?;
            Ok(())
        })
        .await
        .unwrap();
    (dir, store)
}

async fn give(store: &Store, number: i64, team: i64) {
    store
        .write(move |tx| {
            let patch = IssuePatch {
                assignee_id: Some(Some(team)),
                ..IssuePatch::default()
            };
            issues::update_issue(tx, 30, "TRK", number, patch)?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn move_to(store: &Store, number: i64, state: &'static str) {
    let column_id = column(store, state).await;
    store
        .write(move |tx| {
            let to = MoveTarget {
                column_id,
                ..MoveTarget::default()
            };
            issues::move_issue(tx, 30, "TRK", number, to)?;
            Ok(())
        })
        .await
        .unwrap();
}

/// `(card number, team)` of every run.
async fn started(store: &Store) -> Vec<(i64, String)> {
    store
        .read(|c| {
            Ok(c.prepare(
                "SELECT i.number, u.name FROM run r JOIN issue i ON i.id = r.issue_id
                 JOIN agent a ON a.id = r.agent_id JOIN user u ON u.id = a.user_id
                 ORDER BY i.number",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<_, _>>()?)
        })
        .await
        .unwrap()
}

async fn upcoming(store: &Store, number: i64) -> Vec<engine::Upcoming> {
    store
        .read(move |c| engine::upcoming(c, "TRK", number))
        .await
        .unwrap()
}

#[tokio::test]
async fn each_card_starts_its_own_team() {
    let (_dir, store) = teams(0).await;
    give(&store, 2, HELPER).await;
    give(&store, 3, SCOUT).await;
    move_to(&store, 2, "unstarted").await;
    move_to(&store, 3, "unstarted").await;
    run_engine(&store, 100).await;
    assert_eq!(
        started(&store).await,
        [(2, "helper".to_string()), (3, "scout".to_string())]
    );
}

#[tokio::test]
async fn the_card_shows_when_a_held_back_start_comes() {
    let (_dir, store) = teams(120).await;
    give(&store, 2, HELPER).await;
    move_to(&store, 2, "unstarted").await;
    run_engine(&store, 1_000).await;
    let coming = upcoming(&store, 2).await;
    assert_eq!(coming.len(), 1);
    assert_eq!(coming[0].who.as_deref(), Some("helper"));
    assert_eq!(coming[0].due, 121_000);
    run_engine(&store, 121_000).await;
    assert_eq!(started(&store).await, [(2, "helper".to_string())]);
    assert!(upcoming(&store, 2).await.is_empty());
}

#[tokio::test]
async fn a_card_without_a_team_waits_and_says_so_until_it_gets_one() {
    let (_dir, store) = teams(0).await;
    move_to(&store, 2, "unstarted").await;
    run_engine(&store, 100).await;
    assert!(started(&store).await.is_empty());
    let coming = upcoming(&store, 2).await;
    assert_eq!(coming.len(), 1);
    assert_eq!(coming[0].who, None);

    give(&store, 2, SCOUT).await;
    run_engine(&store, 200).await;
    assert_eq!(started(&store).await, [(2, "scout".to_string())]);
    assert!(upcoming(&store, 2).await.is_empty());
}

#[tokio::test]
async fn a_waiting_card_that_moves_on_starts_nothing() {
    let (_dir, store) = teams(0).await;
    move_to(&store, 2, "unstarted").await;
    run_engine(&store, 100).await;
    move_to(&store, 2, "backlog").await;
    run_engine(&store, 200).await;
    assert_eq!(state(&store).await.0, "skipped_stale");
    give(&store, 2, SCOUT).await;
    run_engine(&store, 300).await;
    assert!(started(&store).await.is_empty());
}

#[tokio::test]
async fn a_team_already_at_work_is_not_started_again() {
    let (_dir, store) = teams(0).await;
    give(&store, 2, HELPER).await;
    move_to(&store, 2, "unstarted").await;
    run_engine(&store, 100).await;
    move_to(&store, 2, "backlog").await;
    move_to(&store, 2, "unstarted").await;
    run_engine(&store, 200).await;
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM workflow_firing WHERE state = 'fired'"
        )
        .await,
        2
    );
}

#[tokio::test]
async fn a_human_teams_card_starts_nothing_and_says_so() {
    let (_dir, store) = teams(0).await;
    let crew = store
        .write(|tx| {
            let new = crate::teams::NewHumanTeam {
                name: "crew".into(),
                members: vec![1],
                ..Default::default()
            };
            Ok(crate::teams::create_human(tx, 25, &owner(), new)?.user_id)
        })
        .await
        .unwrap();
    give(&store, 2, crew).await;
    move_to(&store, 2, "unstarted").await;
    run_engine(&store, 100).await;
    assert!(started(&store).await.is_empty());
    let (state, reason) = state(&store).await;
    assert_eq!(state, "refused");
    assert!(reason.contains("human team crew"), "{reason}");
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM comment WHERE body LIKE '%human team crew%'"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a_run_that_is_still_starting_can_call_another_team() {
    let (_dir, store) = teams(0).await;
    give(&store, 2, HELPER).await;
    move_to(&store, 2, "unstarted").await;
    run_engine(&store, 100).await;
    let called = store
        .write(|tx| {
            let status: String = tx.query_row("SELECT status FROM run", [], |r| r.get(0))?;
            assert_eq!(status, "starting");
            let helper = Principal {
                user_id: HELPER,
                role: Role::Agent,
                scope: Scope::Write,
            };
            let new = NewComment {
                body: "@scout your turn".into(),
                parent: None,
            };
            crate::comments::add_comment(tx, 101, &helper, "TRK", 2, new)?;
            Ok(tx.query_row(
                "SELECT COUNT(*) FROM event WHERE kind = 'mention.created'
                 AND json_extract(payload_json, '$.starts_nothing') IS NULL",
                [],
                |r| r.get::<_, i64>(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(called, 1);
}
