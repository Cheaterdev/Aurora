//! The completion policy at work: an agent's move into a completed column is
//! decided by the project's rules, which may need a build check run on this
//! machine.
//!
//! The check is slow, so it runs outside the writer: the move is planned from a
//! read, the check runs (contained like an agent's process, killed whole on
//! timeout or shutdown), and one short transaction then re-decides and writes
//! the move or the refusal (`aurora_store::completion::settle_move`). A crash
//! while a check runs leaves nothing written. A request id is looked at before
//! a check starts, so a repeat does not run it again; the refusal is recorded
//! under the id like a success.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use aurora_store::auth::Principal;
use aurora_store::completion::{
    self, CheckOutcome, CheckResult, CheckSpec, Evidence, MAX_OUTPUT_TAIL_BYTES, Plan, Settled,
};
use aurora_store::issues::{IssueDetail, MoveTarget};
use aurora_store::request_log::{self, Reply, RequestKey, Run};
use aurora_store::{Rejection, Store, StoreError, now_millis};
use serde_json::json;
use tokio::process::Command;
use tokio::sync::{Semaphore, watch};

use crate::contained::{self, End};
use crate::runner;

/// How many checks run at once unless told otherwise.
pub const DEFAULT_CONCURRENT_CHECKS: usize = 2;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The checks of a server: at most one per issue, at most a few at once.
#[derive(Clone)]
pub struct Checks {
    inner: Arc<Inner>,
}

struct Inner {
    slots: Semaphore,
    busy: Mutex<HashSet<(String, i64)>>,
    stop: watch::Sender<bool>,
    stopping: AtomicBool,
}

impl Default for Checks {
    fn default() -> Self {
        Checks::new(DEFAULT_CONCURRENT_CHECKS)
    }
}

/// A check for one issue is running; dropping this lets the next one start.
struct IssueClaim {
    inner: Arc<Inner>,
    issue: (String, i64),
}

impl Drop for IssueClaim {
    fn drop(&mut self) {
        lock(&self.inner.busy).remove(&self.issue);
    }
}

/// The server is stopping; the request can be repeated against the next one.
struct Stopped;

impl Checks {
    pub fn new(concurrent: usize) -> Checks {
        let (stop, _) = watch::channel(false);
        Checks {
            inner: Arc::new(Inner {
                slots: Semaphore::new(concurrent.max(1)),
                busy: Mutex::new(HashSet::new()),
                stop,
                stopping: AtomicBool::new(false),
            }),
        }
    }

    /// Kills every running check and refuses to start more.
    pub fn stop_all(&self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
        self.inner.stop.send_replace(true);
    }

    fn claim(&self, project: &str, number: i64) -> Result<IssueClaim, StoreError> {
        let issue = (project.to_string(), number);
        if lock(&self.inner.busy).insert(issue.clone()) {
            Ok(IssueClaim {
                inner: self.inner.clone(),
                issue,
            })
        } else {
            Err(Rejection::Conflict(format!(
                "a completion check for {project}-{number} is already running; wait for it"
            ))
            .into())
        }
    }

