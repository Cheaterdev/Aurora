//! The evaluation note of a delivered idea: who writes it, who confirms it, and
//! what the idea shows after delivery.

use rusqlite::Transaction;

use crate::auth::{Principal, Role};
use crate::idea_evaluation::{
    self, AfterDelivery, Evaluation, EvaluationStatus, NewEvaluation, Outcome, Verdict,
};
use crate::ideas::{self, AuthorKind, Stage, StageMove};
use crate::projects::{Rejection, StateType};
use crate::tests_idea_tracing::{deliver, idea, move_card};
use crate::tests_support::test_actor;
use crate::{Store, StoreError};

async fn as_role<T: Send + 'static>(
    store: &Store,
    role: Option<Role>,
    f: impl FnOnce(&Transaction<'_>, &Principal) -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    store
        .write(move |tx| {
            let mut actor = test_actor(tx);
            if let Some(role) = role {
                actor.role = role;
            }
            f(tx, &actor)
        })
        .await
}

fn note(text: &str, outcomes: Vec<Outcome>) -> NewEvaluation {
    NewEvaluation {
        note: text.into(),
        outcomes,
    }
}

fn verdict(requirement_id: i64, verdict: Verdict) -> Outcome {
    Outcome {
        requirement_id,
        verdict,
        remark: String::new(),
    }
}

async fn write(
    store: &Store,
    role: Option<Role>,
    new: NewEvaluation,
) -> Result<Evaluation, StoreError> {
    as_role(store, role, move |tx, actor| {
        idea_evaluation::write(tx, 40, actor, None, "TRK", 1, new)
    })
    .await
}

async fn confirm(store: &Store, role: Option<Role>, id: i64) -> Result<Evaluation, StoreError> {
    as_role(store, role, move |tx, actor| {
        idea_evaluation::confirm(tx, 50, actor, "TRK", 1, id)
    })
    .await
}

async fn events(store: &Store, kind: &'static str) -> i64 {
    store
        .read(move |c| {
            Ok(
                c.query_row("SELECT COUNT(*) FROM event WHERE kind = ?1", [kind], |r| {
                    r.get(0)
                })?,
            )
        })
        .await
        .unwrap()
}

