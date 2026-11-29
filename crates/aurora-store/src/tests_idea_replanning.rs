//! A change after the breakdown, a dropped idea with open cards, and a removal
//! that would uncover a requirement.

use rusqlite::Transaction;

use crate::auth::{Principal, Role};
use crate::idea_delivery;
use crate::idea_planning::{self, Breakdown, CardChange, CardRemoval, Coverage, Size, Task};
use crate::idea_replanning::{self, Change, OpenChoice, OpenTasks};
use crate::ideas::{self, IdeaDetail, NewIdea, NewRequirement, RequirementKind, Stage, StageMove};
use crate::intake::{self, SettingsPatch};
use crate::issues;
use crate::projects::{self, Rejection, StateType};
use crate::removal::{self, Choice, Runs, Step};
use crate::tests_support::projects::create_project;
use crate::tests_support::test_actor;
use crate::{Store, StoreError};

async fn write<T: Send + 'static>(
    store: &Store,
    f: impl FnOnce(&Transaction<'_>, &Principal) -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    store.write(move |tx| f(tx, &test_actor(tx))).await
}

fn task(key: &str) -> Task {
    Task {
        key: key.into(),
        title: format!("Task {key}"),
        goal: "A goal".into(),
        done_when: "It works".into(),
        size: Size::Small,
        depends_on: Vec::new(),
    }
}

fn covers(requirement_id: i64, tasks: &[&str]) -> Coverage {
    Coverage {
        requirement_id,
        tasks: tasks.iter().map(|k| k.to_string()).collect(),
    }
}

/// An idea in delivery whose two must requirements are covered by TRK-1 and
/// TRK-2. Returns the requirement ids.
async fn deliver(store: &Store) -> [i64; 2] {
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
        for (id, text) in ids.iter_mut().zip(["Exports cards", "Exports comments"]) {
            let new = NewRequirement {
                text: text.into(),
                kind: RequirementKind::Must,
                status: None,
            };
            *id = ideas::add_requirement(tx, 11, actor, "TRK", 1, new)?.id;
        }
        let approved = StageMove {
            stage: Stage::Approved,
            version: None,
        };
        ideas::move_stage(tx, 12, actor, "TRK", 1, approved)?;
        let breakdown = Breakdown {
            tasks: vec![task("cards"), task("comments")],
            coverage: vec![covers(ids[0], &["cards"]), covers(ids[1], &["comments"])],
            ..Breakdown::default()
        };
        let proposal = idea_planning::propose(tx, 13, actor, "TRK", 1, 3, breakdown)?;
        idea_delivery::accept(tx, 14, actor, "TRK", 1, proposal.id)?;
        Ok(ids)
    })
    .await
    .unwrap()
}

async fn idea(store: &Store) -> IdeaDetail {
    store.read(|c| ideas::get_idea(c, "TRK", 1)).await.unwrap()
}

