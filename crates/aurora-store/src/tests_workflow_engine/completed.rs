//! Links on `initiative.completed`: the event has no card, so a firing is about
//! the initiative, and everything that reads firings copes with that.

use super::*;
use crate::initiatives::{self, InitiativeStatus, NewInitiative};
use crate::workflows::PauseRequest;

async fn todo_column(store: &Store) -> i64 {
    store
        .read(|c| {
            Ok(
                c.query_row("SELECT id FROM \"column\" WHERE name = 'Todo'", [], |r| {
                    r.get(0)
                })?,
            )
        })
        .await
        .unwrap()
}

fn definition(column: i64) -> serde_json::Value {
    json!({
        "name": "after",
        "budget": {"max_runs_per_day": 5},
        "nodes": [{"key": "build", "role": "Builder", "agent": "bot"}],
        "links": [{"key": "next", "on": "initiative.completed", "settle_seconds": 0,
                   "action": {"kind": "create_card", "title": "Test it", "column_id": column},
                   "to": "build"}]
    })
}

/// The `world` plus a second, enabled workflow with a link on a completed
/// initiative that waits so long that nothing acts on its firings.
async fn with_link() -> (tempfile::TempDir, Store) {
    with_link_edited(|def| def["links"][0]["settle_seconds"] = json!(86_400)).await
}

/// [`with_link`] with the link acting at once, after `edit` of its definition.
async fn with_link_edited(edit: impl FnOnce(&mut serde_json::Value)) -> (tempfile::TempDir, Store) {
    let (dir, store) = world(0).await;
    let column = todo_column(&store).await;
    let mut definition = definition(column);
    edit(&mut definition);
    store
        .write(move |tx| {
            workflows::create_workflow(tx, 20, &owner(), "TRK", Draft { definition })?;
            workflows::set_enabled(tx, 21, &owner(), "TRK", "after", true)?;
            Ok(())
        })
        .await
        .unwrap();
    (dir, store)
}

async fn complete(store: &Store, name: &'static str, now: i64) -> i64 {
    store
        .write(move |tx| {
            Ok(initiatives::create_initiative(
                tx,
                now,
                &owner(),
                "TRK",
                NewInitiative {
                    name: name.into(),
                    description: None,
                    status: Some(InitiativeStatus::Completed),
                    target_date: None,
                },
            )?
            .initiative
            .id)
        })
        .await
        .unwrap()
}

async fn rejected(definition: serde_json::Value) -> String {
    let (_dir, store) = world(0).await;
    let err = store
        .write(move |tx| {
            workflows::create_workflow(tx, 30, &owner(), "TRK", Draft { definition }).map(|_| ())
        })
        .await
        .unwrap_err();
    err.to_string()
}

#[tokio::test]
async fn links_that_cannot_work_are_refused_when_saved() {
    let column = {
        let (_dir, store) = world(0).await;
        todo_column(&store).await
    };
    let with = |link: serde_json::Value| {
        let mut def = definition(column);
        for (key, value) in link.as_object().unwrap() {
            if value.is_null() {
                def["links"][0].as_object_mut().unwrap().remove(key);
            } else {
                def["links"][0][key] = value.clone();
            }
        }
        def
    };

    let why = rejected(with(json!({"from": "build"}))).await;
    assert!(
        why.contains("links[0].from") && why.contains("no `from`"),
        "{why}"
    );
    let why = rejected(with(json!({"action": {"kind": "start_node"}}))).await;
    assert!(
        why.contains("links[0].action") && why.contains("create_card"),
        "{why}"
    );
    let why = rejected(with(json!({"action": {"kind": "comment", "text": "hi"}}))).await;
    assert!(why.contains("create_card"), "{why}");
    let why = rejected(with(json!({"to": null}))).await;
    assert!(
        why.contains("links[0].to") && why.contains("needs a `to`"),
        "{why}"
    );
    for field in ["column_id", "title", "labels", "state_type", "assignee_id"] {
        let condition = json!({"all": [{"field": field, "op": "eq", "value": 1}]});
        let why = rejected(with(json!({ "condition": condition }))).await;
        assert!(
            why.contains("links[0].condition") && why.contains(field),
            "{field}: {why}"
        );
    }

    // What the event does have may be compared, and the plain link is saved.
    let (_dir, store) = world(0).await;
    let mut ok = definition(column);
    ok["links"][0]["condition"] = json!({"field": "payload.title", "op": "contains", "value": "a"});
    store
        .write(move |tx| {
            workflows::create_workflow(tx, 30, &owner(), "TRK", Draft { definition: ok })
                .map(|_| ())
        })
        .await
        .unwrap();
}

