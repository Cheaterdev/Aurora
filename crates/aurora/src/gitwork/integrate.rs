//! Integrating a task's change into the project's base branch: the store's
//! request ([`aurora_store::integration`]) around the provider's
//! [`Provider::integrate`]. A person or a coordinator asks for it through the
//! API; Aurora calls [`integrate`] itself only after a card passed its review.
//!
//! 1. [`aurora_store::integration::begin`] asks the gates and records the
//!    attempt as `pending` under the request id (or answers a repeat).
//! 2. The provider reads the base branch's revision and joins the change's
//!    newest revision into it in one compare-and-swap step; a branch that
//!    moved in between is read again (at most [`ATTEMPTS`] times).
//! 3. [`aurora_store::integration::finish`] records the outcome with its
//!    events.
//!
//! A crash between 2 and 3 leaves the attempt `pending` and the branch at
//! its old or new revision; the same request again finishes it, because the
//! provider answers a repeat with the branch's revision once it holds the
//! work.

use std::path::Path;
use std::time::Duration;

use aurora_exec::vcs::{ErrorKind, Integration};
use aurora_store::auth::Principal;
use aurora_store::failpoints::{self, Point};
use aurora_store::gates::Blocked;
use aurora_store::integration::{self, Attempt, AttemptState, Begun, Outcome, Plan};
use aurora_store::request_log::{self, Reply, RequestKey, Run};
use aurora_store::{Store, StoreError, now_millis};

use super::{Provider, RevisionId, scrub};

/// How many times a base branch that moved meanwhile is read again.
pub const ATTEMPTS: usize = 3;

/// What became of a request to integrate.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    /// The attempt as recorded: integrated, at a conflict, or failed (its
    /// message says why; the same request id tries again).
    Recorded(Attempt),
    /// A gate blocks it; nothing changed.
    Blocked(Vec<Blocked>),
}

/// Integrates the change of the task `key`-`number` for `actor`, under
/// `request_id`, with `limit` for each provider call. Errors are the store's
/// refusals (no change, a bad request id, no repository, a change no longer
/// worked on); what the provider says is recorded in the attempt instead.
pub async fn integrate<P: Provider>(
    store: &Store,
    provider: &P,
    actor: Principal,
    key: &str,
    number: i64,
    request_id: &str,
    limit: Duration,
) -> Result<Answer, StoreError> {
    let key = key.to_string();
    let request = request_id.to_string();
    let begun = store
        .write(move |tx| integration::begin(tx, now_millis(), &actor, &key, number, &request))
        .await?;
    let plan = match begun {
        Begun::Done(attempt) => return Ok(Answer::Recorded(attempt)),
        Begun::Blocked(blocks) => return Ok(Answer::Blocked(blocks)),
        Begun::Go(plan) => plan,
    };
    let outcome = ask(provider, &plan, limit).await;
    failpoints::hit(Point::IntegrationAfterProvider);
    let id = plan.attempt.id;
    let attempt = store
        .write(move |tx| integration::finish(tx, now_millis(), Some(actor.user_id), id, outcome))
        .await?;
    if attempt.state == AttemptState::Integrated {
        crate::copies::sweep(store, provider, &crate::transcript::data_dir(store)).await;
    }
    Ok(Answer::Recorded(attempt))
}

/// How long a page waits to learn whether the base branch is checked out.
const LOOK_LIMIT: Duration = Duration::from_secs(5);

/// The warning a page shows before the first attempt, when integrating into
/// `target` (`None`: the repository's default branch) would be refused
/// because it is checked out. `None` otherwise, and when that cannot be told:
/// the attempt itself still checks.
pub async fn checked_out_warning<P: Provider>(
    provider: &P,
    repo: &str,
    target: Option<&str>,
) -> Option<String> {
    let branch = provider
        .checked_out_line(Path::new(repo), target, LOOK_LIMIT)
        .await
        .ok()
        .flatten()?;
    Some(format!(
        "Integrate will be refused: the base branch {branch} is checked out in the repository on \
         this server. Before integrating, check out another branch in that folder (or run \
         git checkout --detach there), or give the project a separate clone that does not have \
         {branch} checked out."
    ))
}

/// What a caller answers for an [`Answer`]: the body the request log keeps
/// for a repeat. A success, or a refusal marked [`Reply::kept`], is recorded
/// under the request id; anything else (a failed attempt) is not, so the
/// same request id tries again.
pub type Render = fn(&Answer) -> Result<Reply, StoreError>;

/// What [`begin_logged`] found.
enum Step {
    Answered(Run),
    Go(Plan),
}