async fn card(store: &Store, number: i64) -> issues::IssueDetail {
    store
        .read(move |c| issues::get_issue(c, "TRK", number))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_changed_requirement_reopens_planning_with_a_difference_to_accept() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let [cards, comments] = deliver(&store).await;
    assert!(idea(&store).await.tracing.difference.is_none());

    let added = write(&store, move |tx, actor| {
        let patch = ideas::RequirementPatch {
            text: Some("Exports cards as CSV".into()),
            kind: None,
            status: None,
        };
        ideas::update_requirement(tx, 20, actor, "TRK", 1, cards, patch)?;
        ideas::remove_requirement(tx, 21, actor, "TRK", 1, comments)?;
        let new = NewRequirement {
            text: "Exports labels".into(),
            kind: RequirementKind::Must,
            status: None,
        };
        Ok(ideas::add_requirement(tx, 22, actor, "TRK", 1, new)?.id)
    })
    .await
    .unwrap();

    let reopened = idea(&store).await;
    assert_eq!(reopened.idea.stage, Stage::Planning);
    let difference = reopened.tracing.difference.unwrap();
    assert_eq!((difference.from_version, difference.to_version), (3, 6));
    let changes: Vec<_> = difference
        .requirements
        .iter()
        .map(|c| (c.requirement_id, c.change, c.was_text.as_deref()))
        .collect();
    assert_eq!(
        changes,
        [
            (cards, Change::Changed, Some("Exports cards")),
            (comments, Change::Removed, None),
            (added, Change::Added, None),
        ]
    );
    let affected: Vec<_> = difference
        .affected
        .iter()
        .map(|t| (t.number, t.requirements.clone()))
        .collect();
    assert_eq!(affected, [(1, vec![cards]), (2, vec![comments])]);

    let proposal = write(&store, move |tx, actor| {
        let breakdown = Breakdown {
            tasks: vec![task("labels")],
            coverage: vec![covers(added, &["labels"])],
            changes: vec![CardChange {
                card: 1,
                title: Some("Write the CSV file".into()),
                goal: "Cards as CSV".into(),
                done_when: "A CSV file opens".into(),
            }],
            removals: vec![CardRemoval {
                card: 2,
                reason: "Comments are no longer exported".into(),
            }],
        };
        idea_planning::propose(tx, 23, actor, "TRK", 1, 6, breakdown)
    })
    .await
    .unwrap();
    assert!(proposal.problems.is_empty(), "{:?}", proposal.problems);
    // Nothing changes until a person accepts.
    assert_eq!(card(&store, 1).await.issue.title, "Task cards");
    assert!(card(&store, 2).await.removal.is_none());

    write(&store, move |tx, actor| {
        idea_delivery::accept(tx, 24, actor, "TRK", 1, proposal.id)
    })
    .await
    .unwrap();
    let delivered = idea(&store).await;
    assert_eq!(delivered.idea.stage, Stage::InDelivery);
    assert_eq!(delivered.idea.approved_version, Some(6));
    assert!(delivered.tracing.difference.is_none());
    assert_eq!(card(&store, 1).await.issue.title, "Write the CSV file");
    let removed = card(&store, 2).await;
    assert!(!removed.issue.archived);
    assert!(removed.removal.is_some(), "the gate holds the removal");
    let new = card(&store, 3).await;
    assert_eq!(new.serves[0].requirement_id, added);
    assert_eq!(new.issue.initiative_id, removed.issue.initiative_id);
    store.close().await;
}

#[tokio::test]
async fn a_dropped_idea_asks_about_its_open_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    deliver(&store).await;
    write(&store, |tx, actor| {
        let dropped = StageMove {
            stage: Stage::Dropped,
            version: None,
        };
        ideas::move_stage(tx, 20, actor, "TRK", 1, dropped)
    })
    .await
    .unwrap();
    let asked: Vec<i64> = idea(&store)
        .await
        .tracing
        .open_tasks
        .iter()
        .map(|t| t.number)
        .collect();
    assert_eq!(asked, [1, 2]);

    let decide = |choice, number: i64, agent: bool| {
        write(&store, move |tx, actor| {
            let mut actor = *actor;
            if agent {
                actor.role = Role::Agent;
            }
            let wanted = OpenTasks {
                choice,
                tasks: Some(vec![number]),
            };
            idea_replanning::decide_open_tasks(tx, 21, &actor, "TRK", 1, wanted)
        })
    };
    assert!(matches!(
        decide(OpenChoice::Keep, 1, true).await,
        Err(StoreError::Rejected(Rejection::Forbidden(_)))
    ));
    let after = decide(OpenChoice::Park, 1, false).await.unwrap();
    assert_eq!(after.tracing.open_tasks.len(), 1);
    let columns = store
        .read(|c| projects::list_columns(c, "TRK"))
        .await
        .unwrap();
    let parked = card(&store, 1).await.issue.column_id;
    assert!(
        columns
            .iter()
            .any(|c| c.id == parked && c.state_type == StateType::Backlog)
    );
    let after = decide(OpenChoice::Remove, 2, false).await.unwrap();
    assert!(after.tracing.open_tasks.is_empty());
    assert!(card(&store, 2).await.removal.is_some());
    store.close().await;
}

#[tokio::test]
async fn a_removal_review_names_the_requirement_it_would_uncover() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let [cards, _] = deliver(&store).await;
    let request = write(&store, |tx, actor| {
        let patch = SettingsPatch {
            review_removals: Some(true),
            ..SettingsPatch::default()
        };
        intake::set_settings(tx, 20, actor, "TRK", patch)?;
        let reason = "Not needed".into();
        removal::apply(tx, 21, actor, "TRK", 1, Step::Request { reason })?;
        let options = vec![Choice::CancelReconnect { runs: Runs::Wait }];
        removal::apply(tx, 22, actor, "TRK", 1, Step::Options(options))
    })
    .await
    .unwrap();
    let warnings = &request.options[0].warnings;
    let named = format!("leaves must requirement {cards} of idea 1 (\"Exports cards\") uncovered");
    assert!(warnings.contains(&named), "{warnings:?}");
    store.close().await;
}