/// (initiative, card, state) of every firing of the workflow `after`.
async fn firings_of_after(store: &Store) -> Vec<(Option<i64>, Option<i64>, String)> {
    store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT initiative_id, issue_id, state FROM workflow_firing
                 WHERE workflow_name = 'after' ORDER BY id",
            )?;
            Ok(stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect::<Result<_, _>>()?)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_completed_initiative_records_one_pending_firing() {
    let (_dir, store) = with_link().await;
    let initiative = complete(&store, "Alpha", 100).await;
    run_engine(&store, 200).await;
    let expected = vec![(Some(initiative), None, "pending".to_string())];
    assert_eq!(firings_of_after(&store).await, expected);

    // The whole log again, and a later pass: still the one firing, and
    // nothing acts on it.
    store
        .write(|tx| {
            tx.execute(
                "UPDATE consumer_cursor SET last_event_id = 0 WHERE name = ?1",
                [engine::CONSUMER],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    run_engine(&store, 50_000_000).await;
    assert_eq!(firings_of_after(&store).await, expected);
    assert_eq!(number(&store, RUNS).await, 0);
    // A card firing is not affected: the workflow `build` saw no card event.
    assert_eq!(number(&store, FIRINGS).await, 1);

    // Another completion is another firing.
    let second = complete(&store, "Beta", 300).await;
    run_engine(&store, 400).await;
    assert_eq!(
        firings_of_after(&store)
            .await
            .iter()
            .map(|f| f.0)
            .collect::<Vec<_>>(),
        [Some(initiative), Some(second)]
    );
}

#[tokio::test]
async fn a_disabled_link_and_older_events_record_nothing() {
    let (_dir, store) = with_link().await;
    let before = complete(&store, "Before", 100).await;
    store
        .write(|tx| workflows::set_enabled(tx, 150, &owner(), "TRK", "after", false))
        .await
        .unwrap();
    run_engine(&store, 200).await;
    assert!(firings_of_after(&store).await.is_empty());
    // Turned on again, the log up to now is not replayed to it.
    store
        .write(|tx| workflows::set_enabled(tx, 250, &owner(), "TRK", "after", true))
        .await
        .unwrap();
    run_engine(&store, 300).await;
    assert!(firings_of_after(&store).await.is_empty(), "{before}");
}

#[tokio::test]
async fn a_paused_workflow_holds_the_firing() {
    let (_dir, store) = with_link().await;
    store
        .write(|tx| {
            workflows::pause(
                tx,
                50,
                &owner(),
                "TRK",
                "after",
                PauseRequest {
                    reason: "later".into(),
                    stop_runs: false,
                },
            )
            .map(|_| ())
        })
        .await
        .unwrap();
    let initiative = complete(&store, "Alpha", 100).await;
    run_engine(&store, 200).await;
    run_engine(&store, 100_000_000).await;
    assert_eq!(
        firings_of_after(&store).await,
        [(Some(initiative), None, "pending".to_string())]
    );

    // Resuming lists what was held, by the initiative's name.
    let resumed = store
        .write(|tx| workflows::resume(tx, 500, &owner(), "TRK", "after"))
        .await
        .unwrap();
    assert_eq!(resumed.held.len(), 1);
    assert_eq!(resumed.held[0].firing.issue, "initiative Alpha");
}

#[tokio::test]
async fn readers_cope_with_a_firing_that_has_no_card() {
    let (_dir, store) = with_link().await;
    let initiative = complete(&store, "Alpha", 100).await;
    run_engine(&store, 200).await;
    let firing: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM workflow_firing WHERE workflow_name = 'after'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();

    // The activity names the initiative; the card's own lists do not have it.
    let activity = store
        .read(|c| engine::activity(c, &owner(), "TRK", "after", None, None))
        .await
        .unwrap();
    assert_eq!(activity.len(), 1);
    assert_eq!(activity[0].firing.issue, "initiative Alpha");
    assert_eq!(activity[0].firing.state, "pending");
    assert!(
        activity[0]
            .firing
            .action
            .starts_with("create the card \"Test it\"")
    );
    let on_card = store
        .read(|c| {
            Ok((
                engine::waiting(c, "TRK", 1)?,
                engine::limit_markers(c, "TRK", 1)?,
                engine::marked_cards(c, "TRK")?,
                crate::why_blocked::for_issue(c, "TRK", 1)?,
            ))
        })
        .await
        .unwrap();
    assert!(on_card.0.is_empty() && on_card.1.is_empty() && on_card.2.is_empty());

    // Waiting for a person with an open marker: the worst case for a reader.
    store
        .write(move |tx| {
            tx.execute(
                "UPDATE workflow_firing SET state = 'waiting', marker = 'open' WHERE id = ?1",
                [firing],
            )?;
            crate::notifications::add_for_firing(tx, 300, firing, "confirmation")?;
            Ok(())
        })
        .await
        .unwrap();
    let seen = store
        .read(|c| {
            Ok((
                crate::inbox::items(c, 400, None, Some(1))?,
                crate::inbox::count(c, 400, Some(1))?,
                crate::notifications::list(c, 1)?,
                engine::activity(c, &owner(), "TRK", "after", None, None)?,
            ))
        })
        .await
        .unwrap();
    assert!(seen.0.is_empty(), "the inbox lists cards: {:?}", seen.0);
    assert_eq!(seen.1, 0);
    assert_eq!(seen.2.len(), 1);
    assert_eq!(seen.2[0].issue, "");
    assert!(
        seen.2[0]
            .reason
            .as_deref()
            .unwrap_or("")
            .contains("waiting")
    );
    assert_eq!(seen.3[0].firing.state, "waiting");

    // The answers and the gate's override are recorded on the initiative.
    let dismissed = store
        .write(move |tx| engine::dismiss(tx, 500, &owner(), "TRK", firing))
        .await
        .unwrap();
    assert_eq!(dismissed.id, firing);
    let rejected = store
        .write(move |tx| engine::reject(tx, 600, &owner(), "TRK", firing))
        .await
        .unwrap();
    assert_eq!(rejected.state, "rejected");
    let (overridden, answered): (i64, i64) = store
        .read(move |c| {
            let on = |kind: &str| -> Result<i64, StoreError> {
                Ok(
                    c.query_row("SELECT COUNT(*) FROM event WHERE kind = ?1", [kind], |r| {
                        r.get(0)
                    })?,
                )
            };
            let on_initiative: i64 = c.query_row(
                "SELECT COUNT(*) FROM event WHERE kind = 'gate.overridden'
                 AND entity_kind = 'initiative' AND entity_id = ?1",
                [initiative],
                |r| r.get(0),
            )?;
            assert_eq!(on("workflow.rejected")?, 1);
            Ok((on_initiative, on("workflow.dismissed")?))
        })
        .await
        .unwrap();
    assert_eq!((overridden, answered), (1, 1));
}

#[tokio::test]
async fn the_rebuilt_table_keeps_what_points_at_it() {
    let (_dir, store) = world(0).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    // Rows written before and after the rebuild reference the same table.
    let refs: Vec<String> = store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT m.name FROM sqlite_master m, pragma_foreign_key_list(m.name) f
                 WHERE m.type = 'table' AND f.\"table\" = 'workflow_firing' ORDER BY m.name",
            )?;
            Ok(stmt
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?)
        })
        .await
        .unwrap();
    assert!(refs.contains(&"notification".to_string()), "{refs:?}");
    assert!(
        refs.contains(&"workflow_firing_event".to_string()),
        "{refs:?}"
    );
    let check: i64 = store
        .read(|c| {
            Ok(
                c.query_row("SELECT COUNT(*) FROM pragma_foreign_key_check", [], |r| {
                    r.get(0)
                })?,
            )
        })
        .await
        .unwrap();
    assert_eq!(check, 0);
}

