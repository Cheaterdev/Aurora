//! Planning on an approved idea: questions, answers and the stored proposal.

use rusqlite::Transaction;

use crate::auth::Principal;
use crate::events::{self, EventFilter};
use crate::idea_planning::{self, Breakdown, Coverage, Size, Task};
use crate::ideas::{
    self, NewIdea, NewRequirement, RequirementKind, RequirementPatch, RequirementStatus, Stage,
    StageMove,
};
use crate::projects::Rejection;
use crate::tests_support::projects::create_project;
use crate::tests_support::test_actor;
use crate::{Store, StoreError, notifications};

async fn write<T: Send + 'static>(
    store: &Store,
    f: impl FnOnce(&Transaction<'_>, &Principal) -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    store.write(move |tx| f(tx, &test_actor(tx))).await
}

/// Project TRK with one idea that has a must requirement, and its id.
async fn seed(store: &Store) -> i64 {
    write(store, |tx, actor| {
        create_project(tx, 1, "TRK", "Tracker", None)?;
        // The test actor's row has no owner role of its own.
        tx.execute(
            "UPDATE user SET role = 'owner' WHERE id = ?1",
            [actor.user_id],
        )?;
        let new = NewIdea {
            title: "Export".into(),
            body: None,
        };
        ideas::create_idea(tx, 10, actor, "TRK", new)?;
        let must = NewRequirement {
            text: "Exports every card".into(),
            kind: RequirementKind::Must,
            status: None,
        };
        Ok(ideas::add_requirement(tx, 11, actor, "TRK", 1, must)?.id)
    })
    .await
    .unwrap()
}

async fn approve(store: &Store) {
    write(store, |tx, actor| {
        let wanted = StageMove {
            stage: Stage::Approved,
            version: None,
        };
        ideas::move_stage(tx, 12, actor, "TRK", 1, wanted)
    })
    .await
    .unwrap();
}

async fn stage_and_version(store: &Store) -> (Stage, i64) {
    let idea = store
        .read(|c| ideas::get_idea(c, "TRK", 1))
        .await
        .unwrap()
        .idea;
    (idea.stage, idea.version)
}

async fn ask(store: &Store, version: i64, questions: &[&str]) -> Result<Vec<i64>, StoreError> {
    let questions: Vec<String> = questions.iter().map(|q| q.to_string()).collect();
    write(store, move |tx, actor| {
        let idea = idea_planning::ask(tx, 20, actor, "TRK", 1, version, &questions)?;
        Ok(idea
            .requirements
            .iter()
            .filter(|r| r.kind == RequirementKind::Question)
            .map(|r| r.id)
            .collect())
    })
    .await
}

async fn answer(store: &Store, id: i64) {
    write(store, move |tx, actor| {
        let patch = RequirementPatch {
            text: Some("Which format? CSV.".into()),
            status: Some(RequirementStatus::Answered),
            ..RequirementPatch::default()
        };
        ideas::update_requirement(tx, 21, actor, "TRK", 1, id, patch)
    })
    .await
    .unwrap();
}

fn breakdown(requirement_id: i64) -> Breakdown {
    let task = |key: &str, depends_on: &[&str]| Task {
        key: key.into(),
        title: format!("Task {key}"),
        goal: "A goal".into(),
        done_when: "It works".into(),
        size: Size::Small,
        depends_on: depends_on.iter().map(|k| k.to_string()).collect(),
    };
    Breakdown {
        tasks: vec![task("read", &[]), task("write", &["read"])],
        coverage: vec![Coverage {
            requirement_id,
            tasks: vec!["write".into()],
        }],
    }
}

async fn propose(store: &Store, version: i64, wanted: Breakdown) -> Result<i64, StoreError> {
    write(store, move |tx, actor| {
        Ok(idea_planning::propose(tx, 30, actor, "TRK", 1, version, wanted)?.id)
    })
    .await
}

fn is_conflict<T>(result: &Result<T, StoreError>) -> bool {
    matches!(result, Err(StoreError::Rejected(Rejection::Conflict(_))))
}

fn is_invalid<T>(result: &Result<T, StoreError>) -> bool {
    matches!(result, Err(StoreError::Rejected(Rejection::Invalid(_))))
}

#[tokio::test]
async fn questions_wait_for_every_answer_and_notify_the_owner() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let must = seed(&store).await;
    assert!(is_conflict(&ask(&store, 2, &["Which format?"]).await));
    approve(&store).await;
    assert!(is_conflict(&ask(&store, 1, &["Which format?"]).await));
    assert!(is_invalid(&ask(&store, 2, &[]).await));
    // A refused question leaves the ones before it behind neither.
    assert!(is_invalid(&ask(&store, 2, &["Which format?", " "]).await));
    assert_eq!(stage_and_version(&store).await, (Stage::Approved, 2));

    let ids = ask(&store, 2, &["Which format?", "How often?"])
        .await
        .unwrap();
    assert_eq!(stage_and_version(&store).await, (Stage::NeedsAnswers, 4));
    assert!(is_conflict(&propose(&store, 4, breakdown(must)).await));
    let told = store
        .read(|c| {
            let owner: i64 = c.query_row(
                "SELECT id FROM user WHERE role = 'owner' ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )?;
            notifications::list(c, owner)
        })
        .await
        .unwrap();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].kind, "idea_questions");
    assert!(told[0].reason.as_deref().unwrap().contains("idea 1 of TRK"));

    answer(&store, ids[0]).await;
    assert_eq!(stage_and_version(&store).await.0, Stage::NeedsAnswers);
    answer(&store, ids[1]).await;
    assert_eq!(stage_and_version(&store).await, (Stage::Planning, 6));
    let kinds: Vec<String> = store
        .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    let count = |wanted: &str| kinds.iter().filter(|k| *k == wanted).count();
    assert_eq!(count("idea.questions_asked"), 1);
    assert_eq!(count("idea.answered"), 1);
}

#[tokio::test]
async fn a_proposal_is_stored_with_the_version_it_was_made_from() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = Store::open(&path).unwrap();
    let must = seed(&store).await;
    assert!(is_conflict(&propose(&store, 2, breakdown(must)).await));
    approve(&store).await;
    assert!(is_conflict(&propose(&store, 1, breakdown(must)).await));

    let mut unknown_task = breakdown(must);
    unknown_task.tasks[1].depends_on = vec!["gone".into()];
    let mut twice = breakdown(must);
    twice.tasks[1].key = "read".into();
    for wrong in [unknown_task, twice, breakdown(must + 100)] {
        assert!(is_invalid(&propose(&store, 2, wrong).await));
    }
    assert_eq!(stage_and_version(&store).await.0, Stage::Approved);

    let first = propose(&store, 2, breakdown(must)).await.unwrap();
    let mut changed = breakdown(must);
    changed.tasks[0].size = Size::Large;
    let second = propose(&store, 2, changed.clone()).await.unwrap();
    assert!(second > first);
    assert_eq!(
        stage_and_version(&store).await,
        (Stage::BreakdownProposed, 2)
    );
    store.close().await;

    let store = Store::open(&path).unwrap();
    let current = store
        .read(|c| idea_planning::current_proposal(c, "TRK", 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((current.id, current.idea_version), (second, 2));
    assert_eq!(current.breakdown, changed);
}
