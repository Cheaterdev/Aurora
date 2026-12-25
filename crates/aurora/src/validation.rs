//! Executes validation runs: no agent and no AI, only a test definition's
//! command in a fresh copy of the revision under `<data folder>/validation/<id>`.
//! The rules of a run live in `aurora_store::validation_runs`.
//!
//! One task takes queued runs oldest first, a few at a time and one per
//! project, and another queues what the policy makes due
//! (`aurora_store::validation_triggers`). Neither exists until
//! [`Validations::start`], which first settles what a previous server left: a run still `running` becomes `inconclusive`, its process is killed if
//! it is still the same one, and left-over copies are deleted.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use aurora_exec::platform;
use aurora_exec::vcs::{Provider, RevisionId};
use aurora_store::auth::Principal;
use aurora_store::validation_runs::{
    self, Finish, Job, MAX_OUTPUT_BYTES, NewValidationRun, State as RunState, Stray,
};
use aurora_store::{Store, StoreError, now_millis, validation_triggers};
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::json;
use tokio::process::Command;
use tokio::sync::{Notify, Semaphore, watch};

use crate::contained::{self, End};
use crate::gitwork::{self, Git};
use crate::routes::{ApiJson, ApiResult};
use crate::runner::{self, Inspect};
use crate::{idem, transcript};

/// How many validation runs execute at once.
const CONCURRENT_RUNS: u32 = 2;
/// The limit for making or removing a copy.
const GIT_LIMIT: Duration = Duration::from_secs(300);
/// How long shutdown waits for killed runs to be recorded.
const STOP_WAIT: Duration = Duration::from_secs(7);
/// How long the trigger consumer sleeps when it has caught up.
const IDLE: Duration = Duration::from_millis(250);

#[derive(Clone)]
pub(crate) struct Validations {
    inner: Arc<Inner>,
}

struct Inner {
    slots: Arc<Semaphore>,
    wake: Notify,
    stop: watch::Sender<bool>,
}

impl Default for Validations {
    fn default() -> Self {
        Validations {
            inner: Arc::new(Inner {
                slots: Arc::new(Semaphore::new(CONCURRENT_RUNS as usize)),
                wake: Notify::new(),
                stop: watch::channel(false).0,
            }),
        }
    }
}

fn folder(store: &Store) -> PathBuf {
    transcript::data_dir(store).join("validation")
}

impl Validations {
    /// Settles what was left and starts taking queued runs.
    pub(crate) async fn start(&self, store: &Store) -> Result<(), StoreError> {
        let now = now_millis();
        let strays = store
            .write_background(move |tx| validation_runs::reconcile(tx, now))
            .await?;
        for Stray { pid, started_at } in strays {
            // The id may belong to another program by now.
            if matches!(platform::inspect(pid), Inspect::Alive(at) if at == started_at) {
                platform::kill_tree(pid).await;
            }
        }
        remove_left_over(store).await;

        if store.read(validation_triggers::unregistered).await? {
            store
                .write_background(move |tx| validation_triggers::register_consumer(tx, now))
                .await?;
        }
        let (this, events) = (self.clone(), store.clone());
        crate::supervise::spawn_supervised("validation triggers", async move {
            this.follow_events(events).await;
            Ok(())
        });

        let (this, store) = (self.clone(), store.clone());
        crate::supervise::spawn_supervised("validation", async move {
            this.take_runs(store).await;
            Ok(())
        });
        Ok(())
    }

    /// Something was queued.
    pub(crate) fn kick(&self) {
        self.inner.wake.notify_one();
    }

    /// Kills every running command and takes no more runs.
    pub(crate) fn stop_all(&self) {
        self.inner.stop.send_replace(true);
    }

    /// Waits until the stopped runs are recorded. One that is not in time is
    /// settled at the next start.
    pub(crate) async fn drain(&self) {
        let all = self.inner.slots.acquire_many(CONCURRENT_RUNS);
        if tokio::time::timeout(STOP_WAIT, all).await.is_err() {
            tracing::warn!("validation runs did not stop in time");
        }
    }

