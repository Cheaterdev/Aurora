//! The workflow engine over the store, with the clock in the test's hands:
//! repeated events, the settle time and the look at the board when an action is
//! due. Runs against the real server are in the `aurora` crate's tests.

use rusqlite::Transaction;
use serde_json::json;

use crate::auth::{Principal, Role, Scope};
use crate::issues::{MoveTarget, NewIssue};
use crate::tests_support::{issues, projects};
use crate::workflow_engine::{self as engine, NodeStarter, StartNode};
use crate::workflows::{self, Draft};
use crate::{Store, StoreError, runs};

mod actions;
mod ask_team;
mod auto_pause;
mod batch;
mod blocks;
mod card_team;
mod check;
mod completed;
mod confirm;
mod convert;
mod gates;
mod held;
mod idea_state;
mod idea_upgrade;
mod limits;
mod pause;
mod plan;
mod rule_view;
mod rules;
mod run_test;
mod send_webhook;
mod start_agent;
mod switch;

fn owner() -> Principal {
    Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

/// Writes a rule straight into the table, with its event, as the releases
/// before workflows stored it. Returns its id.
fn old_rule(tx: &Transaction<'_>, rule: serde_json::Value) -> Result<i64, StoreError> {
    let actions: Vec<crate::automations::Action> = serde_json::from_value(rule["actions"].clone())?;
    let condition = rule.get("condition").cloned().unwrap_or_else(|| json!({}));
    let enabled = rule["enabled"].as_bool().unwrap_or(true);
    let (name, trigger) = (rule["name"].as_str(), rule["trigger"].as_str());
    let project: i64 =
        tx.query_row("SELECT id FROM project WHERE key = 'TRK'", [], |r| r.get(0))?;
    tx.execute(
        "INSERT INTO automation (project_id, name, enabled, trigger_kind, condition_json,
                                 actions_json, since_event, created_by, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, (SELECT COALESCE(MAX(id), 0) FROM event), 1, 22, 22)",
        rusqlite::params![
            project,
            name,
            enabled,
            trigger,
            condition.to_string(),
            serde_json::to_string(&actions)?
        ],
    )?;
    let id = tx.last_insert_rowid();
    crate::projects::emit_as(
        tx,
        22,
        Some(1),
        Some(project),
        "automation",
        id,
        "automation.created",
        &json!({"name": name, "enabled": enabled, "trigger": trigger,
                "condition": condition, "actions": actions}),
    )?;
    Ok(id)
}

struct Starter;

impl NodeStarter for Starter {
    fn start_node(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        request: &StartNode<'_>,
    ) -> Result<runs::Created, StoreError> {
        let create = |tx: &Transaction<'_>, now, actor, new: runs::NewRun| match request.question {
            Some(_) => runs::create_question_run(tx, now, actor, new, &crate::contexts::Pick::Auto),
            None => runs::create_run(tx, now, actor, new),
        };
        let created = create(
            tx,
            now,
            request.actor,
            runs::NewRun {
                agent_id: request.agent_id,
                project: request.project.to_string(),
                number: request.number,
                reason: runs::RunReason::Manual,
                trigger_event_id: request.trigger_event_id,
                message: Some("go".into()),
                template_source: None,
                template_id: None,
                edited: false,
                boot_id: "boot".into(),
                failed: None,
                worktree_root: None,
                base_branch: None,
                comment_id: request.question,
                limits: None,
            },
        )?;
        engine::mark_run(tx, created.run.id, &request.mark)?;
        Ok(created)
    }
}

