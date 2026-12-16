//! The engine's limits, budgets, caps and pauses as execution gates: what each
//! answers (reason, owner, how long it lasts, who lifts it), the decisions it
//! records, and the person's override.

use serde_json::{Value, json};

use super::*;
use crate::gates::{self, Gate, Lasting, Lift, Operation, Owner, Subject, Verdict};
use crate::workflow_engine::{CreationCap, WorkflowLimit, WorkflowPause};
use crate::workflows::PauseRequest;

const LAST_FIRING: &str = "SELECT MAX(id) FROM workflow_firing";
const STOPPED_FIRING: &str =
    "SELECT COALESCE(MAX(id), 0) FROM workflow_firing WHERE state = 'stopped_limit'";
const REFUSED_FIRING: &str =
    "SELECT COALESCE(MAX(id), 0) FROM workflow_firing WHERE state = 'refused'";

fn firing(id: i64) -> Subject {
    // Project TRK is the first project of `world`.
    Subject::Firing {
        project_id: 1,
        firing_id: id,
    }
}

/// What `gate` answers about firing `id`.
async fn ask(store: &Store, gate: impl Gate + Send + 'static, id: i64) -> Verdict {
    store
        .read(move |c| gate.check(c, Operation::FollowLink, &firing(id)))
        .await
        .unwrap()
}

/// What all registered gates say about firing `id`, by gate name.
async fn all_gates(store: &Store, id: i64) -> Vec<&'static str> {
    store
        .read(move |c| gates::evaluate(c, Operation::FollowLink, firing(id)))
        .await
        .unwrap()
        .blocks
        .iter()
        .map(|b| b.gate)
        .collect()
}

/// The decisions recorded on firing `id`: actor and payload, oldest first.
async fn recorded(store: &Store, id: i64) -> Vec<(Option<i64>, Value)> {
    store
        .read(move |c| {
            let mut stmt = c.prepare(
                "SELECT actor_id, payload_json FROM event
                 WHERE kind = 'gate.decided' AND entity_kind = 'workflow_firing'
                   AND entity_id = ?1 ORDER BY id",
            )?;
            let rows = stmt.query_map([id], |r| {
                Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, String>(1)?))
            })?;
            let mut out = Vec::new();
            for row in rows {
                let (actor, text) = row?;
                out.push((actor, serde_json::from_str(&text)?));
            }
            Ok(out)
        })
        .await
        .unwrap()
}

fn blocked(reason: &str, owner: Owner, lasting: Lasting, lift: Lift) -> Verdict {
    Verdict::Block(gates::Block {
        reason: reason.to_string(),
        owner,
        lasting,
        lift,
    })
}

/// The one recorded block on a firing, as written.
fn the_block(decisions: &[(Option<i64>, Value)], gate: &str, reason: &str, lasting: &str) {
    assert_eq!(decisions.len(), 1, "{decisions:?}");
    let (actor, payload) = &decisions[0];
    assert_eq!(*actor, None);
    assert_eq!(payload["operation"], "follow_link");
    assert_eq!(payload["outcome"], "blocked");
    assert_eq!(
        payload["blocks"],
        json!([{"gate": gate, "reason": reason, "owner": "workflow",
                "lasting": lasting, "lift": {"by": "person"}}])
    );
    assert!(payload["cause_event_id"].as_i64().is_some(), "{payload}");
}