    /// Queues what the policy makes due, until the server stops. A pass is one
    /// transaction, so a stop loses nothing.
    async fn follow_events(&self, store: Store) {
        let mut stop = self.inner.stop.subscribe();
        let mut failing = false;
        loop {
            if *stop.borrow() {
                return;
            }
            // A workflow's test block queues in the engine's transaction and
            // tells nobody. A failed read is retried at the next pass.
            if self.inner.slots.available_permits() > 0
                && matches!(store.read(validation_runs::claimable).await, Ok(true))
            {
                self.kick();
            }
            let passed = match store.read(validation_triggers::pending).await {
                Ok(true) => {
                    let now = now_millis();
                    store
                        .write_background(move |tx| validation_triggers::step(tx, now))
                        .await
                }
                Ok(false) => Ok(Default::default()),
                Err(err) => Err(err),
            };
            match passed {
                Ok(step) => {
                    failing = false;
                    if step.queued > 0 {
                        self.kick();
                    }
                    if step.more {
                        continue;
                    }
                }
                Err(StoreError::Closed) => return,
                Err(err) => {
                    if !failing {
                        tracing::warn!(error = %err, "could not queue validation runs; retrying");
                    }
                    failing = true;
                }
            }
            tokio::select! {
                () = tokio::time::sleep(IDLE) => {}
                _ = stop.wait_for(|stopping| *stopping) => return,
            }
        }
    }

