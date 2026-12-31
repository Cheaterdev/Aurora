//! What follows a passed review: the project's completion check, the merge
//! into the base branch and Done. The rules are in
//! [`aurora_store::card_review`]; this does the slow parts. Every step is
//! safe to repeat, so a crash leaves a card that is picked up again.

use aurora_store::card_review::{self, Next, Passed};
use aurora_store::completion::CheckOutcome;
use aurora_store::integration::AttemptState;
use aurora_store::{Store, StoreError, now_millis};

use crate::completion::Checks;
use crate::gitwork::{self, Git, integrate};

pub(crate) async fn step(store: &Store, checks: &Checks) -> Result<(), StoreError> {
    for card in store.read(card_review::waiting).await? {
        finish(store, checks, card).await?;
    }
    Ok(())
}

async fn finish(store: &Store, checks: &Checks, card: Passed) -> Result<(), StoreError> {
    let asked = card.clone();
    let next = store
        .read(move |conn| card_review::next(conn, &asked))
        .await?;
    let (actor, check) = match next {
        Next::Person(why) => return person(store, &card, why).await,
        Next::Complete => return complete(store, card).await,
        Next::Merge { actor, check } => (actor, check),
    };
    if let Some(spec) = check {
        let Some(result) = checks.after_review(store, &spec).await else {
            return Ok(());
        };
        if result.outcome != CheckOutcome::Passed {
            let why = "the completion check did not pass";
            let detail = match result.outcome {
                CheckOutcome::NotStarted(reason) => format!("not started: {reason}"),
                _ => result.tail,
            };
            return failed(store, card, why, detail).await;
        }
    }
    let request = format!("card-review-{}", card.review_id);
    let answer = integrate::integrate(
        store,
        &Git::system(),
        actor,
        &card.project,
        card.number,
        &request,
        gitwork::TIMEOUT,
    )
    .await;
    let why = match answer {
        Ok(integrate::Answer::Recorded(attempt)) => match attempt.state {
            AttemptState::Integrated => return complete(store, card).await,
            AttemptState::Conflict => {
                let why = "the change does not merge: merge the base branch into the work and \
                           resolve the conflicts";
                return failed(store, card, why, attempt.files.join("\n")).await;
            }
            _ => attempt.message.unwrap_or_else(|| "the merge failed".into()),
        },
        Ok(integrate::Answer::Blocked(blocks)) => blocks
            .into_iter()
            .map(|held| held.block.reason)
            .collect::<Vec<_>>()
            .join("; "),
        Err(StoreError::Rejected(why)) => why.to_string(),
        Err(err) => return Err(err),
    };
    let why = format!("the review passed, but the change was not merged: {why}");
    person(store, &card, why).await
}

async fn person(store: &Store, card: &Passed, why: String) -> Result<(), StoreError> {
    let issue = card.issue_id;
    store
        .write(move |tx| card_review::to_person(tx, now_millis(), issue, &why))
        .await
}

async fn failed(
    store: &Store,
    card: Passed,
    what: &'static str,
    detail: String,
) -> Result<(), StoreError> {
    store
        .write(move |tx| card_review::failed_after_review(tx, now_millis(), &card, what, &detail))
        .await
}

async fn complete(store: &Store, card: Passed) -> Result<(), StoreError> {
    store
        .write(move |tx| card_review::complete(tx, now_millis(), &card))
        .await
}