/// Dismisses the marker of firing `id` as the owner; returns the dismissal's
/// event id.
async fn dismiss(store: &Store, id: i64) -> i64 {
    store
        .write(move |tx| {
            engine::dismiss(tx, 900, &owner(), "TRK", id)?;
            Ok(tx.query_row(
                "SELECT MAX(id) FROM event WHERE kind = 'workflow.dismissed'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap()
}

/// The dismissal is recorded once as the limit gate's override, by the person.
async fn dismissal_is_the_override(store: &Store, id: i64) {
    let event = dismiss(store, id).await;
    let decisions = recorded(store, id).await;
    assert_eq!(decisions.len(), 2, "{decisions:?}");
    let (actor, payload) = &decisions[1];
    assert_eq!(*actor, Some(1));
    assert_eq!(payload["outcome"], "allowed");
    assert_eq!(payload["blocks"], json!([]));
    assert_eq!(payload["cause_event_id"], event);
    // The marker is as before: dismissed, and only once.
    let marker = "SELECT COUNT(*) FROM workflow_firing WHERE marker = 'dismissed'";
    assert_eq!(number(store, marker).await, 1);
    let again = store
        .write(move |tx| engine::dismiss(tx, 901, &owner(), "TRK", id))
        .await;
    assert!(again.is_err());
    assert_eq!(recorded(store, id).await.len(), 2);
}

#[tokio::test]
async fn a_round_limit_is_a_permanent_block_a_person_dismisses() {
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
    let id = number(&store, STOPPED_FIRING).await;
    let reason = "round limit of link \"again\" reached (2)";
    the_block(
        &recorded(&store, id).await,
        "workflow_limits",
        reason,
        "permanent",
    );
    assert_eq!(
        ask(&store, WorkflowLimit::at(500), id).await,
        blocked(reason, Owner::Workflow, Lasting::Permanent, Lift::Person)
    );
    assert_eq!(all_gates(&store, id).await, ["workflow_limits"]);
    // Only `create_card` links are capped.
    assert_eq!(ask(&store, CreationCap::NOW, id).await, Verdict::Allow);
    dismissal_is_the_override(&store, id).await;
}

#[tokio::test]
async fn budgets_per_day_clear_by_themselves_and_per_run_ones_do_not() {
    for (budget, lasting) in [
        (json!({"max_runs_per_day": 1}), "temporary"),
        (json!({"max_cost_micros_per_day": 500}), "temporary"),
        (json!({"max_runs_per_workflow_run": 1}), "permanent"),
        (
            json!({"max_cost_micros_per_workflow_run": 500}),
            "permanent",
        ),
    ] {
        let (_dir, store) = world(0).await;
        let name = budget.as_object().unwrap().keys().next().unwrap().clone();
        let max = budget[&name].as_i64().unwrap();
        rebuild(&store, budget, again("run.finished")).await;
        retitle(&store, "two").await;
        run_engine(&store, 100).await;
        finish(&store, 1, 101).await;
        store
            .write(|tx| {
                tx.execute("UPDATE run SET cost_micros = 500", [])?;
                Ok(())
            })
            .await
            .unwrap();
        run_engine(&store, 200).await;
        let id = number(&store, STOPPED_FIRING).await;
        assert!(id > 0, "{name}: not stopped");
        let reason = format!("budget {name} reached ({max})");
        the_block(
            &recorded(&store, id).await,
            "workflow_limits",
            &reason,
            lasting,
        );

        // A day later a per-day budget no longer stops the same firing.
        let verdict = ask(&store, WorkflowLimit::at(90_000_000), id).await;
        if lasting == "temporary" {
            assert_eq!(verdict, Verdict::Allow, "{name}");
        } else {
            let expected = blocked(&reason, Owner::Workflow, Lasting::Permanent, Lift::Person);
            assert_eq!(verdict, expected, "{name}");
        }
        dismissal_is_the_override(&store, id).await;
    }
}

/// Replaces the workflow of [`world`] with one link that makes a card.
async fn making_cards(store: &Store, on: &'static str, caps: Value) {
    run_engine(store, 10).await;
    let backlog: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM \"column\" WHERE state_type = 'backlog' ORDER BY position LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    store
        .write(move |tx| {
            let current = workflows::enabled_workflows(tx, "TRK")?.remove(0);
            let definition = json!({
                "name": "build",
                "budget": {"max_runs_per_day": 50},
                "caps": caps,
                "nodes": [{"key": "build", "role": "Builder", "agent": "bot",
                           "rights": ["read", "create_cards"]}],
                "links": [{"key": "more", "on": on, "settle_seconds": 0, "round_limit": 50,
                           "action": {"kind": "create_card", "title": "next",
                                      "column_id": backlog},
                           "to": "build"}],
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

#[tokio::test]
async fn creation_caps_block_per_pass_for_good_and_per_day_for_a_day() {
    // Per pass through the links.
    let (_dir, store) = world(0).await;
    making_cards(&store, "issue.created", json!({"cards_per_run": 2})).await;
    second_card(&store).await;
    run_engine(&store, 100).await;
    let id = number(&store, REFUSED_FIRING).await;
    let reason = "creation cap cards_per_run reached (2)";
    the_block(
        &recorded(&store, id).await,
        "creation_caps",
        reason,
        "permanent",
    );
    assert_eq!(
        ask(&store, CreationCap::NOW, id).await,
        blocked(reason, Owner::Workflow, Lasting::Permanent, Lift::Person)
    );
    // A refusal leaves no marker: the person's way past it is a higher cap.
    let open = "SELECT COUNT(*) FROM workflow_firing WHERE marker IS NOT NULL";
    assert_eq!(number(&store, open).await, 0);
    making_cards(&store, "issue.created", json!({"cards_per_run": 5})).await;
    assert_eq!(ask(&store, CreationCap::NOW, id).await, Verdict::Allow);

    // Per day.
    let (_dir, store) = world(0).await;
    second_card(&store).await;
    making_cards(&store, "issue.updated", json!({"cards_per_day": 1})).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    retitle_second(&store, "other").await;
    run_engine(&store, 200).await;
    let id = number(&store, REFUSED_FIRING).await;
    let reason = "creation cap cards_per_day reached (1)";
    the_block(
        &recorded(&store, id).await,
        "creation_caps",
        reason,
        "temporary",
    );
    assert_eq!(
        ask(&store, CreationCap::at(300), id).await,
        blocked(reason, Owner::Workflow, Lasting::Temporary, Lift::Person)
    );
    assert_eq!(
        ask(&store, CreationCap::at(90_000_000), id).await,
        Verdict::Allow
    );
}

async fn pause(store: &Store, actor: Principal, reason: &'static str) {
    store
        .write(move |tx| {
            let request = PauseRequest {
                reason: reason.into(),
                stop_runs: false,
            };
            workflows::pause(tx, 50, &actor, "TRK", "build", request)?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn resume(store: &Store, actor: Principal) {
    store
        .write(move |tx| {
            workflows::resume(tx, 900_000, &actor, "TRK", "build")?;
            Ok(())
        })
        .await
        .unwrap();
}

fn bot() -> Principal {
    Principal {
        user_id: 3,
        role: Role::Agent,
        scope: Scope::Write,
    }
}

#[tokio::test]
async fn a_pause_holds_firings_until_whoever_may_resume_it_does() {
    let (_dir, store) = world(0).await;
    store
        .write(|tx| {
            tx.execute("UPDATE agent SET manage_workflows = 1", [])?;
            Ok(())
        })
        .await
        .unwrap();

    // A person's pause.
    pause(&store, owner(), "replanning").await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    let id = number(&store, LAST_FIRING).await;
    let pending = "SELECT COUNT(*) FROM workflow_firing WHERE state = 'pending'";
    assert_eq!(number(&store, pending).await, 1);
    assert_eq!(
        ask(&store, WorkflowPause, id).await,
        blocked(
            "workflow \"build\" is paused: replanning",
            Owner::Workflow,
            Lasting::Temporary,
            Lift::Person
        )
    );
    assert_eq!(all_gates(&store, id).await, ["workflow_pause"]);
    // The override is the resume.
    resume(&store, owner()).await;
    assert_eq!(ask(&store, WorkflowPause, id).await, Verdict::Allow);
    run_engine(&store, 200).await;
    assert_eq!(number(&store, pending).await, 0);

    // An agent's pause: an agent with the right may end it too.
    pause(&store, bot(), "mine").await;
    retitle(&store, "three").await;
    run_engine(&store, 300).await;
    let id = number(&store, LAST_FIRING).await;
    assert_eq!(
        ask(&store, WorkflowPause, id).await,
        blocked(
            "workflow \"build\" is paused: mine",
            Owner::Workflow,
            Lasting::Temporary,
            Lift::PersonOrAgentWith("manage_workflows".into())
        )
    );

    // The workflow's own pause over it: a person only.
    for title in ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"] {
        retitle(&store, title).await;
    }
    run_engine(&store, 400).await;
    let Verdict::Block(block) = ask(&store, WorkflowPause, id).await else {
        panic!("not paused");
    };
    assert!(
        block
            .reason
            .starts_with("workflow \"build\" is paused: automatic: "),
        "{}",
        block.reason
    );
    assert_eq!(
        (block.owner, block.lasting, block.lift),
        (Owner::Workflow, Lasting::Temporary, Lift::Person)
    );
    resume(&store, owner()).await;
    assert_eq!(ask(&store, WorkflowPause, id).await, Verdict::Allow);
    // A pause decides nothing by itself, so it records nothing.
    assert!(recorded(&store, id).await.is_empty());
}

#[tokio::test]
async fn the_workflow_gates_say_nothing_about_other_subjects_or_run_starts() {
    let (_dir, store) = world(0).await;
    pause(&store, owner(), "replanning").await;
    let gates: [&'static dyn Gate; 3] = [&WorkflowPause, &WorkflowLimit::NOW, &CreationCap::NOW];
    for gate in gates {
        assert!(gate.guards(Operation::FollowLink));
        assert!(!gate.guards(Operation::StartRun));
        let verdict = store
            .read(move |c| {
                let issue = Subject::Issue {
                    project_id: 1,
                    issue_id: 1,
                };
                gate.check(c, Operation::FollowLink, &issue)
            })
            .await
            .unwrap();
        assert_eq!(verdict, Verdict::Allow, "{}", gate.name());
        // A firing that does not exist.
        let verdict = store
            .read(move |c| gate.check(c, Operation::FollowLink, &firing(999)))
            .await
            .unwrap();
        assert_eq!(verdict, Verdict::Allow, "{}", gate.name());
    }
}

/// Stops firing of a round limit of 2, as in the test above; returns its id.
async fn stopped_at_round_limit(store: &Store) -> i64 {
    rebuild(
        store,
        json!({"max_runs_per_day": 50}),
        again("run.finished"),
    )
    .await;
    retitle(store, "two").await;
    run_engine(store, 100).await;
    for round in 1..=3 {
        finish(store, 1, round * 100 + 1).await;
        run_engine(store, (round + 1) * 100).await;
    }
    let id = number(store, STOPPED_FIRING).await;
    assert!(id > 0, "not stopped");
    id
}

/// Re-checks every event after `after`, as the re-check consumer does; returns
/// how many decisions were written.
async fn recheck_after(store: &Store, after: i64) -> usize {
    store
        .write(move |tx| {
            let batch = crate::events::read_events(
                tx,
                after,
                Some(500),
                &crate::events::EventFilter::default(),
            )?;
            let mut written = 0;
            for event in &batch {
                written += crate::gate_recheck::recheck(tx, 950, event)?;
            }
            Ok(written)
        })
        .await
        .unwrap()
}

const LATEST_EVENT: &str = "SELECT MAX(id) FROM event";

#[tokio::test]
async fn raising_a_round_limit_lifts_the_recorded_block_once() {
    let (_dir, store) = world(0).await;
    let id = stopped_at_round_limit(&store).await;
    let before = number(&store, LATEST_EVENT).await;
    let raised = json!({"key": "again", "from": "build", "on": "run.finished",
                        "settle_seconds": 0, "round_limit": 10,
                        "action": {"kind": "start_node"}, "to": "build"});
    rebuild(&store, json!({"max_runs_per_day": 50}), raised).await;
    let updated = number(
        &store,
        "SELECT MAX(id) FROM event WHERE kind = 'workflow.updated'",
    )
    .await;
    assert!(updated > before);

    assert_eq!(recheck_after(&store, before).await, 1);
    let decisions = recorded(&store, id).await;
    assert_eq!(decisions.len(), 2, "{decisions:?}");
    let (actor, payload) = &decisions[1];
    assert_eq!(*actor, None, "nobody lifted it: the limit was raised");
    assert_eq!(payload["outcome"], "allowed");
    assert_eq!(payload["cause_event_id"], updated);
    // The same events delivered again write nothing; the firing stays stopped.
    assert_eq!(recheck_after(&store, before).await, 0);
    assert_eq!(recorded(&store, id).await.len(), 2);
    assert_eq!(number(&store, STOPPED_FIRING).await, id);
}

#[tokio::test]
async fn a_change_that_keeps_the_limit_leaves_the_block_as_recorded() {
    let (_dir, store) = world(0).await;
    let id = stopped_at_round_limit(&store).await;
    let before = number(&store, LATEST_EVENT).await;
    rebuild(
        &store,
        json!({"max_runs_per_day": 40}),
        again("run.finished"),
    )
    .await;
    assert_eq!(recheck_after(&store, before).await, 0);
    assert_eq!(recorded(&store, id).await.len(), 1);
}

#[tokio::test]
async fn dismiss_is_written_on_the_card_with_the_person_and_the_reason() {
    let (_dir, store) = world(0).await;
    let id = stopped_at_round_limit(&store).await;
    let dismissed = dismiss(&store, id).await;
    let overrides = store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT entity_kind, entity_id, actor_id, payload_json FROM event
                 WHERE kind = 'gate.overridden'",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .unwrap();
    assert_eq!(overrides.len(), 1, "{overrides:?}");
    let (kind, card, actor, payload) = &overrides[0];
    let card_of_firing = store
        .read(move |c| {
            Ok(c.query_row(
                "SELECT issue_id FROM workflow_firing WHERE id = ?1",
                [id],
                |r| r.get::<_, i64>(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!((kind.as_str(), *card), ("issue", card_of_firing));
    assert_eq!(*actor, Some(1));
    let payload: Value = serde_json::from_str(payload).unwrap();
    assert_eq!(payload["operation"], "follow_link");
    assert_eq!(payload["gate"], "workflow_limits");
    assert_eq!(
        payload["about"],
        json!({"kind": "workflow_firing", "id": id})
    );
    assert_eq!(
        payload["reason"],
        "Dismiss: the card goes on without the workflow"
    );
    assert_eq!(payload["lift"], json!({"by": "person"}));
    assert_eq!(payload["cause_event_id"], dismissed);

    // An agent may not: nothing more is written.
    let bot = Principal {
        user_id: 3,
        role: Role::Agent,
        scope: Scope::Write,
    };
    let refused = store
        .write(move |tx| engine::dismiss(tx, 902, &bot, "TRK", id))
        .await;
    assert!(refused.is_err());
    // Raising the limit after the dismissal has nothing left to lift.
    let before = number(&store, LATEST_EVENT).await;
    let raised = json!({"key": "again", "from": "build", "on": "run.finished",
                        "settle_seconds": 0, "round_limit": 10,
                        "action": {"kind": "start_node"}, "to": "build"});
    rebuild(&store, json!({"max_runs_per_day": 50}), raised).await;
    assert_eq!(recheck_after(&store, before).await, 0);
    assert_eq!(recorded(&store, id).await.len(), 2);
}