    async fn take_runs(&self, store: Store) {
        let mut stop = self.inner.stop.subscribe();
        loop {
            let slot = tokio::select! {
                biased;
                _ = stop.wait_for(|stopping| *stopping) => return,
                slot = self.inner.slots.clone().acquire_owned() => slot,
            };
            let Ok(slot) = slot else { return };
            let now = now_millis();
            match store
                .write_background(move |tx| validation_runs::claim_next(tx, now))
                .await
            {
                Ok(Some(job)) => {
                    let id = job.id;
                    let run = tokio::spawn(execute(store.clone(), job, stop.clone()));
                    let store = store.clone();
                    let this = self.clone();
                    tokio::spawn(async move {
                        let end = match run.await {
                            Ok(end) => end,
                            Err(err) => {
                                tracing::error!(id, %err, "a validation run panicked");
                                Finish::inconclusive("the server failed while running it")
                            }
                        };
                        record(&store, id, end).await;
                        drop(slot);
                        // The project's next run may start now.
                        this.kick();
                    });
                }
                Ok(None) => {
                    drop(slot);
                    tokio::select! {
                        () = self.inner.wake.notified() => {}
                        _ = stop.wait_for(|stopping| *stopping) => return,
                    }
                }
                Err(StoreError::Closed) => return,
                Err(err) => {
                    tracing::warn!(error = %err, "could not take the next validation run");
                    drop(slot);
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }
}

async fn record(store: &Store, id: i64, end: Finish) {
    let now = now_millis();
    let written = store
        .write_background(move |tx| validation_runs::finish(tx, now, id, &end))
        .await;
    if let Err(err) = written {
        tracing::error!(id, error = %err, "could not record the end of a validation run");
    }
}

/// Copies no run is using: nothing runs when this is called.
async fn remove_left_over(store: &Store) {
    let Ok(entries) = std::fs::read_dir(folder(store)) else {
        return;
    };
    for entry in entries.flatten() {
        let Some(id) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        let repo = store
            .read(move |conn| validation_runs::repository_of(conn, id))
            .await;
        if let Ok(Some(repo)) = repo {
            discard(Path::new(&repo), &entry.path()).await;
        }
    }
}

async fn discard(repo: &Path, copy: &Path) {
    if let Err(err) = Git::system().discard(repo, copy, GIT_LIMIT).await {
        tracing::warn!(error = %err, copy = %copy.display(), "could not remove a validation copy");
    }
}

async fn execute(store: Store, job: Job, mut stop: watch::Receiver<bool>) -> Finish {
    let Some(repo) = job.repo_path.clone() else {
        return Finish::inconclusive("the project has no repository");
    };
    let Ok(revision) = RevisionId::new(job.revision.clone()) else {
        return Finish::inconclusive("the revision is not a commit id");
    };
    let copy = folder(&store).join(job.id.to_string());
    let made = Git::system()
        .checkout(Path::new(&repo), &copy, &revision, GIT_LIMIT)
        .await;
    let end = match made {
        Ok(()) => run_command(&store, &job, &copy, &mut stop).await,
        Err(err) => Finish::inconclusive(format!(
            "no copy of the revision: {}",
            gitwork::scrub(&err.to_string(), &repo)
        )),
    };
    discard(Path::new(&repo), &copy).await;
    end
}

/// The definition's working folder inside the copy. The store refuses a path
/// that leaves it as text; a symbolic link in the repository is checked here.
pub(crate) fn working_dir(copy: &Path, dir: &str) -> Result<PathBuf, String> {
    let wanted = copy.join(dir);
    let missing = || format!("the working folder {dir:?} is not in the revision");
    let real = wanted.canonicalize().map_err(|_| missing())?;
    let root = copy.canonicalize().map_err(|_| missing())?;
    if !real.is_dir() {
        return Err(missing());
    }
    if !real.starts_with(&root) {
        return Err(format!(
            "the working folder {dir:?} leads outside the repository"
        ));
    }
    Ok(wanted)
}

async fn run_command(
    store: &Store,
    job: &Job,
    copy: &Path,
    stop: &mut watch::Receiver<bool>,
) -> Finish {
    let definition = &job.definition;
    let dir = match working_dir(copy, &definition.dir) {
        Ok(dir) => dir,
        Err(why) => return Finish::inconclusive(why),
    };
    let Some((program, args)) = definition.command.split_first() else {
        return Finish::inconclusive("the definition has no command");
    };
    // A program named with a folder is looked for from the working folder.
    let program = if program.contains(['/', '\\']) && Path::new(program).is_relative() {
        dir.join(program).to_string_lossy().into_owned()
    } else {
        program.clone()
    };
    let search_path = definition
        .env
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
        .map(|(_, value)| value.into())
        .or_else(|| std::env::var_os("PATH"));
    let resolved =
        match runner::resolve_command(&program, search_path, std::env::var("PATHEXT").ok()) {
            Ok(resolved) => resolved,
            Err(why) => return Finish::inconclusive(why),
        };
    let mut command = Command::new(&resolved.path);
    command.args(args).current_dir(&dir);
    contained::inherit_env(&mut command);
    command.envs(&definition.env);

    let limit = Duration::from_secs(u64::try_from(definition.timeout_seconds).unwrap_or(600));
    let began = Instant::now();
    let id = job.id;
    let finished = contained::run(command, limit, stop, MAX_OUTPUT_BYTES, |pid| async move {
        let Some(started_at) = runner::process_identity(pid) else {
            return;
        };
        let process = Stray { pid, started_at };
        let written = store
            .write_background(move |tx| validation_runs::set_process(tx, id, process))
            .await;
        if let Err(err) = written {
            tracing::warn!(id, error = %err, "could not record a validation process");
        }
    })
    .await;

    let mut end = Finish {
        duration_ms: i64::try_from(began.elapsed().as_millis()).ok(),
        output: finished.tail,
        output_cut: finished.truncated,
        ..Finish::inconclusive("")
    };
    end.note = None;
    match finished.end {
        End::Exited(Ok(status)) => {
            end.state = if status.success() {
                RunState::Passed
            } else {
                RunState::Failed
            };
            end.exit_code = status.code().map(i64::from);
        }
        End::Exited(Err(err)) => end.note = Some(format!("could not wait for it: {err}")),
        End::NotStarted(why) => end.note = Some(why),
        End::TimedOut => {
            end.note = Some(format!(
                "stopped after the time limit of {} s",
                definition.timeout_seconds
            ));
        }
        End::Stopped => end.note = Some("the server stopped".into()),
    }
    end
}

#[derive(Deserialize)]
pub(crate) struct Filter {
    number: Option<i64>,
}

pub(crate) async fn list(
    State(store): State<Store>,
    UrlPath(key): UrlPath<String>,
    Query(filter): Query<Filter>,
) -> ApiResult<Response> {
    let found = store
        .read(move |c| validation_runs::list(c, &key, filter.number))
        .await?;
    Ok(Json(json!({ "validation_runs": found })).into_response())
}

pub(crate) async fn get(
    State(store): State<Store>,
    UrlPath((key, id)): UrlPath<(String, i64)>,
) -> ApiResult<Response> {
    let found = store
        .read(move |c| validation_runs::get(c, &key, id))
        .await?;
    Ok(Json(found).into_response())
}

/// The owner asks for what the policy lists under `manual`.
pub(crate) async fn run_manual(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Extension(validations): Extension<Validations>,
    UrlPath((key, number)): UrlPath<(String, i64)>,
) -> ApiResult<Response> {
    let response = idem::json(&store, StatusCode::CREATED, move |tx| {
        let runs = validation_triggers::run_manual(tx, now_millis(), &actor, &key, number)?;
        Ok(json!({ "validation_runs": runs }))
    })
    .await?;
    validations.kick();
    Ok(response)
}

pub(crate) async fn create(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Extension(validations): Extension<Validations>,
    UrlPath(key): UrlPath<String>,
    ApiJson(new): ApiJson<NewValidationRun>,
) -> ApiResult<Response> {
    let response = idem::json(&store, StatusCode::CREATED, move |tx| {
        validation_runs::create(tx, now_millis(), &actor, &key, new)
    })
    .await?;
    validations.kick();
    Ok(response)
}