#[tokio::test]
async fn rebuilding_the_table_keeps_the_rows_that_point_at_it() {
    use crate::OpenOptions;
    use crate::migrations::MIGRATIONS;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let before =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..86]).unwrap();
    assert_eq!(before.schema_version(), 86);
    before
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner');
                 INSERT INTO project (id, key, name, created, next_issue_number)
                     VALUES (1, 'TRK', 'Tracker', 1, 3);
                 INSERT INTO \"column\" (id, project_id, name, state_type, position)
                     VALUES (1, 1, 'Todo', 'unstarted', 0);
                 INSERT INTO issue_type (id, project_id, name) VALUES (1, 1, 'Task');
                 INSERT INTO issue (id, project_id, number, type_id, column_id, title, position, created,
                                    updated)
                     VALUES (1, 1, 1, 1, 1, 'one', 1.0, 1, 1), (2, 1, 2, 1, 1, 'two', 2.0, 1, 1);
                 INSERT INTO workflow_firing (id, workflow_id, workflow_name, workflow_version,
                     link_key, project_id, issue_id, first_event_id, latest_event_id, created,
                     due, column_id, body_json, state)
                 VALUES (7, 1, 'w', 1, 'a', 1, 1, 1, 1, 1, 1, 1, '{}', 'waiting'),
                        (9, 1, 'w', 1, 'b', 1, 2, 2, 2, 2, 2, 1, '{}', 'pending');
                 DELETE FROM workflow_firing WHERE id = 9;
                 INSERT INTO workflow_firing_event (workflow_id, link_key, event_id, firing_id)
                     VALUES (1, 'a', 1, 7);
                 INSERT INTO workflow_batch_item (firing_id, workflow_id, node, added)
                     VALUES (7, 1, 'n', 1);
                 INSERT INTO notification (user_id, firing_id, kind, created)
                     VALUES (1, 7, 'confirmation', 1);",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    before.close().await;

    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    let kept = store
        .write(|tx| {
            let count =
                |sql: &str| -> Result<i64, StoreError> { Ok(tx.query_row(sql, [], |r| r.get(0))?) };
            let kept = [
                count("SELECT COUNT(*) FROM workflow_firing WHERE id = 7 AND issue_id = 1")?,
                count("SELECT COUNT(*) FROM workflow_firing_event WHERE firing_id = 7")?,
                count("SELECT COUNT(*) FROM workflow_batch_item WHERE firing_id = 7")?,
                count("SELECT COUNT(*) FROM notification WHERE firing_id = 7")?,
            ];
            // The children still point at the table by its name, and a firing
            // takes the next id after the highest ever used.
            tx.execute(
                "INSERT INTO workflow_firing (workflow_id, workflow_name, workflow_version,
                     link_key, project_id, initiative_id, first_event_id, latest_event_id,
                     created, due, body_json, state)
                 VALUES (1, 'w', 1, 'c', 1, NULL, 3, 3, 3, 3, '{}', 'pending')",
                [],
            )
            .expect_err("a firing needs a card or an initiative");
            tx.execute(
                "INSERT INTO workflow_firing (workflow_id, workflow_name, workflow_version,
                     link_key, project_id, issue_id, first_event_id, latest_event_id,
                     created, due, body_json, state)
                 VALUES (1, 'w', 1, 'c', 1, 2, 3, 3, 3, 3, '{}', 'pending')",
                [],
            )?;
            let next = count("SELECT MAX(id) FROM workflow_firing")?;
            tx.execute("DELETE FROM workflow_firing WHERE id = 7", [])?;
            let after = [
                count("SELECT COUNT(*) FROM workflow_firing_event WHERE firing_id = 7")?,
                count("SELECT COUNT(*) FROM workflow_batch_item WHERE firing_id = 7")?,
                count("SELECT COUNT(*) FROM notification WHERE firing_id = 7")?,
            ];
            Ok((kept, next, after))
        })
        .await
        .unwrap();
    assert_eq!(kept.0, [1, 1, 1, 1]);
    assert_eq!(kept.1, 10, "the sequence kept the deleted row 9");
    assert_eq!(kept.2, [0, 0, 0], "deleting a firing still cascades");
}