/// [`integrate`] for a caller with a request id of the request log (the API,
/// MCP and the page), with the usual time limit for each provider call: the
/// id is the attempt's request id too. The same
/// request again gets the first answer and changes nothing, a blocked one
/// included (its refusal is recorded with the gate's decision, in one
/// transaction); the same id with another request is refused by the log.
/// Unlike [`integrate`], working copies are cleaned up after the answer.
pub async fn integrate_logged<P: Provider + Clone + 'static>(
    store: &Store,
    provider: &P,
    actor: Principal,
    key: &str,
    number: i64,
    request: RequestKey,
    render: Render,
) -> Result<Run, StoreError> {
    let plan = match begin_logged(store, actor, key, number, request.clone(), render).await? {
        Step::Answered(run) => return Ok(run),
        Step::Go(plan) => plan,
    };
    let outcome = ask(provider, &plan, super::TIMEOUT).await;
    failpoints::hit(Point::IntegrationAfterProvider);
    let id = plan.attempt.id;
    let now = now_millis();
    let retention = store.request_retention();
    let integrated = matches!(outcome, Outcome::Integrated(_));
    let run = store
        .write(move |tx| {
            request_log::run(tx, Some(&request), now, retention, || {
                let attempt = integration::finish(tx, now, Some(actor.user_id), id, outcome)?;
                render(&Answer::Recorded(attempt))
            })
        })
        .await?;
    if integrated {
        // A large build folder takes a while to delete: nobody waits for it.
        let (store, provider) = (store.clone(), provider.clone());
        tokio::spawn(async move {
            let dir = crate::transcript::data_dir(&store);
            crate::copies::sweep(&store, &provider, &dir).await;
        });
    }
    Ok(run)
}

async fn begin_logged(
    store: &Store,
    actor: Principal,
    key: &str,
    number: i64,
    request: RequestKey,
    render: Render,
) -> Result<Step, StoreError> {
    let key = key.to_string();
    let now = now_millis();
    let retention = store.request_retention();
    store
        .write(move |tx| {
            if let Some(replayed) = request_log::claim(tx, &request, now, retention)? {
                return Ok(Step::Answered(Run::Replayed(replayed)));
            }
            let answer = match integration::begin(tx, now, &actor, &key, number, request.id())? {
                Begun::Go(plan) => return Ok(Step::Go(plan)),
                Begun::Done(attempt) => Answer::Recorded(attempt),
                Begun::Blocked(blocks) => Answer::Blocked(blocks),
            };
            let reply = render(&answer)?;
            if (200..300).contains(&reply.status) || reply.keep {
                request_log::record(tx, &request, now, &reply)?;
            }
            Ok(Step::Answered(Run::Fresh(reply)))
        })
        .await
}

/// The provider's answer to `plan`, with every message scrubbed of the
/// repository's folder (agents read attempts).
async fn ask<P: Provider>(provider: &P, plan: &Plan, limit: Duration) -> Outcome {
    let repo = Path::new(&plan.repo);
    let failed = |message: &str| Outcome::Failed(scrub(message, &plan.repo));
    let revision = match RevisionId::new(plan.attempt.revision.clone()) {
        Ok(revision) => revision,
        Err(err) => return failed(&err.message),
    };
    let target = plan.attempt.target.as_str();
    let mut left_out = Vec::new();
    for earlier in &plan.earlier {
        let held = match RevisionId::new(earlier.clone()) {
            Ok(earlier) => provider.contains(repo, &revision, &earlier, limit).await,
            Err(err) => Err(err),
        };
        match held {
            Ok(true) => {}
            Ok(false) => left_out.push(earlier.get(..12).unwrap_or(earlier)),
            Err(err) => return failed(&err.message),
        }
    }
    if !left_out.is_empty() {
        let shown = left_out[..left_out.len().min(5)].join(" ");
        return failed(&format!(
            "the revision {} does not contain {} earlier revision(s) of this change ({shown}), \
             so integrating it would drop that work. Run the card again and have the agent merge \
             them (git merge), or record that they are left out on purpose (git merge -s ours), \
             then integrate the new revision",
            revision.as_str().get(..12).unwrap_or(revision.as_str()),
            left_out.len(),
        ));
    }
    for _ in 0..ATTEMPTS {
        let expected = match provider.tip(repo, target, limit).await {
            Ok(tip) => tip,
            Err(err) => return failed(&err.message),
        };
        match provider
            .integrate(repo, target, &expected, &revision, limit)
            .await
        {
            Ok(Integration::Integrated(result)) => return Outcome::Integrated(result.to_string()),
            Ok(Integration::Conflicts(conflicts)) => {
                return Outcome::Conflicts(conflicts.into_iter().flat_map(|c| c.files).collect());
            }
            Err(err) if err.kind == ErrorKind::Stale => continue,
            Err(err) => return failed(&err.message),
        }
    }
    failed(&format!(
        "the branch {target} kept moving while integrating; try again"
    ))
}

#[cfg(test)]
mod tests;
