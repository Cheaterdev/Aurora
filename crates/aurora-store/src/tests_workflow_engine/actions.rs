//! The actions that change the board: who does them, the rules they are under,
//! the loops they could make and the caps on created cards.

use serde_json::{Value, json};

use super::*;
use crate::automations::{self, RunStarter, StartAgent};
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

/// Every right a board action can need.
fn acting() -> Value {
    json!(["read", "comment", "move", "create_cards", "delegate"])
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
                "nodes": [{"key": "build", "role": "Builder", "agent": "bot",
                           "rights": acting()}],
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

/// Replaces the rights of the workflow's node.
async fn set_rights(store: &Store, at: i64, rights: Value) {
    store
        .write(move |tx| {
            let current = workflows::enabled_workflows(tx, "TRK")?.remove(0);
            let mut definition = serde_json::to_value(&current.definition)?;
            definition["nodes"][0]["rights"] = rights.clone();
            let edit = workflows::Edit {
                version: current.version,
                definition,
            };
            workflows::update_workflow(tx, at, &owner(), "TRK", "build", edit)?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_board_action_needs_the_nodes_right_at_the_event_and_when_it_is_due() {
    for kind in ["comment", "create_card", "delegate", "move"] {
        for (at_event, when_due) in [(false, false), (true, false), (false, true), (true, true)] {
            let (_dir, store) = world(0).await;
            let started = column(&store, "started").await;
            let (right, action) = match kind {
                "comment" => ("comment", json!({"kind": kind, "text": "noted"})),
                "create_card" => (
                    "create_cards",
                    json!({"kind": kind, "title": "follow up", "column_id": started}),
                ),
                "move" => ("move", json!({"kind": kind, "column_id": started})),
                _ => ("delegate", json!({"kind": kind})),
            };
            // Every right but the one this action needs.
            let mut without = acting();
            without
                .as_array_mut()
                .expect("a list")
                .retain(|r| r != right);
            let rights = |held: bool| if held { acting() } else { without.clone() };
            let mut act = link("act", "issue.updated", action);
            act["settle_seconds"] = json!(60);
            define(&store, json!([act]), json!({})).await;
            set_rights(&store, 21, rights(at_event)).await;
            retitle(&store, "two").await;
            run_engine(&store, 100).await;
            set_rights(&store, 101, rights(when_due)).await;
            run_engine(&store, 100_000).await;
            let case = format!("{kind} {at_event} {when_due}");
            let done = "SELECT COUNT(*) FROM event WHERE actor_id = 3";
            if at_event && when_due {
                assert_eq!(state(&store).await.0, "fired", "{case}");
                assert!(number(&store, done).await > 0, "{case}");
            } else {
                let why = format!("node \"build\" does not have the right \"{right}\"");
                assert_eq!(state(&store).await, ("refused".into(), why), "{case}");
                assert_eq!(number(&store, done).await, 0, "{case}");
                // The card says why.
                assert_eq!(number(&store, ALL_COMMENTS).await, 1, "{case}");
            }
        }
    }
}

/// What the server's runner does for the `start_agent` of an automation.
struct RuleStarter;

impl RunStarter for RuleStarter {
    fn start(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        request: &StartAgent<'_>,
    ) -> Result<runs::Created, StoreError> {
        runs::create_run(
            tx,
            now,
            Some(request.actor),
            runs::NewRun {
                agent_id: request.agent_id,
                project: request.project.to_string(),
                number: request.number,
                reason: runs::RunReason::Manual,
                trigger_event_id: Some(request.trigger_event_id),
                message: Some("go".into()),
                template_source: None,
                template_id: None,
                edited: false,
                boot_id: "boot".into(),
                failed: None,
                worktree_root: None,
                base_branch: None,
                comment_id: None,
                limits: Some(runs::Limits::default()),
            },
        )
    }
}

async fn run_rules(store: &Store, now: i64) {
    while store
        .write(move |tx| automations::step_with(tx, now, Default::default(), &RuleStarter))
        .await
        .unwrap()
        .0
    {}
}

#[tokio::test]
async fn a_refusal_comment_starts_no_automation_run_past_a_budget() {
    let (_dir, store) = world(0).await;
    let started = column(&store, "started").await;
    let start = link("changed", "issue.updated", json!({"kind": "start_node"}));
    let mut refused = link(
        "move",
        "run.finished",
        json!({"kind": "move", "column_id": started}),
    );
    refused["from"] = json!("build");
    store
        .write(move |tx| {
            automations::register_consumer(tx, 15)?;
            let rule = automations::NewRule {
                name: "answer".into(),
                trigger: automations::Trigger {
                    event: "comment.created".into(),
                },
                condition: None,
                actions: vec![json!({"kind": "start_agent", "agent": "bot"})],
                enabled: None,
            };
            automations::create_rule(tx, 15, &owner(), "TRK", rule)?;
            let current = workflows::enabled_workflows(tx, "TRK")?.remove(0);
            // The node may not move cards, and the one run uses up the budget.
            let definition = json!({
                "name": "build",
                "budget": {"max_runs_per_day": 1},
                "nodes": [{"key": "build", "role": "Builder", "agent": "bot",
                           "rights": ["read", "comment"]}],
                "links": [start, refused],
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
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    finish(&store, 1, 101).await;
    run_engine(&store, 200).await;
    assert_eq!(number(&store, REFUSED).await, 1);
    assert_eq!(number(&store, ALL_COMMENTS).await, 1);
    run_rules(&store, 300).await;
    assert_eq!(number(&store, RUNS).await, 1);
    // The rule is live: it answers a person's comment.
    store
        .write(|tx| {
            let new = crate::comments::NewComment {
                body: "go on".into(),
                parent: None,
            };
            crate::comments::add_comment(tx, 400, &owner(), "TRK", 1, new)?;
            Ok(())
        })
        .await
        .unwrap();
    run_rules(&store, 500).await;
    assert_eq!(number(&store, RUNS).await, 2);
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

/// What the runner does with the assignments it has read at `at`: one run
/// each, then its cursor moves past them.
async fn start_delegated(store: &Store, at: i64) {
    store
        .write(move |tx| {
            let mut stmt = tx.prepare(
                "SELECT e.id, i.number FROM event e JOIN issue i ON i.id = e.entity_id
                 WHERE e.kind = 'issue.updated' AND e.actor_id = 3
                   AND NOT EXISTS (SELECT 1 FROM run r WHERE r.trigger_event_id = e.id)",
            )?;
            let waiting = stmt
                .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            let agent_id = tx.query_row("SELECT id FROM agent", [], |r| r.get(0))?;
            for (event, number) in waiting {
                runs::create_run(
                    tx,
                    at,
                    None,
                    runs::NewRun {
                        agent_id,
                        project: "TRK".into(),
                        number,
                        reason: runs::RunReason::Assigned,
                        trigger_event_id: Some(event),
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
            }
            let latest = crate::events::latest_event_id(tx)?;
            crate::events::ack_background(tx, at, runs::CONSUMER, latest)?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn watch_as_the_runner(store: &Store) {
    store
        .write(|tx| {
            crate::events::register_consumer(tx, 25, runs::CONSUMER, crate::events::Start::Latest)?;
            Ok(())
        })
        .await
        .unwrap();
}

/// The agent of the newest run makes a card.
async fn agent_makes_a_card(store: &Store, at: i64) {
    store
        .write(move |tx| {
            let agent = Principal {
                user_id: 3,
                role: Role::Agent,
                scope: Scope::Write,
            };
            let new = NewIssue {
                title: "more".into(),
                ..NewIssue::default()
            };
            crate::issues::create_issue(tx, at, &agent, "TRK", new)?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_loop_of_delegated_agents_making_cards_stops_at_its_round_limit() {
    let (_dir, store) = world(0).await;
    let mut hand = link("hand", "issue.created", json!({"kind": "delegate"}));
    hand["round_limit"] = json!(2);
    define(&store, json!([hand]), json!({})).await;
    watch_as_the_runner(&store).await;
    second_card(&store).await;
    for round in 1..=5 {
        let at = round * 100;
        run_engine(&store, at).await;
        start_delegated(&store, at + 1).await;
        if number(&store, STOPPED).await > 0 {
            break;
        }
        agent_makes_a_card(&store, at + 2).await;
        // The run ends before the next one starts, as with one agent.
        let newest = "SELECT MAX(number) FROM issue i JOIN run r ON r.issue_id = i.id";
        let card = number(&store, newest).await;
        finish(&store, card, at + 3).await;
    }
    assert_eq!(number(&store, RUNS).await, 2);
    let marked = "SELECT COUNT(*) FROM run WHERE workflow_node = 'build'
                    AND workflow_link = 'hand' AND workflow_version = 2
                    AND workflow_id = (SELECT id FROM workflow)";
    assert_eq!(number(&store, marked).await, 2);
    assert_eq!(
        number(&store, "SELECT MAX(workflow_round) FROM run").await,
        2
    );
    assert_eq!(number(&store, STOPPED).await, 1);
    assert_eq!(number(&store, COMMENTS).await, 1);
}

#[tokio::test]
async fn delegations_count_against_run_budgets_even_before_their_runs_start() {
    for budget in ["max_runs_per_day", "max_runs_per_workflow_run"] {
        let (_dir, store) = world(0).await;
        let hand = link("hand", "issue.created", json!({"kind": "delegate"}));
        define(&store, json!([hand]), json!({})).await;
        store
            .write(move |tx| {
                let current = workflows::enabled_workflows(tx, "TRK")?.remove(0);
                let mut definition = serde_json::to_value(&current.definition)?;
                definition["budget"] = json!({ budget: 1 });
                let edit = workflows::Edit {
                    version: current.version,
                    definition,
                };
                workflows::update_workflow(tx, 21, &owner(), "TRK", "build", edit)?;
                Ok(())
            })
            .await
            .unwrap();
        watch_as_the_runner(&store).await;
        second_card(&store).await;
        run_engine(&store, 100).await;
        if budget == "max_runs_per_workflow_run" {
            // The same path: the agent makes a card before its run is recorded
            // as ended.
            start_delegated(&store, 101).await;
            agent_makes_a_card(&store, 102).await;
        } else {
            // Another card, while the first delegation still has no run.
            second_card(&store).await;
        }
        run_engine(&store, 200).await;
        assert_eq!(number(&store, FIRED).await, 1, "{budget}");
        assert_eq!(number(&store, STOPPED).await, 1, "{budget}");
    }
}

#[tokio::test]
async fn a_refused_board_action_comments_although_a_run_start_was_refused_alike() {
    let (_dir, store) = world(0).await;
    second_card(&store).await;
    run_engine(&store, 10).await;
    store
        .write(|tx| {
            let current = workflows::enabled_workflows(tx, "TRK")?.remove(0);
            let start = link("start", "issue.updated", json!({"kind": "start_node"}));
            let hand = link("hand", "issue.updated", json!({"kind": "delegate"}));
            let definition = json!({
                "name": "build",
                "budget": {"max_runs_per_day": 50},
                "nodes": [{"key": "build", "role": "Builder", "agent": "bot",
                           "rights": acting(), "scope": {"cards": [2]}}],
                "links": [start, hand],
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
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    let outside = "the card is outside the scope of node \"build\"";
    assert_eq!(reasons(&store).await, [outside, outside]);
    assert_eq!(number(&store, ALL_COMMENTS).await, 1);
    retitle(&store, "three").await;
    run_engine(&store, 200).await;
    assert_eq!(number(&store, ALL_COMMENTS).await, 1);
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
                "nodes": [{"key": "build", "role": "Builder", "agent": "bot",
                           "rights": acting()}],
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

#[tokio::test]
async fn a_node_comment_needs_budget_for_every_agent_it_mentions() {
    for (budget, max) in [
        ("max_runs_per_day", 1),
        ("max_runs_per_day", 2),
        ("max_runs_per_workflow_run", 1),
        ("max_runs_per_workflow_run", 2),
    ] {
        let case = format!("{budget} {max}");
        let (_dir, store) = world(0).await;
        more_agents(&store).await;
        let action = json!({"kind": "comment", "text": "@helper @scout look"});
        define(
            &store,
            json!([link("act", "issue.updated", action)]),
            json!({}),
        )
        .await;
        store
            .write(move |tx| {
                let current = workflows::enabled_workflows(tx, "TRK")?.remove(0);
                let mut definition = serde_json::to_value(&current.definition)?;
                definition["budget"] = json!({ budget: max });
                let edit = workflows::Edit {
                    version: current.version,
                    definition,
                };
                workflows::update_workflow(tx, 21, &owner(), "TRK", "build", edit)?;
                Ok(())
            })
            .await
            .unwrap();
        retitle(&store, "two").await;
        run_engine(&store, 100).await;
        let (state, reason) = state(&store).await;
        let mentions = "SELECT COUNT(*) FROM event WHERE kind = 'mention.created'";
        if max == 2 {
            assert_eq!(state, "fired", "{case}: {reason}");
            assert_eq!(number(&store, mentions).await, 2, "{case}");
        } else {
            assert_eq!(state, "stopped_limit", "{case}: {reason}");
            assert!(reason.contains(budget), "{case}: {reason}");
            assert_eq!(number(&store, mentions).await, 0, "{case}");
            // Only the note that says so.
            assert_eq!(number(&store, ALL_COMMENTS).await, 1, "{case}");
        }
    }
}
