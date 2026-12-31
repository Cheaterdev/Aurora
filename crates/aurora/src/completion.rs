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
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use aurora_exec::vcs::{Provider, RevisionId};
use aurora_store::auth::Principal;
use aurora_store::completion::{
    self, CheckOutcome, CheckResult, CheckSpec, Evidence, MAX_OUTPUT_TAIL_BYTES, Plan, Settled,
    Work,
};
use aurora_store::issues::{IssueDetail, MoveTarget};
use aurora_store::request_log::{self, Reply, RequestKey, Run};
use aurora_store::{Rejection, Store, StoreError, now_millis};
use serde_json::json;
use tokio::process::Command;
use tokio::sync::{Semaphore, watch};

use crate::contained::{self, End};
use crate::gitwork::{self, Git};
use crate::{runner, transcript, validation};

/// How many checks run at once unless told otherwise.
pub const DEFAULT_CONCURRENT_CHECKS: usize = 2;
/// The limit for making or removing a copy.
const GIT_LIMIT: Duration = Duration::from_secs(300);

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

    /// [`Checks::run`] for the step after a review; `None` when the server is
    /// stopping.
    pub(crate) async fn after_review(
        &self,
        store: &Store,
        spec: &CheckSpec,
    ) -> Option<CheckResult> {
        self.run(store, spec).await.ok()
    }

    /// Runs the check to its end, on a fresh copy of the card's newest work
    /// when it has some. `Err` only when the server is stopping.
    async fn run(&self, store: &Store, spec: &CheckSpec) -> Result<CheckResult, Stopped> {
        if self.inner.stopping.load(Ordering::SeqCst) {
            return Err(Stopped);
        }
        let mut stop = self.inner.stop.subscribe();
        let _slot = tokio::select! {
            slot = self.inner.slots.acquire() => slot.map_err(|_| Stopped)?,
            _ = stop.wait_for(|stopping| *stopping) => return Err(Stopped),
        };
        let (issue_id, repo, run, recorded) = match &spec.work {
            None => return run_command(spec, Place::Configured, &mut stop).await,
            Some(Work::Elsewhere) => {
                return Ok(not_started(
                    "the run works on another machine, so its work cannot be checked here; \
                     a person has to move the card"
                        .into(),
                ));
            }
            Some(Work::Here {
                issue_id,
                repo,
                run,
                recorded,
            }) => (*issue_id, Path::new(repo), run, recorded),
        };
        let revision = match newest_revision(run.as_ref(), recorded.as_deref()).await {
            Ok(revision) => revision,
            Err(why) => return Ok(not_started(why)),
        };
        let copy = copies(store).join(issue_id.to_string());
        // A request that was dropped while its check ran can leave one behind.
        discard(repo, &copy).await;
        if let Err(err) = Git::system()
            .checkout(repo, &copy, &revision, GIT_LIMIT)
            .await
        {
            discard(repo, &copy).await;
            return Ok(not_started(format!(
                "no copy of revision {revision}: {}",
                gitwork::scrub(&err.to_string(), &repo.display().to_string())
            )));
        }
        let place = Place::Copy { repo, copy: &copy };
        let finished = run_command(spec, place, &mut stop).await;
        discard(repo, &copy).await;
        let mut result = finished?;
        if result.outcome != CheckOutcome::Passed {
            result.tail = format!(
                "Checked revision {revision}; uncommitted changes are not part of it.\n{}",
                result.tail
            );
        }
        Ok(result)
    }

    /// Removes the copies a previous server left.
    pub(crate) async fn clean_up(&self, store: &Store) {
        let Ok(entries) = std::fs::read_dir(copies(store)) else {
            return;
        };
        for entry in entries.flatten() {
            let Some(id) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
                continue;
            };
            let repo = store
                .read(move |conn| completion::repository_of(conn, id))
                .await;
            if let Ok(Some(repo)) = repo {
                discard(Path::new(&repo), &entry.path()).await;
            }
        }
    }
}

fn copies(store: &Store) -> PathBuf {
    transcript::data_dir(store).join("checks")
}