fn rejected<T: std::fmt::Debug>(result: Result<T, StoreError>) -> Rejection {
    match result {
        Err(StoreError::Rejected(rejection)) => rejection,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn an_evaluation_waits_for_delivery_and_a_person_writes_it_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let [must, should] = deliver(&store).await;

    // Open cards: nothing to evaluate yet.
    let before = idea(&store).await.tracing;
    assert!(!before.delivered);
    assert_eq!(before.after_delivery, None);
    let early = write(&store, None, note("Too soon", Vec::new())).await;
    assert!(matches!(rejected(early), Rejection::Conflict(_)));

    for number in 1..=3 {
        move_card(&store, number, StateType::Completed).await;
    }
    let delivered = idea(&store).await;
    assert!(delivered.tracing.delivered);
    assert_eq!(delivered.idea.stage, Stage::InDelivery);
    assert_eq!(
        delivered.tracing.after_delivery,
        Some(AfterDelivery::AwaitingEvaluation)
    );

    // What the note is checked for.
    for bad in [
        note("  ", Vec::new()),
        note("Fine", vec![verdict(999, Verdict::Met)]),
        note(
            "Fine",
            vec![verdict(must, Verdict::Met), verdict(must, Verdict::NotMet)],
        ),
    ] {
        assert!(matches!(
            rejected(write(&store, None, bad).await),
            Rejection::Invalid(_)
        ));
    }
    // A person who is not an approver, and an agent outside a workflow run.
    for role in [Role::Member, Role::Agent] {
        let refused = write(&store, Some(role), note("Mine", Vec::new())).await;
        assert!(
            matches!(rejected(refused), Rejection::Forbidden(_)),
            "{role:?}"
        );
    }
    assert_eq!(events(&store, "idea.evaluation_written").await, 0);

    let outcomes = vec![
        verdict(must, Verdict::Met),
        Outcome {
            remark: "Only a percentage".into(),
            ..verdict(should, Verdict::PartlyMet)
        },
    ];
    let written = write(
        &store,
        None,
        note("Export works for every card.", outcomes.clone()),
    )
    .await
    .unwrap();
    assert_eq!(written.status, EvaluationStatus::Confirmed);
    assert_eq!(written.author_kind, AuthorKind::Person);
    assert_eq!(written.confirmed, Some(40));
    assert_eq!(written.outcomes, outcomes);
    assert_eq!(written.idea_version, delivered.idea.version);
    assert_eq!(events(&store, "idea.evaluation_written").await, 1);

    let after = idea(&store).await.tracing;
    assert_eq!(after.after_delivery, Some(AfterDelivery::Evaluated));
    assert_eq!(after.evaluation, Some(written.clone()));
    let listed = store
        .read(|c| idea_evaluation::list(c, "TRK", 1))
        .await
        .unwrap();
    assert_eq!(listed, [written]);

    // Confirming the idea done keeps its evaluation.
    as_role(&store, None, |tx, actor| {
        let done = StageMove {
            stage: Stage::Done,
            version: None,
        };
        ideas::move_stage(tx, 60, actor, "TRK", 1, done)
    })
    .await
    .unwrap();
    let done = idea(&store).await;
    assert_eq!(done.idea.stage, Stage::Done);
    assert_eq!(done.tracing.after_delivery, Some(AfterDelivery::Evaluated));
    store.close().await;
}

/// Stores a note as an agent's proposal would be stored.
async fn proposed(store: &Store, text: &'static str) -> i64 {
    store
        .write(move |tx| {
            let agent = test_actor(tx).user_id;
            tx.execute(
                "INSERT INTO idea_evaluation (idea_id, idea_version, note, outcomes_json,
                     author_kind, created, created_by)
                 VALUES (1, 3, ?1, '[]', 'assistant', 45, ?2)",
                rusqlite::params![text, agent],
            )?;
            Ok(tx.last_insert_rowid())
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_proposed_evaluation_is_confirmed_by_a_person_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    deliver(&store).await;
    for number in 1..=3 {
        move_card(&store, number, StateType::Completed).await;
    }
    let first = proposed(&store, "The agent's view").await;
    let waiting = idea(&store).await.tracing;
    assert_eq!(
        waiting.after_delivery,
        Some(AfterDelivery::EvaluationProposed)
    );
    assert_eq!(
        waiting.evaluation.map(|e| (e.status, e.author_kind)),
        Some((EvaluationStatus::Proposed, AuthorKind::Assistant))
    );

    for role in [Role::Agent, Role::Member] {
        let refused = confirm(&store, Some(role), first).await;
        assert!(
            matches!(rejected(refused), Rejection::Forbidden(_)),
            "{role:?}"
        );
    }
    assert!(matches!(
        rejected(confirm(&store, None, 999).await),
        Rejection::NotFound(_)
    ));

    let confirmed = confirm(&store, None, first).await.unwrap();
    assert_eq!(confirmed.status, EvaluationStatus::Confirmed);
    assert_eq!(confirmed.confirmed, Some(50));
    assert_eq!(confirmed.note, "The agent's view");
    // Again: the same answer and no second event.
    assert_eq!(confirm(&store, None, first).await.unwrap(), confirmed);
    assert_eq!(events(&store, "idea.evaluation_confirmed").await, 1);
    assert_eq!(
        idea(&store).await.tracing.after_delivery,
        Some(AfterDelivery::Evaluated)
    );

    // A later proposal makes the older note stale for confirming.
    let second = proposed(&store, "A second look").await;
    assert!(matches!(
        rejected(confirm(&store, None, first).await),
        Rejection::Conflict(_)
    ));
    // A person's own note replaces the proposal.
    let own = write(&store, None, note("My own view", Vec::new()))
        .await
        .unwrap();
    assert!(own.id > second);
    let listed: Vec<i64> = store
        .read(|c| idea_evaluation::list(c, "TRK", 1))
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.id)
        .collect();
    assert_eq!(listed, [own.id, second, first]);
    store.close().await;
}
