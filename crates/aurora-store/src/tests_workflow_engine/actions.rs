//! The actions that change the board: who does them, the rules they are under,
//! the loops they could make and the caps on created cards.

use serde_json::{Value, json};

use super::*;
use crate::completion::PolicyPatch;
use crate::workflow_engine::created_by;

/// The first column of a state type.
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

fn link(key: &str, on: &str, action: Value) -> Value {
    json!({"key": key, "on": on, "settle_seconds": 0, "round_limit": 50,
           "action": action, "to": "build"})
}

/// Lets the engine read past what exists, then replaces the links and caps of
/// the workflow of [`world`].
async fn define(store: &Store, links: Value, caps: Value) {
    run_engine(store, 10).await;
    store
        .write(move |tx| {
            let current = workflows::enabled_workflows(tx, "TRK")?.remove(0);
            let definition = json!({
                "name": "build",
                "budget": {"max_runs_per_day": 50},
                "caps": caps,
                "nodes": [{"key": "build", "role": "Builder", "agent": "bot"}],
                "links": links,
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
}

const FIRED: &str = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'fired'";
const REFUSED: &str = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'refused'";
const ALL_COMMENTS: &str = "SELECT COUNT(*) FROM comment";
const CREATED: &str = "SELECT COUNT(*) FROM issue WHERE workflow_node = 'build'";

async fn reasons(store: &Store) -> Vec<String> {
    store
        .read(|c| {
            let mut stmt =
                c.prepare("SELECT reason FROM workflow_firing WHERE state <> 'fired' ORDER BY id")?;
            let rows = stmt.query_map([], |r| r.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn each_board_action_is_done_by_the_nodes_agent() {
    for kind in ["comment", "create_card", "delegate", "move"] {
        let (_dir, store) = world(0).await;
        let started = column(&store, "started").await;
        let action = match kind {
            "comment" => json!({"kind": kind, "text": "noted"}),
            "create_card" => json!({"kind": kind, "title": "follow up", "column_id": started}),
            "move" => json!({"kind": kind, "column_id": started}),
            _ => json!({"kind": kind}),
        };
        define(
            &store,
            json!([link("act", "issue.updated", action)]),
            json!({}),
        )
        .await;
        retitle(&store, "two").await;
        run_engine(&store, 100).await;
        assert_eq!(state(&store).await.0, "fired", "{kind}");
        assert_eq!(number(&store, RUNS).await, 0, "{kind}");
        let done = match kind {
            "comment" => "SELECT COUNT(*) FROM comment WHERE author_id = 3 AND body = 'noted'",
            "create_card" => {
                "SELECT COUNT(*) FROM issue i JOIN event e
                   ON e.entity_id = i.id AND e.kind = 'issue.created' AND e.actor_id = 3
                 WHERE i.title = 'follow up' AND i.workflow_node = 'build'
                   AND i.workflow_id = (SELECT id FROM workflow)"
            }
            "delegate" => "SELECT COUNT(*) FROM issue WHERE number = 1 AND assignee_id = 3",
            _ => "SELECT COUNT(*) FROM event WHERE kind = 'issue.moved' AND actor_id = 3",
        };
        assert_eq!(number(&store, done).await, 1, "{kind}");
        if kind == "create_card" {
            let marks = store
                .read(|c| Ok((created_by(c, "TRK", 2)?, created_by(c, "TRK", 1)?)))
                .await
                .unwrap();
            assert_eq!(marks, (Some((Some("build".into()), "build".into())), None));
        }
    }
}

#[tokio::test]
async fn a_loop_through_created_cards_stops_at_its_round_limit() {
    let (_dir, store) = world(0).await;
    let backlog = column(&store, "backlog").await;
    let action = json!({"kind": "create_card", "title": "next", "column_id": backlog});
    let mut made = link("more", "issue.created", action);
    made["round_limit"] = json!(3);
    define(&store, json!([made]), json!({})).await;
    second_card(&store).await;
    run_engine(&store, 100).await;
    run_engine(&store, 200).await;
    assert_eq!(number(&store, CREATED).await, 3);
    assert_eq!(number(&store, STOPPED).await, 1);
    assert_eq!(number(&store, COMMENTS).await, 1);
}

#[tokio::test]
async fn a_loop_with_something_that_answers_a_move_stops() {
    let (_dir, store) = world(0).await;
    let backlog = column(&store, "backlog").await;
    let started = column(&store, "started").await;
    let action = json!({"kind": "move", "column_id": started});
    let mut forward = link("forward", "issue.moved", action);
    forward["round_limit"] = json!(2);
    define(&store, json!([forward]), json!({})).await;
    store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (4, 'rules', 'agent', 'agent')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    // Something that is not a person puts the card back every time.
    for round in 1..=5 {
        let to = if round == 1 {
            column(&store, "unstarted").await
        } else {
            backlog
        };
        store
            .write(move |tx| {
                let rules = Principal {
                    user_id: 4,
                    role: Role::Agent,
                    scope: Scope::Write,
                };
                let target = MoveTarget {
                    column_id: to,
                    ..MoveTarget::default()
                };
                crate::issues::move_issue(tx, round * 100, &rules, "TRK", 1, target)?;
                Ok(())
            })
            .await
            .unwrap();
        run_engine(&store, round * 100 + 1).await;
    }
    let by_engine = "SELECT COUNT(*) FROM event WHERE kind = 'issue.moved' AND actor_id = 3";
    assert_eq!(number(&store, by_engine).await, 2);
    assert!(number(&store, STOPPED).await >= 1);
    assert_eq!(number(&store, COMMENTS).await, 1);
}

#[tokio::test]
async fn a_loop_through_runs_that_a_delegation_started_stops() {
    let (_dir, store) = world(0).await;
    let mut hand = link("hand", "run.finished", json!({"kind": "delegate"}));
    hand["round_limit"] = json!(2);
    let first = link("first", "issue.updated", json!({"kind": "delegate"}));
    define(&store, json!([first, hand]), json!({})).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    for round in 1..=4 {
        // What the runner does with the assignment, then someone that is not a
        // person takes the agent off again so that the next one changes it.
        store
            .write(move |tx| {
                let assigned: i64 = tx.query_row(
                    "SELECT MAX(id) FROM event WHERE kind = 'issue.updated' AND actor_id = 3
                       AND id IN (SELECT event_id FROM workflow_firing_event
                                  WHERE workflow_id = 0)",
                    [],
                    |r| r.get(0),
                )?;
                tx.execute("UPDATE issue SET assignee_id = NULL", [])?;
                runs::create_run(
                    tx,
                    round * 100 + 1,
                    None,
                    runs::NewRun {
                        agent_id: tx.query_row("SELECT id FROM agent", [], |r| r.get(0))?,
                        project: "TRK".into(),
                        number: 1,
                        reason: runs::RunReason::Assigned,
                        trigger_event_id: Some(assigned),
                        message: Some("go".into()),
                        template_source: None,
                        template_id: None,
                        edited: false,
                        boot_id: "boot".into(),
                        failed: None,
                        worktree_root: None,
                        base_branch: None,
                        comment_id: None,
                        limits: None,
                    },
                )?;
                Ok(())
            })
            .await
            .unwrap();
        finish(&store, 1, round * 100 + 2).await;
        run_engine(&store, round * 100 + 3).await;
        if number(&store, STOPPED).await > 0 {
            break;
        }
    }
    let handed = "SELECT COUNT(*) FROM workflow_firing WHERE link_key = 'hand' AND state = 'fired'";
    assert_eq!(number(&store, handed).await, 2);
    assert_eq!(number(&store, STOPPED).await, 1);
}

#[tokio::test]
async fn two_workflows_cannot_feed_each_other_without_end() {
    let (_dir, store) = world(0).await;
    let comment = json!({"kind": "comment", "text": "and again"});
    let mut talk = link("talk", "comment.created", comment);
    talk["round_limit"] = json!(2);
    define(&store, json!([talk.clone()]), json!({})).await;
    store
        .write(move |tx| {
            let definition = json!({
                "name": "echo",
                "budget": {"max_runs_per_day": 5},
                "nodes": [{"key": "build", "role": "Builder", "agent": "bot"}],
                "links": [talk],
            });
            workflows::create_workflow(tx, 21, &owner(), "TRK", Draft { definition })?;
            workflows::set_enabled(tx, 22, &owner(), "TRK", "echo", true)?;
            Ok(())
        })
        .await
        .unwrap();
    agent_comments(&store, 30).await;
    run_engine(&store, 100).await;
    // Every order of the two links with each followed at most twice.
    assert_eq!(number(&store, FIRED).await, 2 + 4 + 6 + 6);
}

#[tokio::test]
async fn creation_caps_refuse_further_cards_and_comment_once() {
    // Per pass through the links.
    let (_dir, store) = world(0).await;
    let backlog = column(&store, "backlog").await;
    let action = json!({"kind": "create_card", "title": "next", "column_id": backlog});
    let made = link("more", "issue.created", action.clone());
    define(&store, json!([made]), json!({"cards_per_run": 2})).await;
    second_card(&store).await;
    run_engine(&store, 100).await;
    assert_eq!(number(&store, CREATED).await, 2);
    assert_eq!(
        reasons(&store).await,
        ["creation cap cards_per_run reached (2)"]
    );
    assert_eq!(number(&store, ALL_COMMENTS).await, 1);

    // Per day.
    let (_dir, store) = world(0).await;
    second_card(&store).await;
    let made = link("more", "issue.updated", action);
    define(&store, json!([made]), json!({"cards_per_day": 1})).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    for title in ["other", "again"] {
        retitle_second(&store, title).await;
        run_engine(&store, 200).await;
    }
    assert_eq!(number(&store, CREATED).await, 1);
    assert_eq!(number(&store, REFUSED).await, 2);
    assert_eq!(
        reasons(&store).await[0],
        "creation cap cards_per_day reached (1)"
    );
    assert_eq!(number(&store, ALL_COMMENTS).await, 1);
    retitle_second(&store, "tomorrow").await;
    run_engine(&store, 90_000_000).await;
    assert_eq!(number(&store, CREATED).await, 2);
}

#[tokio::test]
async fn a_move_the_completion_policy_refuses_is_recorded_with_one_comment() {
    for needs_person in [false, true] {
        let (_dir, store) = world(0).await;
        let done = column(&store, "completed").await;
        let action = json!({"kind": "move", "column_id": done});
        define(
            &store,
            json!([link("close", "issue.updated", action)]),
            json!({}),
        )
        .await;
        store
            .write(move |tx| {
                if needs_person {
                    crate::confirmation::set_required(tx, 25, &owner(), "TRK", 1, true)?;
                } else {
                    let patch = PolicyPatch {
                        require_check: Some(true),
                        check_command: Some(Some(vec!["check".into()])),
                        ..Default::default()
                    };
                    crate::completion::set_policy(tx, 25, &owner(), "TRK", patch)?;
                }
                Ok(())
            })
            .await
            .unwrap();
        retitle(&store, "two").await;
        run_engine(&store, 100).await;
        retitle(&store, "three").await;
        run_engine(&store, 200).await;
        assert_eq!(number(&store, REFUSED).await, 2, "{needs_person}");
        assert_eq!(number(&store, ALL_COMMENTS).await, 1, "{needs_person}");
        let moved = "SELECT COUNT(*) FROM event WHERE kind = 'issue.moved'";
        assert_eq!(number(&store, moved).await, 0);
        let ready = "SELECT COUNT(*) FROM issue_confirmation WHERE state = 'ready'";
        assert_eq!(number(&store, ready).await, i64::from(needs_person));
        let why = &reasons(&store).await[0];
        let word = if needs_person { "person" } else { "check" };
        assert!(why.contains(word), "{why}");
    }
}