async fn discard(repo: &Path, copy: &Path) {
    if let Err(err) = Git::system().discard(repo, copy, GIT_LIMIT).await {
        tracing::warn!(error = %err, copy = %copy.display(), "could not remove a check copy");
    }
}

/// The commit of the asking run's working copy. A run that committed nothing
/// (a reviewer, say) leaves the card's recorded revision the newest.
async fn newest_revision(
    run: Option<&(String, Option<String>)>,
    recorded: Option<&str>,
) -> Result<RevisionId, String> {
    let revision = match (run, recorded) {
        (Some((path, base)), recorded) => {
            let head = Git::system()
                .head_of(Path::new(path))
                .await
                .ok_or("the run's working copy could not be read")?;
            match recorded {
                Some(recorded) if base.as_deref() == Some(head.as_str()) => recorded.to_string(),
                _ => head,
            }
        }
        (None, Some(recorded)) => recorded.to_string(),
        (None, None) => return Err("the card has no revision to check".into()),
    };
    RevisionId::new(revision).map_err(|_| "the revision is not a commit id".into())
}

enum Place<'a> {
    Configured,
    Copy { repo: &'a Path, copy: &'a Path },
}

fn not_started(why: String) -> CheckResult {
    CheckResult {
        outcome: CheckOutcome::NotStarted(why),
        tail: String::new(),
        truncated: false,
    }
}

/// The check folder inside the copy: the same place the configured folder has
/// in the repository. A relative one is taken from the repository's top.
fn folder_in_copy(repo: &Path, copy: &Path, dir: Option<&str>) -> Result<PathBuf, String> {
    let dir = Path::new(dir.unwrap_or(""));
    let relative = if dir.is_absolute() {
        let outside = || {
            format!(
                "the check folder {} is not inside the repository, so it cannot test the card's work",
                dir.display()
            )
        };
        let real = dir.canonicalize().map_err(|_| outside())?;
        let root = repo.canonicalize().map_err(|_| outside())?;
        real.strip_prefix(&root)
            .map_err(|_| outside())?
            .to_path_buf()
    } else {
        dir.to_path_buf()
    };
    validation::working_dir(copy, &relative.to_string_lossy())
}

async fn run_command(
    spec: &CheckSpec,
    place: Place<'_>,
    stop: &mut watch::Receiver<bool>,
) -> Result<CheckResult, Stopped> {
    let Some((program, args)) = spec.command.split_first() else {
        return Ok(not_started("the check has no command".into()));
    };
    let mut program = program.clone();
    let dir = match place {
        Place::Configured => match &spec.dir {
            Some(dir) if !Path::new(dir).is_dir() => {
                return Ok(not_started(format!(
                    "the check folder {dir} does not exist"
                )));
            }
            dir => dir.as_ref().map(PathBuf::from),
        },
        Place::Copy { repo, copy } => {
            let dir = match folder_in_copy(repo, copy, spec.dir.as_deref()) {
                Ok(dir) => dir,
                Err(why) => return Ok(not_started(why)),
            };
            // A program named with a folder is looked for from the working folder.
            if program.contains(['/', '\\']) && Path::new(&program).is_relative() {
                program = dir.join(&program).to_string_lossy().into_owned();
            }
            Some(dir)
        }
    };
    let resolved = match runner::resolve_command(
        &program,
        std::env::var_os("PATH"),
        std::env::var("PATHEXT").ok(),
    ) {
        Ok(resolved) => resolved,
        Err(why) => return Ok(not_started(why)),
    };
    let mut command = Command::new(&resolved.path);
    command.args(args);
    if let Some(dir) = dir {
        command.current_dir(dir);
    }
    contained::inherit_env(&mut command);
    let limit = Duration::from_secs(u64::try_from(spec.timeout_seconds).unwrap_or(600));
    let finished = contained::run(command, limit, stop, MAX_OUTPUT_TAIL_BYTES, |_| async {}).await;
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
        let result = checks.run(store, &spec).await.map_err(|Stopped| {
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
