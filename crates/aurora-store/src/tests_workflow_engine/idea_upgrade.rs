//! Moving ideas into initiatives finishes nothing: rules and workflows which
//! act on a completed initiative stay quiet about old ideas, and still act once
//! on one finished afterwards.

use super::*;
use crate::automations;
use crate::events::{self, Start};
use crate::initiatives::{self, InitiativePatch, InitiativeStatus};
use crate::tests_idea_conversion::{BEFORE, DROP_NO_CYCLES, NO_CYCLES, old_database};

const COMPLETED: &str = "SELECT COUNT(*) FROM event WHERE kind = 'initiative.completed'";
const CARDS: &str = "SELECT COUNT(*) FROM issue";

/// The database of [`old_database`], which has a done idea, as a server left it
/// after `add`: an agent, and the engine's cursor at the newest event.
async fn served(
    add: impl FnOnce(&Transaction<'_>) -> Result<(), StoreError> + Send + 'static,
) -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    old_database(&path).await;
    let store = Store::open_at_version(&path, BEFORE).unwrap();
    store
        .write(|tx| {
            // As in `old_database`: this schema cannot say which are ideas.
            tx.execute_batch("CREATE VIEW idea_record AS SELECT 0 AS id, 0 AS initiative_id")?;
            tx.execute_batch(NO_CYCLES)?;
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                     (1, 'owner', 'human', 'owner'),
                     (3, 'bot', 'agent', 'agent');",
            )?;
            crate::agents::create_agent(
                tx,
                20,
                &owner(),
                crate::agents::NewAgent {
                    user_id: Some(3),
                    command: "agent".into(),
                    projects: vec!["TRK".into()],
                    ..Default::default()
                },
            )?;
            add(tx)?;
            engine::register_consumer(tx, 23)?;
            tx.execute_batch("DROP VIEW idea_record")?;
            tx.execute_batch(DROP_NO_CYCLES)?;
            Ok(())
        })
        .await
        .unwrap();
    store.close().await;
    let store = Store::open(&path).unwrap();
    (dir, store)
}

fn todo(tx: &Transaction<'_>) -> Result<i64, StoreError> {
    Ok(tx.query_row(
        "SELECT id FROM \"column\" WHERE name = 'Todo' ORDER BY id LIMIT 1",
        [],
        |r| r.get(0),
    )?)
}

async fn finish(store: &Store, name: &'static str, now: i64) {
    store
        .write(move |tx| {
            let id: i64 =
                tx.query_row("SELECT id FROM initiative WHERE name = ?1", [name], |r| {
                    r.get(0)
                })?;
            let patch = InitiativePatch {
                status: Some(InitiativeStatus::Completed),
                ..Default::default()
            };
            initiatives::update_initiative(tx, now, &owner(), "TRK", id, patch)?;
            Ok(())
        })
        .await
        .unwrap();
}

/// Nothing from the upgrade; then one report, and what follows from it, for
/// the initiative finished afterwards.
async fn assert_quiet_then_once(store: &Store, runs_after: i64) {
    let cards = number(store, CARDS).await;
    run_engine(store, 100).await;
    assert_eq!(number(store, COMPLETED).await, 0);
    assert_eq!(number(store, CARDS).await, cards);
    assert_eq!(number(store, FIRINGS).await, 0);
    assert_eq!(number(store, RUNS).await, 0);

    // The done idea's initiative is completed already; touching it says nothing.
    finish(store, "done", 110).await;
    run_engine(store, 120).await;
    assert_eq!(number(store, COMPLETED).await, 0);

    finish(store, "Same", 130).await;
    run_engine(store, 140).await;
    run_engine(store, 150).await;
    assert_eq!(number(store, COMPLETED).await, 1);
    assert_eq!(number(store, CARDS).await, cards + 1);
    assert_eq!(number(store, RUNS).await, runs_after);
}

#[tokio::test]
async fn a_rule_stays_quiet_about_ideas_done_before_the_upgrade() {
    let (_dir, store) = served(|tx| {
        events::register_consumer(tx, 21, automations::CONSUMER, Start::Latest)?;
        old_rule(
            tx,
            json!({"name": "after", "trigger": "initiative.completed",
                   "actions": [{"kind": "create_card", "title": "Test it",
                                "column_id": todo(tx)?}]}),
        )?;
        Ok(())
    })
    .await;
    assert_quiet_then_once(&store, 0).await;
}

#[tokio::test]
async fn a_workflow_stays_quiet_about_ideas_done_before_the_upgrade() {
    let (_dir, store) = served(|tx| {
        let definition = json!({
            "name": "after",
            "budget": {"max_runs_per_day": 5},
            "nodes": [{"key": "build", "role": "Builder", "agent": "bot"}],
            "links": [{"key": "next", "on": "initiative.completed", "settle_seconds": 0,
                       "action": {"kind": "create_card", "title": "Test it",
                                  "column_id": todo(tx)?},
                       "to": "build"}]
        });
        workflows::create_workflow(tx, 21, &owner(), "TRK", Draft { definition })?;
        workflows::set_enabled(tx, 22, &owner(), "TRK", "after", true)?;
        Ok(())
    })
    .await;
    assert_quiet_then_once(&store, 1).await;
}
