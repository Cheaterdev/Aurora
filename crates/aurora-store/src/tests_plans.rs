//! Ideas and plans: a new idea in a project without an idea column, what the
//! overview lists, and how a tree's tasks stand.

use crate::auth::{Principal, Role, Scope};
use crate::issues::{MoveTarget, NewIssue};
use crate::plans::{self, TaskState};
use crate::projects::StateType;
use crate::tests_support::{issues, projects, test_actor};
use crate::{Rejection, Store, StoreError};

async fn world() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(|tx| {
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_issue_type(tx, 1, "TRK", "Feature")?;
            projects::create_issue_type(tx, 1, "TRK", "Bug")?;
            Ok(())
        })
        .await
        .unwrap();
    (dir, store)
}

async fn add_idea(store: &Store, title: &str) -> Result<i64, StoreError> {
    let title = title.to_string();
    store
        .write(move |tx| {
            let actor = test_actor(tx);
            plans::add_idea(tx, 2, &actor, "TRK", &title, None).map(|made| made.issue.number)
        })
        .await
}

async fn subtask(store: &Store, parent: i64, state: StateType) {
    store
        .write(move |tx| {
            let column = projects::list_columns(tx, "TRK")?
                .into_iter()
                .find(|c| c.state_type == state)
                .map(|c| c.id);
            let kind = projects::list_issue_types(tx, "TRK")?[0].id;
            issues::create_issue(
                tx,
                3,
                "TRK",
                NewIssue {
                    title: "part".into(),
                    type_id: Some(kind),
                    column_id: column,
                    parent: Some(parent),
                    ..NewIssue::default()
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn overview(store: &Store) -> plans::Overview {
    store
        .read(|c| {
            let viewer = c.query_row("SELECT MIN(id) FROM user WHERE kind = 'human'", [], |r| {
                r.get(0)
            })?;
            plans::overview(c, 10, viewer, Some("TRK"))
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn the_first_idea_makes_the_column_before_the_others_once() {
    let (_dir, store) = world().await;
    add_idea(&store, "Gift cards").await.unwrap();
    add_idea(&store, "Saved baskets").await.unwrap();
    let columns = store
        .read(|c| crate::projects::list_columns(c, "TRK"))
        .await
        .unwrap();
    let ideas: Vec<_> = columns
        .iter()
        .filter(|c| c.state_type == StateType::Idea)
        .collect();
    assert_eq!(ideas.len(), 1);
    assert_eq!(columns[0].id, ideas[0].id);
    assert_eq!(ideas[0].name, "Idea");

    let listed = overview(&store).await;
    assert_eq!(listed.ideas.len(), 2);
    assert!(listed.plans.is_empty());
    assert_eq!(listed.ideas[0].card.title, "Saved baskets");
    assert!(listed.ideas[0].chat.is_none());
    assert!(listed.ideas[0].planner.is_some());
}

#[tokio::test]
async fn an_agent_adds_no_idea() {
    let (_dir, store) = world().await;
    let refused = store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (77, 'bot', 'agent', 'agent')",
                [],
            )?;
            let agent = Principal {
                user_id: 77,
                role: Role::Agent,
                scope: Scope::Write,
            };
            plans::add_idea(tx, 2, &agent, "TRK", "mine", None).map(|_| ())
        })
        .await;
    assert!(matches!(
        refused,
        Err(StoreError::Rejected(Rejection::Forbidden(_)))
    ));
}

#[tokio::test]
async fn an_approved_idea_is_listed_as_a_plan_with_its_tree() {
    let (_dir, store) = world().await;
    let top = add_idea(&store, "Checkout").await.unwrap();
    subtask(&store, top, StateType::Backlog).await;
    let part = top + 1;
    subtask(&store, part, StateType::Backlog).await;
    subtask(&store, top, StateType::Backlog).await;

    let listed = overview(&store).await;
    assert_eq!(listed.ideas.len(), 1);
    let tree: Vec<(i64, usize, TaskState)> = listed.ideas[0]
        .card
        .tasks
        .iter()
        .map(|t| (t.number, t.depth, t.state))
        .collect();
    let open = TaskState::NotStarted;
    assert_eq!(
        tree,
        [(part, 1, open), (part + 1, 2, open), (part + 2, 1, open)]
    );

    // The approval, then one part done.
    store
        .write(move |tx| {
            let actor = test_actor(tx);
            let columns = projects::list_columns(tx, "TRK")?;
            let of = |state| columns.iter().find(|c| c.state_type == state).map(|c| c.id);
            for (number, state) in [(top, StateType::Backlog), (part + 1, StateType::Completed)] {
                let target = MoveTarget {
                    column_id: of(state).unwrap_or_default(),
                    ..MoveTarget::default()
                };
                crate::issues::move_issue(tx, 5, &actor, "TRK", number, target)?;
            }
            Ok(())
        })
        .await
        .unwrap();

    let listed = overview(&store).await;
    assert!(listed.ideas.is_empty());
    let plan = &listed.plans[0];
    // The only task under the first part finished it, and so the plan started.
    assert_eq!((plan.number, plan.state_type), (top, StateType::Started));
    assert_eq!(plan.count(TaskState::Done), 2);
    assert_eq!(plan.count(TaskState::NotStarted), 1);
    assert_eq!(plan.check, Some(TaskState::NotStarted));
    assert_eq!(plan.cycle, None);
    assert_eq!(plan.cost.runs, 0);
}

#[tokio::test]
async fn the_open_cycle_marks_its_ideas_and_a_finished_idea_stays_with_its_project() {
    let (_dir, store) = world().await;
    let top = add_idea(&store, "Checkout").await.unwrap();
    subtask(&store, top, StateType::Backlog).await;
    subtask(&store, top, StateType::Backlog).await;
    let part = top + 1;
    let cycle = store
        .write(move |tx| {
            let actor = test_actor(tx);
            let new = crate::cycles::NewCycle {
                name: "Cycle 1".into(),
                ..Default::default()
            };
            let cycle = crate::cycles::create_cycle(tx, 4, &actor, "TRK", new)?;
            tx.execute(
                "INSERT INTO cycle_card (cycle_id, issue_id, added)
                 SELECT ?1, id, 4 FROM issue WHERE number = ?2",
                [cycle.id, part],
            )?;
            Ok(cycle.id)
        })
        .await
        .unwrap();
    // A planned cycle marks nothing.
    let listed = overview(&store).await;
    assert!(listed.cycles.is_empty());
    assert_eq!(listed.ideas[0].card.cycle, None);

    store
        .write(move |tx| {
            tx.execute("UPDATE cycle SET state = 'open' WHERE id = ?1", [cycle])?;
            Ok(())
        })
        .await
        .unwrap();
    let listed = overview(&store).await;
    let open = &listed.cycles[0];
    assert_eq!((open.id, open.done, open.total), (cycle, 0, 1));
    let card = &listed.ideas[0].card;
    assert_eq!(card.cycle.as_deref(), Some("Cycle 1"));
    let inside: Vec<bool> = card.tasks.iter().map(|t| t.in_cycle).collect();
    assert_eq!(inside, [true, false]);

    store
        .write(move |tx| {
            let actor = test_actor(tx);
            let columns = projects::list_columns(tx, "TRK")?;
            let of = |state| columns.iter().find(|c| c.state_type == state).map(|c| c.id);
            // Approved, built, then checked as a whole.
            for (number, state) in [
                (top, StateType::Backlog),
                (part, StateType::Completed),
                (part + 1, StateType::Completed),
                (top, StateType::Completed),
            ] {
                let target = MoveTarget {
                    column_id: of(state).unwrap_or_default(),
                    ..MoveTarget::default()
                };
                crate::issues::move_issue(tx, 5, &actor, "TRK", number, target)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    let listed = overview(&store).await;
    assert!(listed.ideas.is_empty() && listed.plans.is_empty());
    assert_eq!(listed.finished[0].number, top);
    assert_eq!(listed.finished[0].tasks.len(), 2);
    // Over all projects only what is open is listed.
    let all = store
        .read(|c| plans::overview(c, 10, 1, None))
        .await
        .unwrap();
    assert!(all.finished.is_empty() && all.plans.is_empty());
}
