//! Run outcomes: the migration's classification of old runs, the first end
//! winning, the notifications and the rule condition on the outcome.

use rusqlite::Connection;
use serde_json::json;

use crate::migrations::MIGRATIONS;
use crate::outcome::{Refused, RunOutcome};
use crate::runs::{Outcome, RunStatus, get_run};
use crate::tests_0019::{finish, started, world};
use crate::{OpenOptions, Store, notifications};

#[tokio::test]
async fn runs_from_before_the_migration_are_classified_from_what_they_stored() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..39]).unwrap();
    old.close().await;
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO user (id, name, kind, role) VALUES (1, 'Owner', 'human', 'owner'),
             (2, 'bot', 'agent', 'agent');
         INSERT INTO project (id, key, name, created, next_issue_number) VALUES (1, 'AA', 'First', 10, 2);
         INSERT INTO \"column\" (id, project_id, name, state_type, position)
             VALUES (1, 1, 'Todo', 'unstarted', 0);
         INSERT INTO issue_type (id, project_id, name) VALUES (1, 1, 'Task');
         INSERT INTO issue (id, project_id, number, type_id, column_id, title, position, created, updated)
             VALUES (1, 1, 1, 1, 1, 'one', 1.0, 1, 1);
         INSERT INTO agent (id, user_id, command, created, updated) VALUES (1, 2, 'agent', 1, 1);
         INSERT INTO run (id, agent_id, issue_id, project_id, reason, status, boot_id, message,
                          created, finished, limit_hit, budget_stop)
         VALUES (1, 1, 1, 1, 'manual', 'succeeded', 'b', '', 1, 2, 0, NULL),
                (2, 1, 1, 1, 'manual', 'failed', 'b', '', 1, 2, 0, NULL),
                (3, 1, 1, 1, 'manual', 'interrupted', 'b', '', 1, 2, 0, NULL),
                (4, 1, 1, 1, 'manual', 'canceled', 'b', '', 1, 2, 0, NULL),
                (5, 1, 1, 1, 'manual', 'canceled', 'b', '', 1, 2, 1, NULL),
                (6, 1, 1, 1, 'manual', 'canceled', 'b', '', 1, 2, 0, 'cost');",
    )
    .unwrap();
    drop(raw);

    let store = Store::open(&path).unwrap();
    store.close().await;
    let raw = Connection::open(&path).unwrap();
    let mut stmt = raw.prepare("SELECT outcome FROM run ORDER BY id").unwrap();
    let found: Vec<String> = stmt
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        found,
        [
            "success",
            "failed",
            "interrupted",
            "canceled",
            "limit_reached",
            "stopped_by_budget"
        ]
    );
}

#[tokio::test]
async fn notifications_survive_the_later_rebuilds_of_their_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..41]).unwrap();
    old.close().await;
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO user (id, name, kind, role) VALUES (1, 'Owner', 'human', 'owner'),
             (2, 'bot', 'agent', 'agent');
         INSERT INTO project (id, key, name, created, next_issue_number) VALUES (1, 'AA', 'First', 10, 2);
         INSERT INTO \"column\" (id, project_id, name, state_type, position)
             VALUES (1, 1, 'Todo', 'unstarted', 0);
         INSERT INTO issue_type (id, project_id, name) VALUES (1, 1, 'Task');
         INSERT INTO issue (id, project_id, number, type_id, column_id, title, position, created, updated)
             VALUES (1, 1, 1, 1, 1, 'one', 1.0, 1, 1);
         INSERT INTO agent (id, user_id, command, created, updated) VALUES (1, 2, 'agent', 1, 1);
         INSERT INTO run (id, agent_id, issue_id, project_id, reason, status, boot_id, message,
                          created, finished)
             VALUES (1, 1, 1, 1, 'manual', 'succeeded', 'b', '', 1, 2),
                    (2, 1, 1, 1, 'manual', 'failed', 'b', '', 1, 2);
         INSERT INTO notification (id, user_id, run_id, kind, created, read_at)
             VALUES (4, 1, 1, 'needs_person', 11, 12), (9, 1, 2, 'limit_reached', 13, NULL);",
    )
    .unwrap();
    drop(raw);

    let store = Store::open(&path).unwrap();
    let listed = store.read(|c| notifications::list(c, 1)).await.unwrap();
    let kept: Vec<_> = listed
        .iter()
        .map(|n| (n.id, n.kind.as_str(), n.run_id, n.created, n.read_at))
        .collect();
    assert_eq!(
        kept,
        [
            (9, "limit_reached", Some(2), 13, None),
            (4, "needs_person", Some(1), 11, Some(12))
        ]
    );
    store.close().await;
}

#[tokio::test]
async fn the_first_end_wins_and_notifies_once() {
    let (dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    let mut asks = Outcome::new(RunStatus::Succeeded);
    asks.question = Some(format!("{} aur_{}", "q".repeat(400), "a".repeat(64)));
    asks.refused = vec![
        Refused {
            tool: "Bash".into(),
            target: "curl".into(),
        };
        30
    ];
    assert!(finish(&store, run, 20, asks.clone()).await);
    assert!(!finish(&store, run, 30, asks).await);
    assert!(!finish(&store, run, 40, Outcome::new(RunStatus::Failed)).await);

    let got = store.read(move |c| get_run(c, run)).await.unwrap().run;
    assert_eq!(got.outcome, Some(RunOutcome::NeedsPerson));
    let detail = got.outcome_detail.unwrap();
    assert!(detail["question"].as_str().unwrap().chars().count() <= 303);
    assert_eq!(detail["refused"].as_array().unwrap().len(), 20);
    let (rows, events): (i64, i64) = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT (SELECT COUNT(*) FROM notification),
                        (SELECT COUNT(*) FROM event WHERE kind = 'run.finished')",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(events, 1);
    let people: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM user WHERE role IN ('owner', 'member') AND disabled = 0",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(rows, people);
    // Marking as read stops at the id the person saw.
    let marked = store
        .write(|tx| notifications::mark_read(tx, 50, 1, 0))
        .await
        .unwrap();
    assert_eq!(marked, 0);
    store.close().await;
    let report = crate::invariants::check_file(&dir.path().join("test.db")).unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
}

#[test]
fn rules_compare_outcome_names_and_still_accept_the_old_word() {
    for value in [json!("succeeded"), json!("needs_person")] {
        let condition = json!({"field": "run_outcome", "op": "eq", "value": value});
        crate::automations::check_condition(&condition).unwrap();
    }
}