/// Project TRK, the agent `bot`, and an enabled workflow whose one link starts
/// it `settle` seconds after a card changes.
async fn world(settle: i64) -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(move |tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                     (1, 'owner', 'human', 'owner'),
                     (3, 'bot', 'agent', 'agent');",
            )?;
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            tx.execute(
                "INSERT INTO issue_type (project_id, name) SELECT id, 'Task' FROM project",
                [],
            )?;
            crate::agents::create_agent(
                tx,
                2,
                &owner(),
                crate::agents::NewAgent {
                    user_id: Some(3),
                    command: "agent".into(),
                    projects: vec!["TRK".into()],
                    ..Default::default()
                },
            )?;
            engine::register_consumer(tx, 3)?;
            let definition = json!({
                "name": "build",
                "budget": {"max_runs_per_day": 5},
                "nodes": [{"key": "build", "role": "Builder", "agent": "bot"}],
                "links": [{"key": "changed", "on": "issue.updated", "settle_seconds": settle,
                           "action": {"kind": "start_node"}, "to": "build"}]
            });
            workflows::create_workflow(tx, 4, &owner(), "TRK", Draft { definition })?;
            workflows::set_enabled(tx, 5, &owner(), "TRK", "build", true)?;
            issues::create_issue(
                tx,
                6,
                "TRK",
                NewIssue {
                    title: "one".into(),
                    ..NewIssue::default()
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
    (dir, store)
}

/// Adds the agents `helper` and `scout` to [`world`].
async fn more_agents(store: &Store) {
    store
        .write(|tx| {
            for (id, name) in [(4, "helper"), (5, "scout")] {
                tx.execute(
                    "INSERT INTO user (id, name, kind, role) VALUES (?1, ?2, 'agent', 'agent')",
                    rusqlite::params![id, name],
                )?;
                let new = crate::agents::NewAgent {
                    user_id: Some(id),
                    command: "agent".into(),
                    projects: vec!["TRK".into()],
                    ..Default::default()
                };
                crate::agents::create_agent(tx, 7, &owner(), new)?;
            }
            Ok(())
        })
        .await
        .unwrap();
}

async fn retitle(store: &Store, title: &'static str) {
    store
        .write(move |tx| {
            issues::update_issue(
                tx,
                10,
                "TRK",
                1,
                crate::issues::IssuePatch {
                    title: Some(title.into()),
                    ..Default::default()
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

/// Steps until there is nothing more to do at `now`.
async fn run_engine(store: &Store, now: i64) {
    while store
        .write(move |tx| engine::step(tx, now, &Starter))
        .await
        .unwrap()
        .more
    {}
}

async fn number(store: &Store, sql: &'static str) -> i64 {
    store
        .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
        .await
        .unwrap()
}

const RUNS: &str = "SELECT COUNT(*) FROM run";
const FIRINGS: &str = "SELECT COUNT(*) FROM workflow_firing";

async fn state(store: &Store) -> (String, String) {
    store
        .read(|c| {
            Ok(
                c.query_row("SELECT state, reason FROM workflow_firing", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?,
            )
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_repeated_event_does_nothing_new() {
    let (_dir, store) = world(0).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    assert_eq!(number(&store, RUNS).await, 1);
    // Deliver the whole log again.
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
    run_engine(&store, 200).await;
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(number(&store, FIRINGS).await, 1);
    assert_eq!(state(&store).await.0, "fired");
}

#[tokio::test]
async fn events_within_the_settle_time_make_one_action() {
    let (_dir, store) = world(120).await;
    retitle(&store, "two").await;
    run_engine(&store, 1_000).await;
    retitle(&store, "three").await;
    retitle(&store, "four").await;
    run_engine(&store, 60_000).await;
    assert_eq!(number(&store, RUNS).await, 0);
    // Due 120 s after the first event: the later ones do not move it.
    run_engine(&store, 121_000).await;
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(number(&store, FIRINGS).await, 1);
    assert_eq!(
        number(&store, "SELECT events FROM workflow_firing").await,
        3
    );
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM run r JOIN workflow_firing f ON f.run_id = r.id
             WHERE r.trigger_event_id = f.latest_event_id AND r.workflow_node = 'build'
               AND r.workflow_link = 'changed' AND r.workflow_round = 1"
        )
        .await,
        1
    );
}

/// The owner moves card 1 to the completed column.
async fn close(store: &Store) {
    store
        .write(|tx| {
            let done: i64 = tx.query_row(
                "SELECT id FROM \"column\" WHERE state_type = 'completed'",
                [],
                |r| r.get(0),
            )?;
            crate::issues::move_issue(
                tx,
                2_000,
                &owner(),
                "TRK",
                1,
                MoveTarget {
                    column_id: done,
                    ..MoveTarget::default()
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_card_closed_before_the_engine_read_the_event_is_skipped() {
    let (_dir, store) = world(0).await;
    retitle(&store, "two").await;
    close(&store).await;
    run_engine(&store, 200_000).await;
    assert_eq!(number(&store, RUNS).await, 0);
    let (state, reason) = state(&store).await;
    assert_eq!(state, "skipped_stale");
    assert!(reason.contains("a person closed"), "{reason}");
}

#[tokio::test]
async fn a_run_records_the_version_its_link_was_matched_in() {
    let (_dir, store) = world(120).await;
    retitle(&store, "two").await;
    run_engine(&store, 1_000).await;
    store
        .write(|tx| {
            let current = workflows::enabled_workflows(tx, "TRK")?.remove(0);
            let mut definition = serde_json::to_value(&current.definition)?;
            definition["description"] = json!("edited");
            workflows::update_workflow(
                tx,
                2_000,
                &owner(),
                "TRK",
                "build",
                workflows::Edit {
                    version: current.version,
                    definition,
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
    run_engine(&store, 200_000).await;
    assert_eq!(number(&store, "SELECT version FROM workflow").await, 2);
    assert_eq!(number(&store, "SELECT workflow_version FROM run").await, 1);
}

#[tokio::test]
async fn a_card_closed_during_the_settle_time_is_skipped() {
    let (_dir, store) = world(120).await;
    retitle(&store, "two").await;
    run_engine(&store, 1_000).await;
    close(&store).await;
    run_engine(&store, 200_000).await;
    assert_eq!(number(&store, RUNS).await, 0);
    let (state, reason) = state(&store).await;
    assert_eq!(state, "skipped_stale");
    assert!(reason.contains("moved or closed"), "{reason}");
}

#[tokio::test]
async fn a_run_ending_on_a_card_a_person_closed_starts_nothing() {
    let (_dir, store) = world(0).await;
    store
        .write(|tx| {
            let definition = json!({
                "name": "after",
                "budget": {"max_runs_per_day": 5},
                "round_limit": 3,
                "nodes": [{"key": "check", "role": "Checker", "agent": "bot"}],
                "links": [{"key": "ended", "on": "run.finished", "settle_seconds": 0,
                           "action": {"kind": "start_node"}, "to": "check"}]
            });
            workflows::create_workflow(tx, 20, &owner(), "TRK", Draft { definition })?;
            workflows::set_enabled(tx, 21, &owner(), "TRK", "after", true)?;
            let agent_id = tx.query_row("SELECT id FROM agent", [], |r| r.get(0))?;
            let run = runs::create_run(
                tx,
                22,
                None,
                runs::NewRun {
                    agent_id,
                    project: "TRK".into(),
                    number: 1,
                    reason: runs::RunReason::Manual,
                    trigger_event_id: None,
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
            let done: i64 = tx.query_row(
                "SELECT id FROM \"column\" WHERE state_type = 'completed'",
                [],
                |r| r.get(0),
            )?;
            crate::issues::move_issue(
                tx,
                23,
                &owner(),
                "TRK",
                1,
                MoveTarget {
                    column_id: done,
                    ..MoveTarget::default()
                },
            )?;
            runs::finish_run(
                tx,
                24,
                None,
                run.run.id,
                runs::Outcome::new(runs::RunStatus::Succeeded),
            )?;
            Ok(())
        })
        .await
        .unwrap();
    run_engine(&store, 100).await;
    assert_eq!(number(&store, RUNS).await, 1);
    let (state, reason) = state(&store).await;
    assert_eq!(state, "skipped_stale");
    assert!(reason.contains("a person closed"), "{reason}");
}

/// Replaces the workflow of [`world`] with one that starts `build` when a card
/// changes, plus `extra` as a second link.
async fn rebuild(store: &Store, budget: serde_json::Value, extra: serde_json::Value) {
    store
        .write(move |tx| {
            let current = workflows::enabled_workflows(tx, "TRK")?.remove(0);
            let definition = json!({
                "name": "build",
                "budget": budget,
                "nodes": [{"key": "build", "role": "Builder", "agent": "bot"}],
                "links": [{"key": "changed", "on": "issue.updated", "settle_seconds": 0,
                           "action": {"kind": "start_node"}, "to": "build"}, extra]
            });
            workflows::update_workflow(
                tx,
                20,
                &owner(),
                "TRK",
                "build",
                workflows::Edit {
                    version: current.version,
                    definition,
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

fn again(on: &str) -> serde_json::Value {
    json!({"key": "again", "from": "build", "on": on, "settle_seconds": 0, "round_limit": 2,
           "action": {"kind": "start_node"}, "to": "build"})
}

/// Ends the newest run of card `number` at `at`.
async fn finish(store: &Store, number: i64, at: i64) {
    store
        .write(move |tx| {
            let run: i64 = tx.query_row(
                "SELECT MAX(r.id) FROM run r JOIN issue i ON i.id = r.issue_id
                 WHERE i.number = ?1",
                [number],
                |r| r.get(0),
            )?;
            runs::finish_run(
                tx,
                at,
                None,
                run,
                runs::Outcome::new(runs::RunStatus::Succeeded),
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

/// The agent comments on card 1.
async fn agent_comments(store: &Store, at: i64) {
    store
        .write(move |tx| {
            let agent = Principal {
                user_id: 3,
                role: Role::Agent,
                scope: Scope::Write,
            };
            let new = crate::comments::NewComment {
                body: "done".into(),
                parent: None,
            };
            crate::comments::add_comment(tx, at, &agent, "TRK", 1, new)?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn second_card(store: &Store) {
    store
        .write(|tx| {
            let new = NewIssue {
                title: "two".into(),
                ..NewIssue::default()
            };
            issues::create_issue(tx, 30, "TRK", new)?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn retitle_second(store: &Store, title: &'static str) {
    store
        .write(move |tx| {
            let patch = crate::issues::IssuePatch {
                title: Some(title.into()),
                ..Default::default()
            };
            issues::update_issue(tx, 40, "TRK", 2, patch)?;
            Ok(())
        })
        .await
        .unwrap();
}

const STOPPED: &str = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'stopped_limit'";
const COMMENTS: &str = "SELECT COUNT(*) FROM comment WHERE body LIKE '%Waiting for a person%'";

#[tokio::test]
async fn a_loop_through_run_ends_stops_at_its_round_limit() {
    let (_dir, store) = world(0).await;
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
    // The first run and two rounds of the loop.
    assert_eq!(number(&store, RUNS).await, 3);
    assert_eq!(
        number(&store, "SELECT MAX(workflow_round) FROM run").await,
        3
    );
    assert_eq!(number(&store, STOPPED).await, 1);
    assert_eq!(number(&store, COMMENTS).await, 1);
}

#[tokio::test]
async fn a_loop_through_card_events_stops_and_comments_once() {
    let (_dir, store) = world(0).await;
    // No `from`: the engine's own comment would match too if it were read.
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
    assert_eq!(number(&store, RUNS).await, 3);
    assert_eq!(number(&store, STOPPED).await, 1);
    // After the run ended, the agent's next comment is still on the same path.
    agent_comments(&store, 501).await;
    run_engine(&store, 600).await;
    assert_eq!(number(&store, RUNS).await, 3);
    assert_eq!(number(&store, STOPPED).await, 2);
    assert_eq!(number(&store, COMMENTS).await, 1);
    assert_eq!(number(&store, FIRINGS).await, 5);
    // A person's action starts afresh.
    retitle(&store, "three").await;
    run_engine(&store, 700).await;
    assert_eq!(number(&store, RUNS).await, 4);
}

#[tokio::test]
async fn a_workflow_run_budget_stops_one_card_and_not_another() {
    let (_dir, store) = world(0).await;
    second_card(&store).await;
    rebuild(
        &store,
        json!({"max_runs_per_workflow_run": 1}),
        again("run.finished"),
    )
    .await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    finish(&store, 1, 101).await;
    run_engine(&store, 200).await;
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(number(&store, STOPPED).await, 1);
    retitle_second(&store, "other").await;
    run_engine(&store, 300).await;
    assert_eq!(number(&store, RUNS).await, 2);
    assert_eq!(number(&store, COMMENTS).await, 1);
}

#[tokio::test]
async fn a_workflow_run_cost_budget_stops_the_path_that_spent_it() {
    let (_dir, store) = world(0).await;
    rebuild(
        &store,
        json!({"max_cost_micros_per_workflow_run": 500}),
        again("run.finished"),
    )
    .await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    finish(&store, 1, 101).await;
    // After the end, which records the cost the run itself reported (none).
    store
        .write(|tx| {
            tx.execute("UPDATE run SET cost_micros = 500", [])?;
            Ok(())
        })
        .await
        .unwrap();
    run_engine(&store, 200).await;
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(number(&store, STOPPED).await, 1);
    // A person's change starts a new path, which has spent nothing.
    retitle(&store, "three").await;
    run_engine(&store, 300).await;
    assert_eq!(number(&store, RUNS).await, 2);
}

#[tokio::test]
async fn daily_budgets_stop_new_runs_with_one_comment_a_card() {
    for budget in [
        json!({"max_runs_per_day": 1}),
        json!({"max_cost_micros_per_day": 500}),
    ] {
        let (_dir, store) = world(0).await;
        second_card(&store).await;
        rebuild(&store, budget, again("run.finished")).await;
        retitle(&store, "two").await;
        run_engine(&store, 100).await;
        store
            .write(|tx| {
                tx.execute("UPDATE run SET cost_micros = 500", [])?;
                Ok(())
            })
            .await
            .unwrap();
        retitle_second(&store, "other").await;
        run_engine(&store, 200).await;
        retitle_second(&store, "again").await;
        run_engine(&store, 300).await;
        assert_eq!(number(&store, RUNS).await, 1);
        assert_eq!(number(&store, STOPPED).await, 2);
        assert_eq!(number(&store, COMMENTS).await, 1);
        // A day later the runs no longer count.
        retitle_second(&store, "tomorrow").await;
        run_engine(&store, 90_000_000).await;
        assert_eq!(number(&store, RUNS).await, 2);
    }
}

#[tokio::test]
async fn a_workflow_turned_off_during_the_settle_time_does_not_act() {
    let (_dir, store) = world(120).await;
    retitle(&store, "two").await;
    run_engine(&store, 1_000).await;
    store
        .write(|tx| workflows::set_enabled(tx, 2_000, &owner(), "TRK", "build", false))
        .await
        .unwrap();
    run_engine(&store, 200_000).await;
    assert_eq!(number(&store, RUNS).await, 0);
    assert_eq!(state(&store).await.0, "skipped_stale");
}
