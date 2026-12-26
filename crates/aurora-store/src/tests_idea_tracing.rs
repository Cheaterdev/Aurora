//! Coverage in both directions, progress, the done offer and its confirmation.

use rusqlite::Transaction;

use crate::auth::{Principal, Role};
use crate::idea_delivery;
use crate::idea_planning::{self, Breakdown, Coverage, Size, Task};
use crate::idea_tracing::{Progress, TaskState};
use crate::ideas::{self, IdeaDetail, NewIdea, NewRequirement, RequirementKind, Stage, StageMove};
use crate::issues::{self, MoveTarget};
use crate::projects::{self, Rejection, StateType};
use crate::tests_support::projects::create_project;
use crate::tests_support::test_actor;
use crate::{Store, StoreError};

async fn write<T: Send + 'static>(
    store: &Store,
    f: impl FnOnce(&Transaction<'_>, &Principal) -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    store.write(move |tx| f(tx, &test_actor(tx))).await
}

/// An idea in delivery with a must requirement covered by the cards TRK-1 and
/// TRK-2 and a should requirement covered by TRK-3. Returns the two ids.
pub(super) async fn deliver(store: &Store) -> [i64; 2] {
    write(store, |tx, actor| {
        create_project(tx, 1, "TRK", "Tracker", None)?;
        projects::create_issue_type(tx, 1, actor, "TRK", "Task")?;
        tx.execute(
            "UPDATE user SET role = 'owner' WHERE id = ?1",
            [actor.user_id],
        )?;
        let new = NewIdea {
            title: "Export".into(),
            body: None,
        };
        ideas::create_idea(tx, 10, actor, "TRK", new)?;
        let mut ids = [0; 2];
        for (id, (text, kind)) in ids.iter_mut().zip([
            ("Exports every card", RequirementKind::Must),
            ("Shows progress", RequirementKind::Should),
        ]) {
            let new = NewRequirement {
                text: text.into(),
                kind,
                status: None,
            };
            *id = ideas::add_requirement(tx, 11, actor, "TRK", 1, new)?.id;
        }
        let approved = StageMove {
            stage: Stage::Approved,
            version: None,
        };
        ideas::move_stage(tx, 12, actor, "TRK", 1, approved)?;
        let task = |key: &str| Task {
            key: key.into(),
            title: format!("Task {key}"),
            goal: "A goal".into(),
            done_when: "It works".into(),
            size: Size::Small,
            team: "test actor".into(),
            depends_on: Vec::new(),
        };
        let covers = |requirement_id: i64, tasks: &[&str]| Coverage {
            requirement_id,
            tasks: tasks.iter().map(|k| k.to_string()).collect(),
        };
        let breakdown = Breakdown {
            tasks: vec![task("read"), task("write"), task("bar")],
            coverage: vec![covers(ids[0], &["read", "write"]), covers(ids[1], &["bar"])],
            ..Breakdown::default()
        };
        let proposal = idea_planning::propose(tx, 13, actor, "TRK", 1, 3, breakdown)?;
        idea_delivery::accept(tx, 14, actor, "TRK", 1, proposal.id)?;
        Ok(ids)
    })
    .await
    .unwrap()
}

pub(super) async fn move_card(store: &Store, number: i64, state: StateType) {
    write(store, move |tx, actor| {
        let column_id = projects::list_columns(tx, "TRK")?
            .into_iter()
            .find(|c| c.state_type == state)
            .map(|c| c.id)
            .ok_or_else(|| projects::not_found("column"))?;
        let target = MoveTarget {
            column_id,
            before: None,
            after: None,
            position: None,
            skip_reason: None,
        };
        issues::move_issue(tx, 20, actor, "TRK", number, target)
    })
    .await
    .unwrap();
}

pub(super) async fn idea(store: &Store) -> IdeaDetail {
    store.read(|c| ideas::get_idea(c, "TRK", 1)).await.unwrap()
}

async fn confirm(store: &Store, agent: bool) -> Result<IdeaDetail, StoreError> {
    write(store, move |tx, actor| {
        let mut actor = *actor;
        if agent {
            actor.role = Role::Agent;
        }
        let done = StageMove {
            stage: Stage::Done,
            version: None,
        };
        ideas::move_stage(tx, 30, &actor, "TRK", 1, done)
    })
    .await
}

/// The cards of each requirement, as (identifier, state).
fn covering(detail: &IdeaDetail) -> Vec<Vec<(&str, TaskState)>> {
    detail
        .tracing
        .coverage
        .iter()
        .map(|c| {
            c.tasks
                .iter()
                .map(|t| (t.issue.as_str(), t.state))
                .collect()
        })
        .collect()
}

#[tokio::test]
async fn coverage_reads_in_both_directions() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let [must, should] = deliver(&store).await;
    move_card(&store, 1, StateType::Completed).await;

    let detail = idea(&store).await;
    let ids: Vec<i64> = detail
        .tracing
        .coverage
        .iter()
        .map(|c| c.requirement_id)
        .collect();
    assert_eq!(ids, [must, should]);
    assert_eq!(
        covering(&detail),
        [
            vec![("TRK-1", TaskState::Finished), ("TRK-2", TaskState::Open)],
            vec![("TRK-3", TaskState::Open)],
        ]
    );
    for (number, requirement) in [(1, must), (3, should)] {
        let card = store
            .read(move |c| issues::get_issue(c, "TRK", number))
            .await
            .unwrap();
        let serves: Vec<_> = card
            .serves
            .iter()
            .map(|s| (s.idea, s.requirement_id, s.idea_version))
            .collect();
        assert_eq!(serves, [(1, requirement, 3)]);
    }
    store.close().await;
}

#[tokio::test]
async fn the_idea_is_offered_once_the_musts_are_finished_and_a_person_confirms() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    deliver(&store).await;
    let start = Progress {
        requirements: 2,
        covered: 2,
        finished: 0,
        must: 1,
        must_finished: 0,
        tasks: 3,
        tasks_finished: 0,
    };
    assert_eq!(idea(&store).await.tracing.progress, start);

    move_card(&store, 1, StateType::Completed).await;
    let half = idea(&store).await.tracing;
    assert!(!half.offered_done);
    assert_eq!(half.progress.tasks_finished, 1);
    assert!(matches!(
        confirm(&store, false).await,
        Err(StoreError::Rejected(Rejection::Conflict(_)))
    ));

    // A canceled card covers nothing and is not counted.
    move_card(&store, 2, StateType::Canceled).await;
    let offered = idea(&store).await;
    assert!(offered.tracing.offered_done);
    assert_eq!(
        offered.tracing.progress,
        Progress {
            finished: 1,
            must_finished: 1,
            tasks: 2,
            tasks_finished: 1,
            ..start
        }
    );
    assert_eq!(offered.idea.stage, Stage::InDelivery);

    // Without any card left in the plan the must requirement is uncovered.
    move_card(&store, 1, StateType::Canceled).await;
    let uncovered = idea(&store).await.tracing;
    assert!(!uncovered.offered_done && !uncovered.coverage[0].covered);
    move_card(&store, 1, StateType::Completed).await;

    assert!(matches!(
        confirm(&store, true).await,
        Err(StoreError::Rejected(Rejection::Forbidden(_)))
    ));
    let done = confirm(&store, false).await.unwrap();
    assert_eq!(done.idea.stage, Stage::Done);
    assert!(!done.tracing.offered_done);
    store.close().await;
}
