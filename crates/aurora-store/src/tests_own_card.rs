//! The card an agent works on: the agent states a result and never completes
//! it, and a finished card waits for a person.

use crate::auth::{Principal, Role, Scope};
use crate::completion::{self, Refusal, Settled};
use crate::issues::{self, MoveTarget};
use crate::outcome::{Refused, RunOutcome, Statement};
use crate::projects::{self, StateType};
use crate::runs::{Outcome, Run, RunStatus, get_run};
use crate::tests_0019::{finish, started, world};
use crate::{Store, agents};

async fn move_to(store: &Store, agent: i64, number: i64, state: StateType) -> Settled {
    store
        .write(move |tx| {
            let actor = Principal {
                user_id: agents::agent_config(tx, agent)?.user_id,
                role: Role::Agent,
                scope: Scope::Write,
            };
            let columns = projects::list_columns(tx, "TRK")?;
            let column = columns.iter().find(|c| c.state_type == state).unwrap().id;
            let target: MoveTarget =
                serde_json::from_value(serde_json::json!({ "column_id": column })).unwrap();
            completion::settle_move(tx, 12, &actor, "TRK", number, target, None, None)
        })
        .await
        .unwrap()
}

/// Ends a run on card `number` that began the work, with what the agent stated.
async fn end(store: &Store, agent: i64, number: i64, statement: Statement, refused: bool) -> Run {
    let run = started(store, agent, "TRK", number).await;
    move_to(store, agent, number, StateType::Started).await;
    let mut outcome = Outcome::new(RunStatus::Succeeded);
    outcome.statement = Some(statement);
    if refused {
        outcome.refused = vec![Refused {
            tool: "Write".into(),
            target: "a.txt".into(),
        }];
    }
    assert!(finish(store, run, 20, outcome).await);
    store.read(move |c| get_run(c, run)).await.unwrap().run
}

async fn waiting(store: &Store, number: i64) -> (StateType, bool) {
    store
        .read(move |c| {
            let issue = issues::get_issue(c, "TRK", number)?.issue;
            let columns = projects::list_columns(c, "TRK")?;
            let state = columns
                .iter()
                .find(|column| column.id == issue.column_id)
                .unwrap()
                .state_type;
            let ready = c.query_row(
                "SELECT EXISTS (SELECT 1 FROM issue_confirmation
                                WHERE issue_id = ?1 AND state = 'ready')",
                [issue.id],
                |row| row.get(0),
            )?;
            Ok((state, ready))
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn an_agent_cannot_complete_the_card_it_is_running_on() {
    let (_dir, store, agent, _) = world().await;
    started(&store, agent, "TRK", 1).await;
    move_to(&store, agent, 1, StateType::Started).await;
    let settled = move_to(&store, agent, 1, StateType::Completed).await;
    assert!(matches!(settled, Settled::Refused(Refusal::OwnCard)));
    assert_eq!(waiting(&store, 1).await, (StateType::Started, false));
    // Another card is not its own.
    let settled = move_to(&store, agent, 2, StateType::Completed).await;
    assert!(!matches!(settled, Settled::Refused(_)));
    store.close().await;
}

#[tokio::test]
async fn a_finished_statement_outweighs_a_refused_action_and_leaves_the_card_to_a_person() {
    let (_dir, store, agent, _) = world().await;
    let run = end(&store, agent, 1, Statement::Finished, true).await;
    assert_eq!(run.outcome, Some(RunOutcome::Success));
    assert_eq!(run.outcome_detail.unwrap()["result"], "finished");
    assert_eq!(waiting(&store, 1).await, (StateType::Started, true));
    store.close().await;
}

#[tokio::test]
async fn an_unfinished_or_missing_statement_is_recorded_as_not_finished() {
    let said = Statement::NotFinished("the file cannot be written".into());
    for (number, statement, why) in [
        (1, said, "the file cannot be written"),
        (2, Statement::Silent, "the agent stated no result"),
    ] {
        // A world each: the second try it queues goes first.
        let (_dir, store, agent, _) = world().await;
        let run = end(&store, agent, number, statement, false).await;
        assert_eq!(run.outcome, Some(RunOutcome::NeedsPerson));
        let detail = run.outcome_detail.unwrap();
        assert_eq!(detail["result"], "not_finished");
        assert_eq!(detail["why"], why);
        assert_eq!(waiting(&store, number).await, (StateType::Started, false));
        store.close().await;
    }
}

#[tokio::test]
async fn a_later_unfinished_run_withdraws_the_wait_for_a_person() {
    let (_dir, store, agent, _) = world().await;
    end(&store, agent, 1, Statement::Finished, false).await;
    let said = Statement::NotFinished("a check fails".into());
    end(&store, agent, 1, said, false).await;
    assert_eq!(waiting(&store, 1).await, (StateType::Started, false));
    store.close().await;
}
