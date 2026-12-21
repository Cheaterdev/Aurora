//! An agent asked to review gets a run's trigger and a reviewer prompt, and
//! acts only on the reviews it was asked to do.

use crate::agents::{self, TriggerReason};
use crate::projects::Rejection;
use crate::review_comments::{self, NewReviewComment};
use crate::reviews::{self, Verdict};
use crate::tests_reviews::{MIA, REX, agent, ask, decide, events_of, member, open, owner, world};
use crate::{Store, StoreError};

async fn comment(store: &Store, by: crate::auth::Principal, review: i64) -> Result<(), StoreError> {
    store
        .write(move |tx| {
            review_comments::add(
                tx,
                200,
                &by,
                "AA",
                1,
                review,
                NewReviewComment {
                    body: "looks odd".into(),
                    ..NewReviewComment::default()
                },
            )
            .map(|_| ())
        })
        .await
}

fn forbidden(result: Result<(), StoreError>) {
    assert!(matches!(
        result,
        Err(StoreError::Rejected(Rejection::Forbidden(_)))
    ));
}

#[tokio::test]
async fn asking_a_registered_agent_triggers_a_review_run_and_nobody_else_does() {
    let w = world(None).await;
    let review = open(&w.store, owner()).await.unwrap();
    ask(&w.store, owner(), review.id, MIA).await.unwrap();
    ask(&w.store, owner(), review.id, REX).await.unwrap();
    ask(&w.store, owner(), review.id, w.bot).await.unwrap();

    let events = events_of(&w.store, "review.reviewer_requested").await;
    assert_eq!(events.len(), 3);
    let mut found = Vec::new();
    for event in events {
        let triggers = w
            .store
            .read(move |c| agents::triggers_for_event(c, &event))
            .await
            .unwrap();
        found.extend(triggers);
    }
    // A person and an agent with no registry row start nothing.
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].reason, TriggerReason::Review);
    assert_eq!(found[0].user_id, w.bot);
    assert_eq!(found[0].review, Some(review.id));
    assert_eq!(found[0].issue, "AA-1");
}

#[tokio::test]
async fn the_reviewer_prompt_names_the_review_and_limits_the_agent_to_it() {
    let w = world(None).await;
    let review = open(&w.store, owner()).await.unwrap();
    let id = review.id;
    let text = w
        .store
        .read(move |c| reviews::reviewer_prompt(c, id))
        .await
        .unwrap();
    assert!(text.contains(&format!("review {id}")), "{text}");
    assert!(text.contains("AA-1"), "{text}");
    assert!(text.contains("Act only on review"), "{text}");
    let missing = w
        .store
        .read(|c| reviews::reviewer_prompt(c, 9999))
        .await
        .unwrap_err();
    assert!(matches!(
        missing,
        StoreError::Rejected(Rejection::NotFound(_))
    ));
}

#[tokio::test]
async fn an_agent_not_asked_cannot_comment_or_decide_but_one_asked_can() {
    let w = world(None).await;
    let review = open(&w.store, owner()).await.unwrap();
    forbidden(comment(&w.store, agent(REX), review.id).await);
    forbidden(
        decide(&w.store, agent(REX), review.id, Verdict::Approve)
            .await
            .map(|_| ()),
    );
    assert_eq!(
        crate::tests_reviews::count(&w.store, "SELECT COUNT(*) FROM review_decision").await,
        0
    );

    ask(&w.store, owner(), review.id, REX).await.unwrap();
    comment(&w.store, agent(REX), review.id).await.unwrap();
    let after = decide(&w.store, agent(REX), review.id, Verdict::RequestChanges)
        .await
        .unwrap();
    assert_eq!(after.decisions[0].actor_kind, reviews::ActorKind::Agent);
    // People are not held to the request by this rule.
    comment(&w.store, member(MIA), review.id).await.unwrap();
}

#[tokio::test]
async fn the_agent_that_made_the_revision_may_answer_comments_on_it() {
    let w = world(None).await;
    let review = open(&w.store, owner()).await.unwrap();
    comment(&w.store, agent(w.bot), review.id).await.unwrap();
}
