//! The proposal state: a planner's tasks move the idea there, it holds them,
//! and only a person approves.

use crate::auth::{Principal, Role, Scope};
use crate::issues::{self, MoveTarget, NewIssue};
use crate::projects::{self, StateType};
use crate::tests_support::projects::{create_issue_type, create_project};
use crate::tests_support::test_actor;
use crate::{Store, StoreError, idea_state, invariants, plans};

fn planner() -> Principal {
    Principal {
        user_id: 77,
        role: Role::Agent,
        scope: Scope::Write,
    }
}

#[tokio::test]
async fn a_planners_task_makes_the_idea_a_proposal_that_only_a_person_approves() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(|tx| {
            let person = test_actor(tx);
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (77, 'planner', 'agent', 'agent')",
                [],
            )?;
            create_project(tx, 1, "TRK", "Tracker", None)?;
            create_issue_type(tx, 1, "TRK", "Task")?;
            plans::add_idea(tx, 2, &person, "TRK", "idea", None)?;
            issues::create_issue(
                tx,
                3,
                &planner(),
                "TRK",
                NewIssue {
                    title: "task".into(),
                    parent: Some(1),
                    ..NewIssue::default()
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let columns = store
        .read(|c| projects::list_columns(c, "TRK"))
        .await
        .unwrap();
    let states: Vec<StateType> = columns.iter().map(|c| c.state_type).take(2).collect();
    assert_eq!(states, [StateType::Idea, StateType::Proposal]);
    let of = |state| columns.iter().find(|c| c.state_type == state).unwrap().id;
    let (proposal, backlog, started) = (
        of(StateType::Proposal),
        of(StateType::Backlog),
        of(StateType::Started),
    );
    let card = store
        .read(|c| issues::get_issue(c, "TRK", 1))
        .await
        .unwrap();
    assert_eq!(card.issue.column_id, proposal);

    let why = store
        .read(|c| idea_state::refusal(c, 2))
        .await
        .unwrap()
        .unwrap();
    assert!(why.starts_with("TRK-1 is a proposal"), "{why}");

    let move_to = |actor: Option<Principal>, number: i64, column_id: i64| {
        store.write(move |tx| {
            let actor = actor.unwrap_or_else(|| test_actor(tx));
            let target = MoveTarget {
                column_id,
                ..MoveTarget::default()
            };
            issues::move_issue(tx, 4, &actor, "TRK", number, target)
        })
    };
    assert!(matches!(
        move_to(Some(planner()), 1, backlog).await,
        Err(StoreError::Rejected(_))
    ));
    assert!(move_to(None, 2, started).await.is_err());
    move_to(None, 1, backlog).await.unwrap();
    move_to(None, 2, started).await.unwrap();

    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
}
