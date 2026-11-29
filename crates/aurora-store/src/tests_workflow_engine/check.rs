//! The gate on a plan: the validator runs before work is handed out.

use super::*;
use crate::runs::{Outcome, RunStatus};
use crate::workflow_plan::PlanVerdict;

async fn add_validator(store: &Store) {
    store
        .write(|tx| {
            let now = workflows::get_workflow(tx, &owner(), "TRK", "build")?;
            let mut definition = serde_json::to_value(&now.definition)?;
            definition["nodes"] = json!([
                {"key": "build", "role": "Builder", "agent": "bot"},
                {"key": "check", "role": "Validator", "agent": "bot", "validator": true}
            ]);
            let edit = workflows::Edit {
                version: now.version,
                definition,
            };
            workflows::update_workflow(tx, 8, &owner(), "TRK", "build", edit)?;
            Ok(())
        })
        .await
        .unwrap();
}

/// Ends the newest run.
async fn finish(store: &Store, status: RunStatus, verdict: Option<PlanVerdict>) {
    store
        .write(move |tx| {
            let run = tx.query_row("SELECT MAX(id) FROM run", [], |r| r.get(0))?;
            let mut outcome = Outcome::new(status);
            outcome.plan_verdict = verdict;
            runs::finish_run(tx, 40, None, run, outcome)?;
            Ok(())
        })
        .await
        .unwrap();
}

const CHECKS: &str = "SELECT COUNT(*) FROM run WHERE workflow_link = ''";
const PAUSED: &str = "SELECT COUNT(*) FROM workflow WHERE paused_at IS NOT NULL";

#[tokio::test]
async fn a_changed_plan_is_checked_before_work_goes_out() {
    let (_dir, store) = world(0).await;
    plan::name_a_plan(&store).await;
    add_validator(&store).await;
    run_engine(&store, 100).await;
    run_engine(&store, 200).await;
    assert_eq!(number(&store, CHECKS).await, 1);
    assert_eq!(number(&store, RUNS).await, 1);
    assert_eq!(state(&store).await.0, "pending");

    finish(&store, RunStatus::Succeeded, Some(PlanVerdict::Ok)).await;
    run_engine(&store, 300).await;
    assert_eq!(state(&store).await.0, "fired");
    assert_eq!(number(&store, RUNS).await, 2);
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM run r JOIN workflow w ON w.validated_plan = r.plan_version",
        )
        .await,
        2
    );

    // The same plan is not checked again.
    finish(&store, RunStatus::Succeeded, None).await;
    store
        .write(|tx| {
            tx.execute("UPDATE issue SET priority = priority", [])?;
            Ok(())
        })
        .await
        .unwrap();
    run_engine(&store, 400).await;
    assert_eq!(number(&store, CHECKS).await, 1);

    // A change asks again, and a check a restart interrupted is repeated.
    retitle(&store, "two").await;
    run_engine(&store, 500).await;
    assert_eq!(number(&store, CHECKS).await, 2);
    finish(&store, RunStatus::Interrupted, None).await;
    run_engine(&store, 600).await;
    assert_eq!(number(&store, CHECKS).await, 3);
    assert_eq!(number(&store, PAUSED).await, 0);

    let verdict = PlanVerdict::NeedsReplan("TRK-1 no longer fits, @bot".into());
    finish(&store, RunStatus::Succeeded, Some(verdict)).await;
    run_engine(&store, 700).await;
    assert_eq!(number(&store, PAUSED).await, 1);
    assert_eq!(number(&store, RUNS).await, 4);
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM comment c JOIN workflow_plan_comment p ON p.comment_id = c.id",
        )
        .await,
        1
    );
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM notification WHERE kind = 'workflow_paused' AND user_id = 1",
        )
        .await,
        1
    );
}

#[tokio::test]
async fn a_failed_check_takes_over_an_agents_pause_and_keeps_a_persons() {
    for by_agent in [true, false] {
        let (_dir, store) = world(0).await;
        plan::name_a_plan(&store).await;
        add_validator(&store).await;
        run_engine(&store, 100).await;
        store
            .write(move |tx| {
                tx.execute("UPDATE agent SET manage_workflows = 1", [])?;
                let actor = Principal {
                    user_id: if by_agent { 3 } else { 1 },
                    role: if by_agent { Role::Agent } else { Role::Owner },
                    scope: Scope::Write,
                };
                let request = workflows::PauseRequest {
                    reason: "wait".into(),
                    stop_runs: false,
                };
                workflows::pause(tx, 30, &actor, "TRK", "build", request)?;
                Ok(())
            })
            .await
            .unwrap();
        finish(&store, RunStatus::Succeeded, None).await;
        run_engine(&store, 200).await;
        let paused = store
            .read(|c| workflows::get_workflow(c, &owner(), "TRK", "build"))
            .await
            .unwrap()
            .paused
            .expect("paused");
        assert_eq!(paused.by_id, (!by_agent).then_some(1));
        assert_eq!(paused.reason.starts_with("automatic:"), by_agent);
    }
}

#[tokio::test]
async fn a_check_without_a_verdict_pauses() {
    let (_dir, store) = world(0).await;
    plan::name_a_plan(&store).await;
    add_validator(&store).await;
    run_engine(&store, 100).await;
    finish(&store, RunStatus::Succeeded, None).await;
    run_engine(&store, 200).await;
    assert_eq!(number(&store, PAUSED).await, 1);
    assert_eq!(number(&store, RUNS).await, 1);
}