    /// Runs the check to its end. `Err` only when the server is stopping.
    async fn run(&self, spec: &CheckSpec) -> Result<CheckResult, Stopped> {
        if self.inner.stopping.load(Ordering::SeqCst) {
            return Err(Stopped);
        }
        let mut stop = self.inner.stop.subscribe();
        let _slot = tokio::select! {
            slot = self.inner.slots.acquire() => slot.map_err(|_| Stopped)?,
            _ = stop.wait_for(|stopping| *stopping) => return Err(Stopped),
        };
        let not_started = |why: String| CheckResult {
            outcome: CheckOutcome::NotStarted(why),
            tail: String::new(),
            truncated: false,
        };
        let Some((program, args)) = spec.command.split_first() else {
            return Ok(not_started("the check has no command".into()));
        };
        let resolved = match runner::resolve_command(
            program,
            std::env::var_os("PATH"),
            std::env::var("PATHEXT").ok(),
        ) {
            Ok(resolved) => resolved,
            Err(why) => return Ok(not_started(why)),
        };
        let mut command = Command::new(&resolved.path);
        command.args(args);
        if let Some(dir) = &spec.dir {
            if !std::path::Path::new(dir).is_dir() {
                return Ok(not_started(format!(
                    "the check folder {dir} does not exist"
                )));
            }
            command.current_dir(dir);
        }
        contained::inherit_env(&mut command);
        let limit = Duration::from_secs(u64::try_from(spec.timeout_seconds).unwrap_or(600));
        let finished = contained::run(
            command,
            limit,
            &mut stop,
            MAX_OUTPUT_TAIL_BYTES,
            |_| async {},
        )
        .await;
        let outcome = match finished.end {
            End::NotStarted(why) => return Ok(not_started(why)),
            End::Exited(Ok(status)) if status.success() => CheckOutcome::Passed,
            End::Exited(Ok(status)) => CheckOutcome::Failed {
                exit_code: status.code().map(i64::from),
            },
            End::Exited(Err(err)) => {
                return Ok(not_started(format!("could not wait for it: {err}")));
            }
            End::TimedOut => CheckOutcome::TimedOut,
            End::Stopped => return Err(Stopped),
        };
        Ok(CheckResult {
            outcome,
            tail: finished.tail,
            truncated: finished.truncated,
        })
    }
}

/// The card to move and where.
pub struct Card {
    pub project: String,
    pub number: i64,
    pub target: MoveTarget,
    /// What a person should look at, when the card needs confirmation.
    pub note: Option<String>,
}

/// Moves a card as `actor`, applying the project's completion policy. The
/// body of a successful move comes from `render`; a refusal answers `409` with
/// `{"error", "refusal"}` and is recorded under the request id.
pub async fn move_issue(
    store: &Store,
    checks: &Checks,
    actor: Principal,
    card: Card,
    request: Option<RequestKey>,
    render: fn(&IssueDetail) -> Result<String, StoreError>,
) -> Result<Run, StoreError> {
    let Card {
        project,
        number,
        target,
        note,
    } = card;
    let column = target.column_id;
    let planned = {
        let project = project.clone();
        store
            .read(move |conn| completion::plan_move(conn, &actor, &project, number, column))
            .await?
    };
    let (plan, from_column) = planned;
    let mut evidence = None;
    let mut _claim = None;
    if let Plan::Check(spec) = plan {
        if let Some(key) = request.clone() {
            let now = now_millis();
            let retention = store.request_retention();
            let seen = store
                .write(move |tx| request_log::claim(tx, &key, now, retention))
                .await?;
            if let Some(replayed) = seen {
                return Ok(Run::Replayed(replayed));
            }
        }
        _claim = Some(checks.claim(&project, number)?);
        let result = checks.run(&spec).await.map_err(|Stopped| {
            StoreError::from(Rejection::Conflict(
                "the server is stopping, so the check did not finish; repeat the request".into(),
            ))
        })?;
        evidence = Some(Evidence {
            from_column,
            result,
        });
    }
    let now = now_millis();
    let retention = store.request_retention();
    store
        .write(move |tx| {
            request_log::run(
                tx,
                request.as_ref(),
                now,
                retention,
                || match completion::settle_move(
                    tx,
                    now,
                    &actor,
                    &project,
                    number,
                    target,
                    evidence,
                    note.as_deref(),
                )? {
                    Settled::Moved(detail) => Ok(Reply::new(200, render(&detail)?)),
                    Settled::Refused(refusal) => {
                        let body = json!({
                            "error": refusal.message(),
                            "refusal": refusal.to_json(),
                        });
                        Ok(Reply::kept(409, body.to_string()))
                    }
                },
            )
        })
        .await
}