const AFTER_FIRED: &str = "SELECT COUNT(*) FROM workflow_firing
    WHERE workflow_name = 'after' AND state = 'fired'";

/// Ends the runs on the card `number` (a person closing a card with a run in
/// flight pauses the workflow), then moves it to the first completed column.
async fn finish(store: &Store, number: i64, at: i64) {
    store
        .write(move |tx| {
            tx.execute(
                "UPDATE run SET status = 'succeeded', finished = ?2 - 1
                 WHERE status IN ('queued', 'starting', 'running')
                   AND issue_id = (SELECT id FROM issue WHERE number = ?1)",
                [number, at],
            )?;
            let to: i64 = tx.query_row(
                "SELECT id FROM \"column\" WHERE state_type = 'completed' ORDER BY position LIMIT 1",
                [],
                |r| r.get(0),
            )?;
            let target = crate::issues::MoveTarget {
                column_id: to,
                ..crate::issues::MoveTarget::default()
            };
            crate::issues::move_issue(tx, at, &owner(), "TRK", number, target)?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn the_link_makes_the_card_and_starts_the_node_once() {
    let (_dir, store) = with_link_edited(|_| {}).await;
    let initiative = complete(&store, "Alpha", 100).await;
    run_engine(&store, 200).await;
    assert_eq!(number(&store, AFTER_FIRED).await, 1);
    assert_eq!(number(&store, RUNS).await, 1);
    let made: (String, Option<i64>, String, i64) = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT i.title, i.initiative_id, i.workflow_node, r.issue_id = i.id
                 FROM issue i JOIN run r ON r.issue_id = i.id WHERE i.title = 'Test it'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(
        made,
        ("Test it".into(), Some(initiative), "build".into(), 1)
    );
    // The card's creation is on the firing's chain, and the firing says what it made.
    let on_chain = "SELECT COUNT(*) FROM workflow_firing_event w
        JOIN event e ON e.id = w.event_id
        WHERE w.workflow_id = 0 AND w.link_key = '' AND e.kind = 'issue.created'";
    assert_eq!(number(&store, on_chain).await, 1);
    let made_issue = "SELECT COUNT(*) FROM workflow_firing
        WHERE workflow_name = 'after' AND json_extract(body_json, '$.created_issue') IS NOT NULL";
    assert_eq!(number(&store, made_issue).await, 1);

    // The whole log again: still one card and one run.
    store
        .write(|tx| {
            tx.execute(
                "UPDATE consumer_cursor SET last_event_id = 0 WHERE name = ?1",
                [engine::CONSUMER],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    run_engine(&store, 300).await;
    assert_eq!(number(&store, AFTER_FIRED).await, 1);
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(
        number(&store, "SELECT COUNT(*) FROM issue WHERE title = 'Test it'").await,
        1
    );
}

#[tokio::test]
async fn the_round_limit_stops_a_complete_reopen_complete_loop() {
    let (_dir, store) = with_link_edited(|def| def["links"][0]["round_limit"] = json!(2)).await;
    // Complete through its cards, so that a card added reopens it.
    store
        .write(|tx| {
            let initiative = initiatives::create_initiative(
                tx,
                100,
                &owner(),
                "TRK",
                NewInitiative {
                    name: "Alpha".into(),
                    description: None,
                    status: None,
                    target_date: None,
                },
            )?
            .initiative
            .id;
            issues::create_issue(
                tx,
                101,
                "TRK",
                NewIssue {
                    title: "first".into(),
                    initiative: Some(initiative),
                    ..NewIssue::default()
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
    finish(&store, 2, 150).await;
    run_engine(&store, 200).await;
    assert_eq!(number(&store, AFTER_FIRED).await, 1);

    // The card the link made is the initiative's only one; finishing it
    // completes the initiative again, and that is caused by the link.
    let mut at = 300;
    for expected in [2, 2] {
        let card: i64 = store
            .read(|c| {
                Ok(c.query_row(
                    "SELECT MAX(number) FROM issue WHERE title = 'Test it'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        finish(&store, card, at).await;
        run_engine(&store, at + 1).await;
        assert_eq!(number(&store, AFTER_FIRED).await, expected);
        at += 100;
    }
    let stopped = "SELECT COUNT(*) FROM workflow_firing
        WHERE workflow_name = 'after' AND state = 'stopped_limit'";
    assert_eq!(number(&store, stopped).await, 1);
    assert_eq!(
        number(&store, "SELECT COUNT(*) FROM issue WHERE title = 'Test it'").await,
        2
    );
    assert_eq!(number(&store, RUNS).await, 2);
}

#[tokio::test]
async fn a_paused_workflow_makes_no_card_until_resumed() {
    let (_dir, store) = with_link_edited(|_| {}).await;
    store
        .write(|tx| {
            workflows::pause(
                tx,
                50,
                &owner(),
                "TRK",
                "after",
                PauseRequest {
                    reason: "later".into(),
                    stop_runs: false,
                },
            )
            .map(|_| ())
        })
        .await
        .unwrap();
    complete(&store, "Alpha", 100).await;
    run_engine(&store, 200).await;
    assert_eq!(number(&store, AFTER_FIRED).await, 0);
    assert_eq!(number(&store, RUNS).await, 0);
    assert_eq!(
        number(&store, "SELECT COUNT(*) FROM issue WHERE title = 'Test it'").await,
        0
    );
    store
        .write(|tx| workflows::resume(tx, 300, &owner(), "TRK", "after").map(|_| ()))
        .await
        .unwrap();
    run_engine(&store, 400).await;
    assert_eq!(number(&store, AFTER_FIRED).await, 1);
    assert_eq!(number(&store, RUNS).await, 1);
}

#[tokio::test]
async fn a_link_that_needs_confirmation_asks_before_making_the_card() {
    let (_dir, store) =
        with_link_edited(|def| def["links"][0]["requires_confirmation"] = json!(true)).await;
    complete(&store, "Alpha", 100).await;
    run_engine(&store, 200).await;
    let waiting = "SELECT COUNT(*) FROM workflow_firing
        WHERE workflow_name = 'after' AND state = 'waiting'";
    assert_eq!(number(&store, waiting).await, 1);
    assert_eq!(number(&store, RUNS).await, 0);
    assert_eq!(
        number(&store, "SELECT COUNT(*) FROM issue WHERE title = 'Test it'").await,
        0
    );
    let asked = "SELECT COUNT(*) FROM notification WHERE kind = 'confirmation'";
    let people = "SELECT COUNT(*) FROM user WHERE role IN ('owner', 'member')";
    assert_eq!(number(&store, asked).await, number(&store, people).await);

    let firing: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM workflow_firing WHERE workflow_name = 'after'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    store
        .write(move |tx| engine::confirm(tx, 300, &owner(), "TRK", firing))
        .await
        .unwrap();
    run_engine(&store, 400).await;
    assert_eq!(number(&store, AFTER_FIRED).await, 1);
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(
        number(&store, "SELECT COUNT(*) FROM issue WHERE title = 'Test it'").await,
        1
    );
}

/// Imports the shipped template for testing a finished initiative, with the
/// agent `bot` as its tester, turned on.
async fn with_batch_check() -> (tempfile::TempDir, Store) {
    let (dir, store) = world(0).await;
    store
        .write(|tx| {
            let request = crate::workflow_templates::Import {
                template: json!(crate::workflow_templates::BATCH_CHECK_NAME),
                roles: [(
                    "Tester".to_string(),
                    crate::workflow_templates::Binding::Agent("bot".into()),
                )]
                .into(),
                name: None,
                plan_document: None,
                update: None,
            };
            let made = crate::workflow_templates::import(tx, 20, &owner(), "TRK", request)?;
            assert!(!made.workflow.enabled, "offered, never turned on");
            workflows::set_enabled(
                tx,
                21,
                &owner(),
                "TRK",
                &made.workflow.definition.name,
                true,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    (dir, store)
}

#[tokio::test]
async fn the_batch_check_tests_a_finished_initiative_and_stops_at_its_round_limit() {
    let (_dir, store) = with_batch_check().await;
    store
        .write(|tx| {
            let initiative = initiatives::create_initiative(
                tx,
                100,
                &owner(),
                "TRK",
                NewInitiative {
                    name: "Alpha".into(),
                    description: None,
                    status: None,
                    target_date: None,
                },
            )?
            .initiative
            .id;
            issues::create_issue(
                tx,
                101,
                "TRK",
                NewIssue {
                    title: "last card".into(),
                    initiative: Some(initiative),
                    ..NewIssue::default()
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let fired = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'fired'";
    let stopped = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'stopped_limit'";
    let batch = "SELECT COUNT(*) FROM issue WHERE title = 'Batch check: Alpha'";

    // The last card finished: the check card is made in the initiative and
    // the tester is started on it.
    finish(&store, 2, 150).await;
    run_engine(&store, 1_000).await;
    run_engine(&store, 100_000).await;
    assert_eq!(number(&store, fired).await, 1);
    assert_eq!(number(&store, batch).await, 1);
    assert_eq!(number(&store, RUNS).await, 1);
    let card: (i64, i64) = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT i.number, r.issue_id = i.id FROM issue i JOIN run r ON r.issue_id = i.id
                 WHERE i.title = 'Batch check: Alpha' AND i.initiative_id IS NOT NULL",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(card.1, 1);

    // The fake tester files one failure card in the initiative; with the
    // check card and the failure finished, the initiative completes again.
    // That is a second round, and the third; the fourth is stopped.
    let mut at = 200_000;
    let mut check = card.0;
    for round in 2..=4 {
        store
            .write(move |tx| {
                let initiative: i64 =
                    tx.query_row("SELECT id FROM initiative WHERE name = 'Alpha'", [], |r| {
                        r.get(0)
                    })?;
                issues::create_issue(
                    tx,
                    at,
                    "TRK",
                    NewIssue {
                        title: format!("Failure {round}"),
                        initiative: Some(initiative),
                        ..NewIssue::default()
                    },
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let failure: i64 = store
            .read(|c| Ok(c.query_row("SELECT MAX(number) FROM issue", [], |r| r.get(0))?))
            .await
            .unwrap();
        finish(&store, check, at + 10).await;
        finish(&store, failure, at + 20).await;
        run_engine(&store, at + 1_000).await;
        run_engine(&store, at + 100_000).await;
        check = store
            .read(|c| {
                Ok(c.query_row(
                    "SELECT MAX(number) FROM issue WHERE title = 'Batch check: Alpha'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        at += 200_000;
    }
    assert_eq!(number(&store, fired).await, 3);
    assert_eq!(number(&store, stopped).await, 1);
    assert_eq!(number(&store, batch).await, 3);
    assert_eq!(number(&store, RUNS).await, 3);
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM issue WHERE title LIKE 'Failure %'"
        )
        .await,
        3
    );
}
