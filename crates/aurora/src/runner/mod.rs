//! The runner: starts an agent's command as a plain child process when an
//! issue is assigned to the agent or the agent is mentioned.
//!
//! * The **dispatcher** is a supervised task: consumer `runner` (registered at
//!   the newest event the first time, never replaying history) polls events,
//!   asks `agents::triggers_for_event` what each wants, creates the run rows
//!   and acknowledges the batch afterwards. A crash before the acknowledgement
//!   redelivers events; `UNIQUE(trigger_event_id, agent_id)` makes that harmless.
//!   An issue that already has an active run (queued, starting or running)
//!   drops the trigger (logged, no comment).
//! * **Limits and the queue**: a run is created `queued` instead of
//!   started when the global limit (`AURORA_MAX_RUNS`, default 4) or the
//!   agent's `max_concurrent` has no room, decided inside the creating
//!   transaction (the single writer), so two triggers cannot both pass a limit.
//!   The **scheduler** is a second task: woken whenever a run ends or is
//!   queued or canceled, or an agent changes, and by a safety tick
//!   ([`RunnerOptions::schedule_every`], 5 s), it promotes queued runs oldest
//!   first, one transaction per pass (`queued -> starting`, key, working copy
//!   plan and first message together). An agent at its limit does not hold
//!   others back. A queued run survives a restart (it is intent, not a
//!   process) and is promoted as limits allow; an active run does not
//!   (start-up marks it `interrupted`).
//! * A **run task** per run spawns the process (see [`spawn`]), records the
//!   pid, captures the last 64 KiB of output, enforces the agent's timeout and
//!   records the result. Whatever happens it ends with one `finish_run`
//!   transaction that also revokes the per-run key.
//! * [`Runner::shutdown`] stops the dispatcher, kills the children and marks
//!   their runs `interrupted`; [`Runner::start`] first reconciles runs left
//!   active by a crashed server.
//!
//! * **A working copy per run** (see `aurora_store::runs` and
//!   [`crate::gitwork`]): a run planned with one gets a git worktree made before
//!   its process starts (the first message already names it), and when the run
//!   ends, whatever the way, the worktree is inspected before the run is
//!   finished: without changes it is removed together with its branch, with
//!   changes (or when anything is unclear) it is kept for a person. The runner
//!   never deletes a worktree that has changes.
//!
//! * **A transcript per run** (see [`crate::transcript`]): the output
//!   of both pipes is appended to `<data folder>/transcripts/<run id>.log`
//!   while the process runs, with an end marker for every way the run ends
//!   that the runner is alive to see (a crash leaves no marker). The file's
//!   size is recorded on the run when it ends.
//!
//! * **Containment** (see `platform`): on Windows every agent runs in a
//!   job object of its own that the OS closes, killing the whole tree, when the
//!   server process ends however it ends; elsewhere the agent leads a process
//!   group that is killed whole on cancel, timeout and shutdown (and does not die
//!   with the server). Cancel, timeout and shutdown end the tree through the
//!   same handle ([`platform::Contained`]); `taskkill /T /F` is the fallback
//!   when no job could be made.
//! * **Start-up** ([`Runner::start`]): for every run left active by a previous
//!   boot, in this order, (1) its recorded process is looked at and, only when
//!   its creation time still matches `pid_started_at`, killed with its tree
//!   ([`reap`]); (2) one transaction marks the run `interrupted`, records the
//!   `reaped` note, comments on the issue and moves a card out of the started
//!   column (`runs::reconcile_startup_with`); (3) the data folder is scanned and
//!   unknown or missing working copies are **reported, never deleted**
//!   ([`crate::housekeeping`]); (4) the dispatcher and scheduler start. Nothing
//!   is ever restarted: an interrupted run stays interrupted.
//! * **Remote runs** (an agent placed on a worker, see
//!   `aurora_store::remote_runs`): the scheduler never starts them; a worker
//!   claims them through `POST /worker/poll`. Their process is the worker's,
//!   so start-up and shutdown leave a leased run alone (start-up gives it a
//!   full lease from now); the **lease reaper** (`Runner::reap_loop`) ends
//!   the ones whose lease runs out.

pub mod adapter;
pub(crate) mod base_build;
mod capture;
pub mod reap;
pub(crate) mod spawn;

// The Claude reading lives in its adapter; these names are kept for callers.
pub(crate) use adapter::claude::{limit, usage};

// What the completion checks reuse to start a contained process.
pub(crate) use platform::{prepare as prepare_command, resolve_command, spawn as spawn_contained};
pub(crate) use spawn::is_claude;

use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use aurora_exec::platform;
use aurora_exec::vcs::{Prepared, RevisionId};
use aurora_store::agents::{self, Trigger, TriggerReason};
use aurora_store::auth::Principal;
use aurora_store::card_chats;
use aurora_store::card_review;
use aurora_store::contexts;
use aurora_store::events::{self, EventFilter, Start};
use aurora_store::failpoints::{self, Point};
use aurora_store::projects::Rejection;
use aurora_store::prompt::{self, PromptRequest, TriggerCtx, TriggerKind};
use aurora_store::run_continue;
use aurora_store::runs::{
    self, BudgetLimit, BudgetStop, Created, Limits, NewRun, OUTPUT_TAIL_BYTES, Outcome, RunDetail,
    RunReason, RunStatus, Scheduled, TranscriptEnd, WorktreeEnd, WorktreeState, WorktreeTarget,
};
use aurora_store::rusqlite::{Connection, Transaction};
use aurora_store::threads;
use aurora_store::{Store, StoreError, now_millis};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;

use crate::completion::Checks;
use crate::gitwork::{self, Evidence, Git, PrepareRequest, Provider, Source};
use crate::transcript::{self, Scrubber, Stream, TranscriptWriter};
pub(crate) use capture::{SharedTail, Sink, Tail, drain, pump};

/// The name of the dispatcher's consumer cursor.
pub const CONSUMER: &str = runs::CONSUMER;
const BATCH: i64 = 100;
const FINISH_ATTEMPTS: u32 = 5;
const READER_GRACE: Duration = Duration::from_secs(2);
const PROGRESS_EVERY: Duration = Duration::from_secs(1);
/// How long a stop of several runs (a pause, a removal) waits for each before
/// it goes on to the next one.
const STOP_WAIT: Duration = Duration::from_secs(5);
/// How long the cancel of one run waits for it to be settled, so that the
/// answer can report it. Settling runs git several times, which takes seconds
/// on a busy machine. Kept below the usual 30 s timeout of a client.
const SETTLE_WAIT: Duration = Duration::from_secs(25);
const SHUTDOWN_WAIT: Duration = Duration::from_secs(7);
/// The longest the lease reaper sleeps between two looks.
const REAP_AT_MOST: Duration = Duration::from_secs(2);
/// How long a scheduler that panicked waits before it starts again.
const RESTART_DELAY: Duration = Duration::from_secs(1);

pub use aurora_exec::{Inspect, Resolved};

/// The identity of a running process: its creation time as recorded in
/// `run.pid_started_at`. `None` when the process is gone or the system does
/// not say. Public so tests can describe a process the way the runner does.
pub fn process_identity(pid: u32) -> Option<i64> {
    match platform::inspect(pid) {
        Inspect::Alive(started) => Some(started),
        Inspect::Gone | Inspect::Unreadable => None,
    }
}

/// Knobs for tests; the defaults are what the server uses.
#[derive(Debug, Clone)]
pub struct RunnerOptions {
    /// How often the dispatcher looks for new events.
    pub poll_every: Duration,
    /// Replaces every agent's timeout (the registry's minimum is 60 s).
    pub timeout_override: Option<Duration>,
    /// At most this many runs `starting` or `running` at once, all agents
    /// together (1 to 64; `AURORA_MAX_RUNS`).
    pub max_runs: i64,
    /// At most this many queued runs per agent; a trigger beyond it is
    /// dropped and counted (`AURORA_MAX_QUEUED_PER_AGENT`).
    pub max_queued_per_agent: i64,
    /// Cancel a queued run that has waited this long; `None` never
    /// (`AURORA_MAX_QUEUE_WAIT_SECS`, 0 means never).
    pub max_queue_wait: Option<Duration>,
    /// The scheduler's safety tick: how late a promotion can be when nothing
    /// woke it (a limit changed by hand).
    pub schedule_every: Duration,
    /// A run that uses an agent context and has no working copy starts its
    /// agent in a stable folder of that context
    /// (`<data folder>/contexts/<context id>`). A run with a working copy
    /// always starts there. `AURORA_CONTEXT_FOLDERS=0` turns this off.
    pub context_folders: bool,
}

impl Default for RunnerOptions {
    fn default() -> Self {
        RunnerOptions {
            poll_every: Duration::from_millis(500),
            timeout_override: None,
            max_runs: Limits::DEFAULT_MAX_RUNS,
            max_queued_per_agent: Limits::DEFAULT_MAX_QUEUED_PER_AGENT,
            max_queue_wait: None,
            schedule_every: Duration::from_secs(5),
            context_folders: true,
        }
    }
}

pub struct RunnerConfig {
    /// The server's data folder: runs get `runs/<id>/` under it.
    pub data_dir: PathBuf,
    /// The listening address (no trailing slash): what the agent is told the
    /// server's address is when no public address is in effect.
    pub listen_url: String,
    pub options: RunnerOptions,
    /// The size cap of one run's transcript file; see [`crate::transcript`].
    pub transcript_max_bytes: u64,
}

impl RunnerConfig {
    /// The data folder is the database's folder; the fallback address is the
    /// listening address (a wildcard host becomes loopback). The public
    /// address is read from the store at each run start, so it can change.
    pub fn for_server(store: &Store, listen: SocketAddr, options: RunnerOptions) -> RunnerConfig {
        let data_dir = transcript::data_dir(store);
        let ip = if listen.ip().is_unspecified() {
            if listen.is_ipv6() {
                "[::1]".to_string()
            } else {
                "127.0.0.1".to_string()
            }
        } else if listen.is_ipv6() {
            format!("[{}]", listen.ip())
        } else {
            listen.ip().to_string()
        };
        RunnerConfig {
            data_dir,
            listen_url: format!("http://{ip}:{}", listen.port()),
            options,
            transcript_max_bytes: transcript::DEFAULT_MAX_BYTES,
        }
    }
}

/// Why a run is told to stop.
#[derive(Clone, Copy)]
enum Stop {
    Cancel(Option<i64>),
    Shutdown,
}

/// What the runner holds for one live run.
struct Control {
    stop: watch::Sender<Option<Stop>>,
    done: watch::Sender<bool>,
    pid: AtomicU32,
}

/// What starting (or starting again) the agent's process of one run needs.
#[derive(Clone)]
struct Launch {
    run_id: i64,
    issue: String,
    project: String,
    reason: &'static str,
    command: String,
    args: Vec<String>,
    /// The MCP config the tool's adapter asks for.
    mcp: Option<adapter::Mcp>,
    work_dir: Option<String>,
    /// The run's working copy and its branch.
    tree: Option<(PathBuf, String)>,
    /// The stable folder of the run's context or base, for a run without a
    /// working copy.
    context_dir: Option<PathBuf>,
    /// The build folder of the run's context and project, and the variables
    /// that name it; `None` for a run without a context.
    build_dir: Option<PathBuf>,
    build_vars: Vec<String>,
    data_dir: PathBuf,
    base_url: String,
    secret: String,
}

/// A started agent process.
struct Spawned {
    child: tokio::process::Child,
    contained: platform::Contained,
    pid: u32,
    started_at: Option<i64>,
    stdin: Option<String>,
}

struct Inner {
    store: Store,
    git: Git,
    config: RunnerConfig,
    boot_id: String,
    stopping: AtomicBool,
    halt: watch::Sender<bool>,
    active: Mutex<HashMap<i64, Arc<Control>>>,
    /// Live builds of team bases, by build id.
    builds: Mutex<HashMap<i64, Arc<Control>>>,
    dispatcher: Mutex<Option<JoinHandle<()>>>,
    scheduler: Mutex<Option<JoinHandle<()>>>,
    /// Ends remote runs whose worker stopped renewing the lease.
    reaper: Mutex<Option<JoinHandle<()>>>,
    /// Merges and completes the cards that passed their review.
    reviews: Mutex<Option<JoinHandle<()>>>,
    review_checks: Checks,
    /// Wakes the scheduler: a run ended, was queued or canceled.
    wake: Notify,
    max_runs: AtomicI64,
    /// Triggers dropped because their agent's queue was full, since start.
    queue_full_drops: AtomicU64,
}

/// Cheap to clone; all clones are the one runner.
#[derive(Clone)]
pub struct Runner {
    inner: Arc<Inner>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What starts a run: from an event, or by a person.
#[derive(Debug, Clone)]
pub struct StartRequest {
    pub agent_id: i64,
    pub project: String,
    pub number: i64,
    pub reason: RunReason,
    pub trigger_event_id: Option<i64>,
    pub comment_id: Option<i64>,
    /// Who caused it: the actor of the event, or the person starting it.
    pub actor: Option<i64>,
    /// A person's edited first message, sent verbatim.
    pub message: Option<String>,
    /// Start the working copy from this branch instead of the project's
    /// (already checked by the caller).
    pub base_branch: Option<String>,
    /// The agent context the run continues; the caller names one of the
    /// agent's own (a person's choice, which wins over everything else).
    pub context_id: Option<i64>,
    /// The same by name; made when it does not exist. `context_id` wins.
    /// With neither, the agent's single context or its rules choose.
    pub context_name: Option<String>,
    /// Start from the base branch even when the card's earlier run left
    /// unfinished work (a person's choice; so is naming a base branch).
    pub fresh: bool,
}

impl StartRequest {
    fn pick(&self) -> contexts::Pick {
        match (&self.context_id, &self.context_name) {
            (Some(id), _) => contexts::Pick::Id(*id),
            (None, Some(name)) => contexts::Pick::Name(name.clone()),
            (None, None) => contexts::Pick::Auto,
        }
    }
}

fn kind_of(reason: RunReason) -> TriggerKind {
    match reason {
        RunReason::Assigned => TriggerKind::Assigned,
        RunReason::Mentioned => TriggerKind::Mentioned,
        RunReason::Manual => TriggerKind::Manual,
    }
}

fn split_issue(issue: &str) -> Option<(String, i64)> {
    let (key, number) = issue.rsplit_once('-')?;
    Some((key.to_string(), number.parse().ok().filter(|n| *n > 0)?))
}

/// Writes the end marker, syncs and closes a transcript (on a blocking
/// thread: the sync can take a moment). `None` without one.
async fn finish_transcript(
    writer: Option<TranscriptWriter>,
    marker: Option<&str>,
) -> Option<TranscriptEnd> {
    let writer = writer?;
    let marker = marker.map(str::to_string);
    tokio::task::spawn_blocking(move || writer.finish(marker.as_deref()))
        .await
        .ok()
}

/// Runs the task `make` builds; when it panics, says so and runs a fresh one
/// after `delay`, so a bug in one pass never ends the loop for good. Returns
/// when the task returns.
async fn keep_running<F, Fut>(name: &'static str, delay: Duration, make: F)
where
    F: Fn() -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    loop {
        match tokio::spawn(make()).await {
            Ok(()) => return,
            Err(join) if join.is_panic() => {
                let message = crate::supervise::panic_message(join.into_panic().as_ref());
                tracing::error!(task = name, panic = %message, "task panicked; restarting it");
                tokio::time::sleep(delay).await;
            }
            Err(_) => return,
        }
    }
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// What a usage-limit end says on the run (and in the transcript's end marker).
pub(crate) fn limit_text(seen: Option<&limit::Seen>) -> String {
    match seen.and_then(|seen| seen.reset_at) {
        Some(at) => format!(
            "usage limit reached; the provider says it resets at {}",
            crate::pages::time::utc_text(at)
        ),
        None => "usage limit reached; the provider did not say when it resets".to_string(),
    }
}

/// What a budget stop says on the run (and in the transcript's end marker).
fn budget_text(stop: &BudgetStop) -> String {
    match stop.limit {
        BudgetLimit::Cost => format!(
            "stopped by budget limit: reported cost ${:.4} is above the limit of ${:.4}",
            stop.observed as f64 / 1e6,
            stop.max as f64 / 1e6
        ),
        BudgetLimit::Duration => format!(
            "stopped by budget limit: the run took longer than {} s",
            stop.max / 1000
        ),
    }
}

/// What a run that only answers is answering.
#[derive(Clone, Copy)]
enum Answering {
    Question,
    Chat(i64),
    /// Not an answer: the check of a finished top card.
    Whole,
}

/// What a question's run answered: the text of the session's result line, or
/// all it printed for a program whose output is not read.
pub(crate) fn answer_of(
    adapter: Option<&adapter::Adapter>,
    last: usage::LastWords,
    output: &str,
) -> Option<String> {
    if adapter.is_some_and(|adapter| adapter.reads_stream) {
        last.text.filter(|_| !last.error)
    } else {
        Some(output.to_string())
    }
}

fn describe(duration: Duration) -> String {
    let secs = duration.as_secs_f64();
    if secs.fract() == 0.0 {
        format!("{secs:.0}")
    } else {
        format!("{secs:.1}")
    }
}

/// A workflow link or action block starts a run the way an assignment does
/// (same limits, queue, context choice and first message), with the node's
/// workflow markers written before the first message is rendered.
impl aurora_store::workflow_engine::NodeStarter for Runner {
    fn start_node(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        request: &aurora_store::workflow_engine::StartNode<'_>,
    ) -> Result<Created, StoreError> {
        let question = request.question;
        let message = question
            .map(|comment| aurora_store::questions::message(tx, comment, request.agent_id))
            .transpose()?;
        self.create_marked(
            tx,
            now,
            &StartRequest {
                agent_id: request.agent_id,
                project: request.project.to_string(),
                number: request.number,
                // As a person's mention: asked even where no work may start.
                reason: if question.is_some() {
                    RunReason::Mentioned
                } else {
                    RunReason::Manual
                },
                trigger_event_id: request.trigger_event_id,
                comment_id: question,
                actor: request.actor,
                message,
                base_branch: None,
                context_id: None,
                context_name: request.context_name.map(str::to_string),
                fresh: false,
            },
            Some(&request.mark),
            question.map(|_| Answering::Question),
        )
    }
}

impl Runner {
    /// Reconciles runs a crashed server left active, checks the runs
    /// invariant, registers the consumer and starts the dispatcher. Call it
    /// before the server answers requests.
    pub async fn start(store: Store, config: RunnerConfig) -> Result<Runner, StoreError> {
        let boot_id = runs::new_boot_id()?;
        let boot = boot_id.clone();
        // 1. The processes first: a run is only marked once its process is
        //    dealt with, so a crash in between is repeated safely (the second
        //    look finds "process already gone").
        let leftovers = store.read(move |c| runs::leftover_runs(c, &boot)).await?;
        let mut notes = HashMap::new();
        let mut killed = false;
        for left in &leftovers {
            let found = reap::reap(left.pid, left.pid_started_at).await;
            tracing::warn!(
                run = left.run_id, pid = ?left.pid, result = %found.note(),
                "a run was active when the server last stopped"
            );
            killed |= matches!(found, reap::Reaped::Killed(_));
            notes.insert(left.run_id, found.note());
        }
        if killed {
            failpoints::hit(Point::ReconcileAfterKill);
        }
        // 2. One transaction: interrupted, note, comment, card.
        let boot = boot_id.clone();
        let interrupted = store
            .write_background(move |tx| {
                runs::reconcile_startup_with(tx, now_millis(), &boot, &notes)
            })
            .await?;
        if !interrupted.is_empty() {
            tracing::warn!(
                runs = ?interrupted,
                "marked the runs that were still active when the server last stopped interrupted; \
                 nothing is restarted"
            );
        }
        // 3. Report what is on disk and not accounted for, which is never
        //    deleted. Then, without holding up the start, finish removals a
        //    crash interrupted and remove copies of integrated changes.
        crate::housekeeping::log_at_startup(&store, &config.data_dir).await;
        {
            let (store, dir) = (store.clone(), config.data_dir.clone());
            tokio::spawn(async move {
                crate::copies::sweep(&store, &Git::system(), &dir).await;
            });
        }
        let boot = boot_id.clone();
        let report = store
            .read(move |c| Ok(aurora_store::invariants::check_with_boot(c, &boot)))
            .await?;
        if let Some(check) = report.get("runs.no_orphans")
            && !check.ok
        {
            tracing::error!(details = %check.details, "the runs invariant failed at start-up");
        }
        store
            .write_background(|tx| {
                events::register_consumer(tx, now_millis(), CONSUMER, Start::Latest).map(|_| ())
            })
            .await?;

        let (halt, _) = watch::channel(false);
        let max_runs = AtomicI64::new(config.options.max_runs.clamp(1, 64));
        let runner = Runner {
            inner: Arc::new(Inner {
                store,
                git: Git::system(),
                config,
                boot_id,
                stopping: AtomicBool::new(false),
                halt,
                active: Mutex::new(HashMap::new()),
                builds: Mutex::new(HashMap::new()),
                dispatcher: Mutex::new(None),
                scheduler: Mutex::new(None),
                reaper: Mutex::new(None),
                reviews: Mutex::new(None),
                review_checks: Checks::default(),
                wake: Notify::new(),
                max_runs,
                queue_full_drops: AtomicU64::new(0),
            }),
        };
        // Before anything can start a next run, which continues only from a
        // copy known to have changes.
        runner.inspect_leftovers().await?;
        runner.reconcile_builds().await?;
        let looping = runner.clone();
        let handle = crate::spawn_supervised("runner-dispatcher", async move {
            looping.dispatch_loop().await;
            Ok(())
        });
        *lock(&runner.inner.dispatcher) = Some(handle);
        // Queued runs a previous server left are promoted by the first pass.
        let scheduling = runner.clone();
        let handle = tokio::spawn(async move {
            keep_running("runner-scheduler", RESTART_DELAY, move || {
                let again = scheduling.clone();
                async move { again.schedule_loop().await }
            })
            .await;
        });
        *lock(&runner.inner.scheduler) = Some(handle);
        let reaping = runner.clone();
        let handle = tokio::spawn(async move {
            keep_running("lease-reaper", RESTART_DELAY, move || {
                let again = reaping.clone();
                async move { again.reap_loop().await }
            })
            .await;
        });
        *lock(&runner.inner.reaper) = Some(handle);
        let reviewed = runner.clone();
        let handle = tokio::spawn(async move {
            keep_running("card-reviews", RESTART_DELAY, move || {
                let again = reviewed.clone();
                async move { again.review_loop().await }
            })
            .await;
        });
        *lock(&runner.inner.reviews) = Some(handle);
        Ok(runner)
    }

    pub fn boot_id(&self) -> &str {
        &self.inner.boot_id
    }

    // ---- limits and the queue ----

    /// The limits in force now.
    pub fn limits(&self) -> Limits {
        let options = &self.inner.config.options;
        Limits {
            max_runs: self.max_runs(),
            max_queued_per_agent: options.max_queued_per_agent.max(0),
            max_queue_wait_ms: options.max_queue_wait.map_or(0, |wait| {
                i64::try_from(wait.as_millis()).unwrap_or(i64::MAX).max(1)
            }),
        }
    }

    /// The overall limit of runs going at once.
    pub fn max_runs(&self) -> i64 {
        self.inner.max_runs.load(Ordering::SeqCst)
    }

    /// Changes the overall limit (1 to 64) and wakes the scheduler: a higher
    /// limit promotes queued runs at once, a lower one lets running runs
    /// finish and holds the queue until they have.
    pub fn set_max_runs(&self, max_runs: i64) {
        self.inner
            .max_runs
            .store(max_runs.clamp(1, 64), Ordering::SeqCst);
        self.wake();
    }

    /// Asks the scheduler to look at the queue now.
    pub fn wake(&self) {
        self.inner.wake.notify_one();
    }

    /// Triggers dropped since this server started because their agent's queue
    /// was full.
    pub fn queue_full_drops(&self) -> u64 {
        self.inner.queue_full_drops.load(Ordering::SeqCst)
    }

    fn stopping(&self) -> bool {
        self.inner.stopping.load(Ordering::SeqCst)
    }

    // ---- creating runs ----

    /// Creates the run row, mints its key and renders its first message, all in
    /// the transaction `tx`. The text needs the run's id, so it is rendered
    /// after the row exists; a template that does not pass validation ends the
    /// run as `failed` in the same transaction (no process, key revoked).
    pub fn create_in_tx(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        request: &StartRequest,
    ) -> Result<Created, StoreError> {
        self.create_marked(tx, now, request, None, None)
    }

    pub(crate) fn check_in_tx(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        request: &StartRequest,
    ) -> Result<Created, StoreError> {
        self.create_marked(tx, now, request, None, Some(Answering::Whole))
    }

    /// Keeps the person's message in their chat and creates the run that
    /// answers it, in the transaction `tx`.
    pub fn chat_in_tx(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        actor: &Principal,
        chat_id: i64,
        body: &str,
    ) -> Result<Created, StoreError> {
        let (chat, message) = card_chats::say(tx, now, actor, chat_id, body)?;
        let request = StartRequest {
            agent_id: chat.agent_id,
            project: chat.project,
            number: chat.number,
            // As a person's mention: asked even where no work may start.
            reason: RunReason::Mentioned,
            trigger_event_id: None,
            comment_id: Some(message),
            actor: Some(actor.user_id),
            // Written once the run has its id.
            message: Some("(chat)".to_string()),
            base_branch: None,
            context_id: None,
            context_name: None,
            fresh: false,
        };
        self.create_marked(tx, now, &request, None, Some(Answering::Chat(chat_id)))
    }

    /// `answering`: the run only answers what `request.comment_id` names.
    fn create_marked(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        request: &StartRequest,
        mark: Option<&aurora_store::workflow_engine::Mark<'_>>,
        answering: Option<Answering>,
    ) -> Result<Created, StoreError> {
        let edited = request.message.is_some();
        let new = NewRun {
            agent_id: request.agent_id,
            project: request.project.clone(),
            number: request.number,
            reason: request.reason,
            trigger_event_id: request.trigger_event_id,
            message: request.message.clone(),
            template_source: edited.then(|| "inline".to_string()),
            template_id: None,
            edited,
            boot_id: self.inner.boot_id.clone(),
            failed: None,
            worktree_root: self.inner.config.data_dir.to_str().map(str::to_string),
            base_branch: request.base_branch.clone(),
            comment_id: request.comment_id,
            limits: Some(self.limits()),
        };
        let pick = request.pick();
        let actor = request.actor;
        let mut created = if mark.is_some_and(|mark| mark.is_plan_check()) {
            runs::create_plan_check_run(tx, now, actor, new, &pick)?
        } else {
            match answering {
                Some(Answering::Question) => runs::create_question_run(tx, now, actor, new, &pick)?,
                Some(Answering::Chat(chat)) => {
                    runs::create_chat_run(tx, now, actor, new, &pick, chat)?
                }
                Some(Answering::Whole) => runs::create_whole_check_run(tx, now, actor, new, &pick)?,
                None => runs::create_run_choosing(tx, now, actor, new, &pick)?,
            }
        };
        if let Some(mark) = mark
            && !created.duplicate
        {
            aurora_store::workflow_engine::mark_run(tx, created.run.id, mark)?;
        }
        if (request.fresh || request.base_branch.is_some()) && !created.duplicate {
            run_continue::mark_fresh(tx, created.run.id)?;
        }
        // A queued run has no message to render yet: that happens when it
        // starts, so it sees the issue as it is then.
        if created.duplicate || created.run.status != RunStatus::Starting {
            return Ok(created);
        }
        if edited {
            self.settle_context(tx, now, created.run.id)?;
            created.run = runs::get_run(tx, created.run.id)?.run;
            return Ok(created);
        }
        self.render_first_message(tx, now, &mut created, request.comment_id, request.actor)?;
        Ok(created)
    }

    fn settle_context(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        run_id: i64,
    ) -> Result<(), StoreError> {
        settle_context(tx, now, run_id)
    }

    fn render_first_message(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        created: &mut Created,
        comment_id: Option<i64>,
        actor: Option<i64>,
    ) -> Result<(), StoreError> {
        render_first_message(
            tx,
            now,
            created,
            comment_id,
            actor,
            self.inner.store.public_url().as_deref(),
        )
    }
}

/// For a run whose first message a person wrote: its context is still
/// continued, but the message is sent as written, so the context's
/// instructions are not added (the run says so when they were due).
pub(crate) fn settle_context(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
) -> Result<(), StoreError> {
    settle_context_state(tx, now, run_id)?;
    run_continue::apply(tx, run_id, false)?;
    Ok(())
}

/// What the first message calls the run's context: nothing for a team's thread
/// without an area, whose context has only a made-up name.
fn spoken_name(run: &runs::Run, context: &contexts::Context) -> String {
    match &run.context_name {
        Some(name) => name.clone(),
        None if run.thread_first_run.is_some() => String::new(),
        None => context.name.clone(),
    }
}

/// `text`, and for a session about to be forked from the team's base what it
/// has to know about that.
fn with_fork_note(conn: &Connection, context_id: i64, text: String) -> Result<String, StoreError> {
    let Some(fork) = threads::pending_fork(conn, context_id)? else {
        return Ok(text);
    };
    let at = fork
        .commit
        .as_deref()
        .map(|commit| format!(" made at commit {}", commit.get(..12).unwrap_or(commit)))
        .unwrap_or_default();
    let rules = if fork.rules_changed {
        "The team's rules or areas have changed since then."
    } else {
        "The team's rules and areas have not changed since then."
    };
    Ok(format!(
        "{}\n\n## Your session\nIt was forked from your team's base{at}. {rules} What this \
         message says replaces what you were told there.",
        text.trim_end()
    ))
}

/// `text`, and for a resumed thread in a new working copy that it is one:
/// what the session remembers are the paths of earlier copies.
fn with_resume_note(
    conn: &Connection,
    context_id: i64,
    run: &runs::Run,
    text: String,
) -> Result<String, StoreError> {
    if run.worktree_state != WorktreeState::Created || !threads::is_thread(conn, context_id)? {
        return Ok(text);
    }
    Ok(format!(
        "{}\n\n## Your working copy\nThis run has its own new working copy: the folder you are \
         started in. Paths you remember from earlier runs point at old copies; do not use them.",
        text.trim_end()
    ))
}

/// What a run whose session could not be continued or forked is started with.
pub(crate) struct StartOver {
    pub message: String,
    pub fork: Option<threads::PendingFork>,
    /// The base's folder to run in.
    pub folder: Option<String>,
}

/// Drops the session of a run's context and prepares a new start, in one
/// transaction: the run's note, a comment on the card and a first message that
/// matches. A thread whose saved session is gone forks the base in use again;
/// after a failed fork (`forked`) it starts without one.
pub(crate) fn start_over(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    context_id: i64,
    edited: bool,
    forked: bool,
    public_url: Option<&str>,
) -> Result<StartOver, StoreError> {
    contexts::restart_context(tx, now, context_id, run_id)?;
    if forked {
        threads::fork_failed(tx, context_id)?;
    } else {
        threads::choose_base(tx, context_id, run_id)?;
    }
    let (message, note) = render_fresh(tx, now, run_id, context_id, edited, forked, public_url)?;
    runs::record_fresh_start(tx, now, run_id, &note, message.as_deref())?;
    Ok(StartOver {
        message: runs::get_run(tx, run_id)?.message,
        fork: threads::pending_fork(tx, context_id)?,
        folder: threads::folder(tx, context_id)?,
    })
}

/// The first message of a run started over without a saved session, and
/// the note for the run. `None` for a message a person wrote.
fn render_fresh(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    context_id: i64,
    edited: bool,
    forked: bool,
    public_url: Option<&str>,
) -> Result<(Option<String>, String), StoreError> {
    let mut note = if forked {
        "forking the team's base failed, so this run started a fresh session"
    } else if threads::pending_fork(tx, context_id)?.is_some() {
        "resuming the saved session failed, so this run forked the team's base again"
    } else {
        "resuming the saved session failed, so this run started a fresh session in the same context"
    }
    .to_string();
    let detail = runs::get_run(tx, run_id)?;
    let handoffs = {
        let project: i64 = tx
            .query_row(
                "SELECT project_id FROM run WHERE id = ?1",
                [run_id],
                |row| row.get(0),
            )
            .map_err(StoreError::from)?;
        prompt::handoffs_block(tx, project, detail.run.issue_number)?
    };
    // The session is gone: a chat is told again from what Aurora kept.
    let chat = card_chats::of_run(tx, run_id)?
        .map(|_| card_chats::run_message(tx, run_id, false))
        .transpose()?;
    if edited && detail.run.project_context_id.is_none() {
        return Ok((chat, note));
    }
    let run = detail.run;
    let comment_id: Option<i64> = tx
        .query_row(
            "SELECT trigger_comment_id FROM run WHERE id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .map_err(StoreError::from)?;
    let context = contexts::context_config(tx, context_id)?;
    let plan = contexts::plan_start(&context);
    if let Some(held) = &plan.note {
        note.push_str("; ");
        note.push_str(held);
    }
    let layer = prompt::ContextLayer {
        name: spoken_name(&run, &context),
        resumed: false,
        instructions: plan.instructions.as_ref().map(|(text, _)| text.clone()),
        standing_sent: None,
    };
    if edited {
        let block = prompt::render_context_layer(&layer)?;
        if let Some((_, version)) = &plan.instructions {
            contexts::mark_instructions_sent(tx, context_id, run_id, *version)?;
        }
        let message = chat.unwrap_or(detail.message);
        return Ok((Some(format!("{block}\n\n{message}")), note));
    }
    let rendered = prompt::render_prompt_with(
        tx,
        now,
        &PromptRequest {
            agent_id: run.agent_id,
            project: &run.project,
            number: run.issue_number,
            trigger: TriggerCtx {
                kind: kind_of(run.reason),
                comment_id,
                actor_id: run.created_by,
            },
            workdir: run.worktree_path.as_deref(),
            branch: run.branch.as_deref(),
            run_id: Some(run_id),
            public_url,
            override_template: None,
        },
        Some(&layer),
    )?;
    if let Some((_, version)) = &plan.instructions {
        contexts::mark_instructions_sent(tx, context_id, run_id, *version)?;
    }
    if let Some(mark) = &rendered.standing {
        contexts::mark_standing_sent(tx, context_id, run_id, mark)?;
    }
    let text = match handoffs {
        Some(handoffs) => format!("{}\n\n{handoffs}", rendered.text.trim_end()),
        None => rendered.text,
    };
    Ok((Some(with_fork_note(tx, context_id, text)?), note))
}

/// A program that can continue a session keeps one per card for its team.
fn join_thread(tx: &Transaction<'_>, now: i64, run_id: i64) -> Result<(), StoreError> {
    let agent = agents::agent_config(tx, runs::get_run(tx, run_id)?.run.agent_id)?;
    let continues = agent.private.as_ref().is_some_and(|private| {
        adapter::for_agent(agent.tool.as_deref(), &private.command)
            .is_some_and(|adapter| adapter.sessions.is_some())
    });
    if continues {
        aurora_store::threads::attach(tx, now, run_id)?;
    }
    // After the thread: the build folder is the thread's team's.
    aurora_store::threads::take_build_slot(tx, run_id)?;
    Ok(())
}

/// Writes what a chat's run is sent: what is new for a session that has seen
/// the chat, else the whole conversation.
fn set_chat_message(tx: &Transaction<'_>, run_id: i64) -> Result<(), StoreError> {
    if card_chats::of_run(tx, run_id)?.is_none() {
        return Ok(());
    }
    let resumed = match runs::get_run(tx, run_id)?.run.context_id {
        Some(id) => contexts::plan_run(tx, &contexts::context_config(tx, id)?, run_id)?.resume,
        None => false,
    };
    let text = card_chats::run_message(tx, run_id, resumed)?;
    runs::set_message(tx, run_id, &text, "inline", None)
}

fn settle_context_state(tx: &Transaction<'_>, now: i64, run_id: i64) -> Result<(), StoreError> {
    join_thread(tx, now, run_id)?;
    set_chat_message(tx, run_id)?;
    let detail = runs::get_run(tx, run_id)?;
    let Some(context) = detail.run.context_id else {
        return Ok(());
    };
    let plan = contexts::plan_run(tx, &contexts::context_config(tx, context)?, run_id)?;
    // A new session with a person's message was told no standing part.
    if !plan.resume {
        contexts::mark_standing_sent(tx, context, run_id, "")?;
    }
    if detail.run.project_context_id.is_some() {
        if let Some((instructions, revision)) = &plan.instructions {
            let layer = prompt::render_context_layer(&prompt::ContextLayer {
                name: detail.run.context_name.unwrap_or_default(),
                resumed: plan.resume,
                instructions: Some(instructions.clone()),
                standing_sent: None,
            })?;
            let message = format!("{layer}\n\n{}", detail.message);
            runs::set_message(tx, run_id, &message, "inline", None)?;
            runs::set_context_state(tx, now, run_id, plan.resume, plan.note.as_deref())?;
            return contexts::mark_instructions_sent(tx, context, run_id, *revision);
        }
        return runs::set_context_state(tx, now, run_id, plan.resume, plan.note.as_deref());
    }
    let note = plan.instructions.is_some().then_some(
        "the first message was written by a person, so the context's instructions were not added",
    );
    runs::set_context_state(tx, now, run_id, plan.resume, note.or(plan.note.as_deref()))
}

/// Renders the first message of a run that is `starting` and stores it in
/// `tx`; a template that fails validation ends the run `failed` instead.
pub(crate) fn render_first_message(
    tx: &Transaction<'_>,
    now: i64,
    created: &mut Created,
    comment_id: Option<i64>,
    actor: Option<i64>,
    public_url: Option<&str>,
) -> Result<(), StoreError> {
    let id = created.run.id;
    join_thread(tx, now, id)?;
    created.run = runs::get_run(tx, id)?.run;
    let project = created.run.project.clone();
    // The path and the branch are known from the run's id before git has
    // made anything, so the message can name them.
    let tree = created.run.worktree_path.clone();
    let branch = created.run.branch.clone();
    let context = match created.run.context_id {
        Some(context_id) => {
            let context = contexts::context_config(tx, context_id)?;
            let plan = contexts::plan_run(tx, &context, id)?;
            Some((context, plan))
        }
        None => None,
    };
    let layer = match &context {
        Some((context, plan)) => Some(prompt::ContextLayer {
            name: spoken_name(&created.run, context),
            resumed: plan.resume,
            instructions: plan.instructions.as_ref().map(|(text, _)| text.clone()),
            standing_sent: contexts::standing_sent(tx, context.id)?,
        }),
        None => None,
    };
    let rendered = prompt::render_prompt_with(
        tx,
        now,
        &PromptRequest {
            agent_id: created.run.agent_id,
            project: &project,
            number: created.run.issue_number,
            trigger: TriggerCtx {
                kind: kind_of(created.run.reason),
                comment_id,
                actor_id: actor,
            },
            workdir: tree.as_deref(),
            branch: branch.as_deref(),
            run_id: Some(id),
            public_url,
            override_template: None,
        },
        layer.as_ref(),
    );
    match rendered {
        Ok(rendered) => {
            let text = match &context {
                Some((context, plan)) if !plan.resume => {
                    with_fork_note(tx, context.id, rendered.text.clone())?
                }
                Some((context, _)) => {
                    with_resume_note(tx, context.id, &created.run, rendered.text.clone())?
                }
                None => rendered.text.clone(),
            };
            runs::set_message(
                tx,
                id,
                &text,
                rendered.template_source.as_str(),
                rendered.template_id,
            )?;
            if let Some((context, plan)) = &context {
                runs::set_context_state(tx, now, id, plan.resume, plan.note.as_deref())?;
                if let Some((_, version)) = &plan.instructions {
                    contexts::mark_instructions_sent(tx, context.id, id, *version)?;
                }
                if !plan.resume || rendered.standing.is_some() {
                    let mark = rendered.standing.as_deref().unwrap_or("");
                    contexts::mark_standing_sent(tx, context.id, id, mark)?;
                }
            }
            run_continue::apply(tx, id, true)?;
            aurora_store::review_notes::apply(tx, id)?;
            created.run = runs::get_run(tx, id)?.run;
        }
        Err(StoreError::Rejected(Rejection::Invalid(why))) => {
            let mut outcome =
                Outcome::new(RunStatus::Failed).error(format!("prompt template invalid: {why}"));
            outcome.worktree = Some(WorktreeEnd::none("the run never started"));
            runs::finish_run(tx, now, actor, id, outcome)?;
            created.key = None;
            created.run = runs::get_run(tx, id)?.run;
        }
        Err(other) => return Err(other),
    }
    Ok(())
}

impl Runner {
    /// One scheduler pass inside `tx` (see `runs::schedule`), with the first
    /// message of each promoted run rendered in the same transaction.
    fn schedule_in_tx(&self, tx: &Transaction<'_>, now: i64) -> Result<Scheduled, StoreError> {
        let root = self.inner.config.data_dir.to_str();
        let mut done = runs::schedule(
            tx,
            now,
            &self.inner.boot_id,
            root,
            &self.limits(),
            !self.stopping(),
        )?;
        for promotion in &mut done.promoted {
            if promotion.created.run.edited {
                self.settle_context(tx, now, promotion.created.run.id)?;
                promotion.created.run = runs::get_run(tx, promotion.created.run.id)?.run;
                continue;
            }
            self.render_first_message(
                tx,
                now,
                &mut promotion.created,
                promotion.comment_id,
                promotion.actor,
            )?;
        }
        Ok(done)
    }

    // ---- the scheduler ----

    async fn schedule_loop(&self) {
        let mut halt = self.inner.halt.subscribe();
        loop {
            if self.stopping() {
                return;
            }
            match self.schedule_once().await {
                Ok(()) => {}
                Err(StoreError::Closed) => return,
                Err(err) => tracing::warn!(error = %err, "the scheduler could not run; retrying"),
            }
            tokio::select! {
                () = self.inner.wake.notified() => {}
                () = tokio::time::sleep(self.inner.config.options.schedule_every) => {}
                _ = halt.wait_for(|stopped| *stopped) => return,
            }
        }
    }

    async fn schedule_once(&self) -> Result<(), StoreError> {
        let waiting = self.inner.store.read(runs::queued_count).await?;
        if waiting == 0 {
            return Ok(());
        }
        let me = self.clone();
        let done = self
            .inner
            .store
            .write_background(move |tx| me.schedule_in_tx(tx, now_millis()))
            .await?;
        for (id, why) in &done.canceled {
            tracing::info!(run = id, %why, "queued run canceled");
        }
        if !done.promoted.is_empty() {
            failpoints::hit(Point::RunAfterPromote);
        }
        for promotion in done.promoted {
            tracing::info!(run = promotion.created.run.id, "queued run promoted");
            self.launch(promotion.created);
        }
        Ok(())
    }

    /// Starts the process of a run [`Runner::create_in_tx`] committed. Does
    /// nothing for a duplicate or a run that failed to render.
    pub fn launch(&self, created: Created) {
        let Some(key) = created.key else {
            return;
        };
        if created.run.status != RunStatus::Starting || self.stopping() {
            return;
        }
        let id = created.run.id;
        let (stop, _) = watch::channel(None);
        let (done, _) = watch::channel(false);
        let control = Arc::new(Control {
            stop,
            done,
            pid: AtomicU32::new(0),
        });
        lock(&self.inner.active).insert(id, control.clone());
        let me = self.clone();
        tokio::spawn(async move { me.supervise(id, key, control).await });
    }

    // ---- the lease reaper ----

    /// Ends every remote run whose lease ran out (`interrupted`, "worker
    /// lost", or `canceled` when a person had asked it to stop), through the
    /// store's interrupt transaction. It sleeps until the next lease runs out,
    /// at most [`REAP_AT_MOST`], so a lease shortened behind its back is still
    /// seen. Remote runs survive a restart of the server: start-up leaves
    /// them to this loop.
    async fn reap_loop(&self) {
        let mut halt = self.inner.halt.subscribe();
        loop {
            if self.stopping() {
                return;
            }
            let pause = match self.reap_once().await {
                Ok(pause) => pause,
                Err(StoreError::Closed) => return,
                Err(err) => {
                    tracing::warn!(error = %err, "the lease reaper could not run; retrying");
                    REAP_AT_MOST
                }
            };
            tokio::select! {
                () = tokio::time::sleep(pause) => {}
                _ = halt.wait_for(|stopped| *stopped) => return,
            }
        }
    }

    /// One pass; returns how long to sleep.
    async fn reap_once(&self) -> Result<Duration, StoreError> {
        let next = self
            .inner
            .store
            .read(aurora_store::remote_runs::next_expiry)
            .await?;
        let now = now_millis();
        if let Some(until) = next
            && until < now
        {
            let ended = self
                .inner
                .store
                .write_background(|tx| aurora_store::remote_runs::expire_leases(tx, now_millis()))
                .await?;
            if !ended.is_empty() {
                tracing::warn!(runs = ?ended, "remote runs lost their lease and were ended");
                // Their agents' slots are free.
                self.wake();
            }
            return Ok(Duration::ZERO);
        }
        Ok(next.map_or(REAP_AT_MOST, |until| {
            // A lease that runs out at `until` is expired from `until + 1`.
            let wait = u64::try_from(until.saturating_sub(now).saturating_add(1)).unwrap_or(0);
            Duration::from_millis(wait).min(REAP_AT_MOST)
        }))
    }

    // ---- the dispatcher ----

    async fn dispatch_loop(&self) {
        let mut halt = self.inner.halt.subscribe();
        let mut failing = false;
        loop {
            if self.stopping() {
                return;
            }
            let more = match self.poll_once().await {
                Ok(count) => {
                    failing = false;
                    count >= BATCH as usize
                }
                Err(StoreError::Closed) => return,
                Err(err) => {
                    if !failing {
                        tracing::warn!(error = %err, "the runner could not process events; retrying");
                    }
                    failing = true;
                    false
                }
            };
            if more {
                continue;
            }
            tokio::select! {
                () = tokio::time::sleep(self.inner.config.options.poll_every) => {}
                _ = halt.wait_for(|stopped| *stopped) => return,
            }
        }
    }

    /// One batch. Returns how many events it saw.
    async fn poll_once(&self) -> Result<usize, StoreError> {
        let (events, triggers) = self
            .inner
            .store
            .read(|c| {
                let events = events::poll(c, CONSUMER, Some(BATCH), &EventFilter::default())?;
                let mut triggers = Vec::new();
                for event in &events {
                    triggers.extend(agents::triggers_for_event(c, event)?);
                }
                Ok((events, triggers))
            })
            .await?;
        let Some(last) = events.last().map(|e| e.id) else {
            return Ok(0);
        };
        for trigger in triggers {
            if self.stopping() {
                return Ok(0);
            }
            self.handle_trigger(trigger).await?;
        }
        self.inner
            .store
            .write_background(move |tx| {
                events::ack_background(tx, now_millis(), CONSUMER, last).map(|_| ())
            })
            .await?;
        Ok(events.len())
    }

    async fn handle_trigger(&self, trigger: Trigger) -> Result<(), StoreError> {
        let Some((project, number)) = split_issue(&trigger.issue) else {
            tracing::warn!(issue = %trigger.issue, "a trigger names no valid issue; skipped");
            return Ok(());
        };
        let review = trigger.review;
        let question = trigger.question.then_some(trigger.comment_id).flatten();
        let mut request = StartRequest {
            agent_id: trigger.agent_id,
            project,
            number,
            reason: match trigger.reason {
                TriggerReason::Assigned => RunReason::Assigned,
                TriggerReason::Mentioned | TriggerReason::Review => RunReason::Mentioned,
            },
            trigger_event_id: Some(trigger.event_id),
            comment_id: trigger.comment_id,
            actor: trigger.actor,
            message: None,
            base_branch: None,
            context_id: None,
            context_name: None,
            fresh: false,
        };
        let runner = self.clone();
        let outcome = self
            .inner
            .store
            .write_background(move |tx| {
                // A reviewer's run uses the normal start with the reviewer prompt
                // as its first message; the agent's settings and contexts apply.
                if let Some(review) = review {
                    request.message = Some(aurora_store::reviews::reviewer_prompt(tx, review)?);
                }
                if let Some(comment) = question {
                    request.message = Some(aurora_store::questions::message(
                        tx,
                        comment,
                        request.agent_id,
                    )?);
                }
                let answering = question.map(|_| Answering::Question);
                let created = runner.create_marked(tx, now_millis(), &request, None, answering)?;
                if let Some(review) = review
                    && !created.duplicate
                {
                    card_review::mark_run(tx, created.run.id, review)?;
                    if created.run.status == RunStatus::Failed {
                        let why = "its run could not be started";
                        card_review::not_started(tx, now_millis(), review, why)?;
                    }
                }
                Ok(created)
            })
            .await;
        // A card must not wait for a reviewer that will never come.
        if let (Some(review), Err(StoreError::Rejected(why))) = (review, &outcome) {
            let why = format!("its run could not be started: {why}");
            self.inner
                .store
                .write_background(move |tx| {
                    card_review::not_started(tx, now_millis(), review, &why)
                })
                .await?;
        }
        match outcome {
            Ok(created) if created.duplicate => {
                tracing::debug!(event = trigger.event_id, "event already has its run");
            }
            Ok(created) if created.run.status == RunStatus::Queued => {
                tracing::info!(
                    run = created.run.id, issue = %trigger.issue, reason = ?trigger.reason,
                    "run queued: a limit is reached"
                );
                failpoints::hit(Point::RunAfterQueue);
                self.wake();
            }
            Ok(created) => {
                tracing::info!(
                    run = created.run.id, issue = %trigger.issue, reason = ?trigger.reason,
                    "run created"
                );
                self.launch(created);
            }
            Err(StoreError::Rejected(Rejection::Conflict(why))) if runs::is_queue_full(&why) => {
                self.inner.queue_full_drops.fetch_add(1, Ordering::SeqCst);
                tracing::warn!(event = trigger.event_id, %why, "trigger dropped: the queue is full");
            }
            Err(StoreError::Rejected(Rejection::Conflict(why))) => {
                tracing::info!(event = trigger.event_id, %why, "trigger dropped");
            }
            Err(StoreError::Rejected(why)) => {
                tracing::warn!(event = trigger.event_id, %why, "trigger refused");
            }
            Err(other) => return Err(other),
        }
        Ok(())
    }

    async fn review_loop(&self) {
        let mut halt = self.inner.halt.subscribe();
        while !self.stopping() {
            let merged = crate::card_review::step(&self.inner.store, &self.inner.review_checks);
            if let Err(err) = merged.await {
                tracing::warn!(error = %err, "could not complete a reviewed card; retrying");
            }
            tokio::select! {
                () = tokio::time::sleep(self.inner.config.options.poll_every) => {}
                _ = halt.wait_for(|stopped| *stopped) => return,
            }
        }
    }

    // ---- one run ----

    async fn supervise(&self, run_id: i64, key: String, control: Arc<Control>) {
        let inner = {
            let me = self.clone();
            let control = control.clone();
            tokio::spawn(async move { me.execute(run_id, key, control).await })
        };
        if let Err(join) = inner.await {
            let why = if join.is_panic() {
                "internal error: the run task panicked"
            } else {
                "internal error: the run task was cancelled"
            };
            tracing::error!(run = run_id, why, "run task ended abnormally");
            let pid = control.pid.load(Ordering::SeqCst);
            if pid != 0 {
                platform::kill_tree(pid).await;
            }
            self.finish(run_id, None, Outcome::new(RunStatus::Failed).error(why))
                .await;
        }
        lock(&self.inner.active).remove(&run_id);
        control.done.send_replace(true);
        // The run's slot is free: let the queue move.
        self.wake();
    }

    async fn execute(&self, run_id: i64, key: String, control: Arc<Control>) {
        failpoints::hit(Point::RunAfterCreate);
        match self.drive(run_id, &key, &control).await {
            Some((mut outcome, actor)) => {
                // Looked at before the finish transaction, so the result is
                // recorded atomically with the end of the run.
                outcome.worktree = self.settle(run_id).await;
                failpoints::hit(Point::RunBeforeFinish);
                self.finish(run_id, actor, outcome).await;
            }
            None => {
                // Someone else finished the run (a cancel); its working copy
                // is still ours to look at.
                if let Some(end) = self.settle(run_id).await {
                    self.record_worktree(run_id, end).await;
                }
            }
        }
    }

    // ---- the working copy ----

    /// A recorded folder is only touched when it is where this server would
    /// have put the run's working copy (a damaged row must never point the
    /// runner at some other folder).
    fn is_planned_path(&self, run_id: i64, target: &WorktreeTarget) -> bool {
        self.inner
            .config
            .data_dir
            .to_str()
            .map(|root| runs::worktree_dir(root, run_id))
            .as_deref()
            == Some(target.path.as_str())
    }

    /// Makes the worktree a run was planned with and records the base it
    /// started from. Anything the creation made is removed again on failure.
    async fn make_worktree(&self, run_id: i64, target: &WorktreeTarget) -> Result<(), String> {
        if !self.is_planned_path(run_id, target) {
            return Err("the planned folder is not under this server's data folder".to_string());
        }
        let request = PrepareRequest {
            source: Source::Local {
                repo: PathBuf::from(&target.repo),
            },
            path: PathBuf::from(&target.path),
            branch: target.branch.clone(),
            base: target.base_ref.clone(),
        };
        let earlier = self
            .inner
            .store
            .read(move |c| run_continue::target(c, run_id))
            .await
            .map_err(|err| format!("could not read the run: {err}"))?;
        let carried = match earlier {
            Some(earlier) => self.continue_from(run_id, &request, earlier).await?,
            None => None,
        };
        let (base_name, base) = match carried {
            // The new copy goes on from the earlier one, so its base stays the
            // earlier run's: the diff to the base shows the whole card's work.
            Some((made, earlier)) => (
                earlier.base_ref.unwrap_or(made.base_name),
                earlier.base_commit,
            ),
            None => {
                let made = self
                    .inner
                    .git
                    .prepare(&request, gitwork::TIMEOUT)
                    .await
                    .map_err(|err| err.message)?;
                (made.base_name, made.base.as_str().to_string())
            }
        };
        let recorded = self
            .inner
            .store
            .write_background(move |tx| runs::set_worktree_base(tx, run_id, &base_name, &base))
            .await;
        recorded.map_err(|err| format!("could not record the working copy: {err}"))?;
        failpoints::hit(Point::RunAfterWorktree);
        Ok(())
    }

    /// The copy of a run that goes on from earlier work: the earlier copy's
    /// state, else its revision. `None`, and recorded as such, when neither can
    /// be had and the run starts fresh. A revision a worker made that is not
    /// here is an error instead: the work exists, and a person can bring it.
    async fn continue_from(
        &self,
        run_id: i64,
        request: &PrepareRequest,
        earlier: run_continue::Earlier,
    ) -> Result<Option<(Prepared, run_continue::Earlier)>, String> {
        let record = |err: StoreError| format!("could not record the fresh start: {err}");
        let mut lost = None;
        if let Some(path) = &earlier.path {
            match self
                .inner
                .git
                .prepare_continuing(request, Path::new(path), gitwork::TIMEOUT)
                .await
            {
                Ok(made) => return Ok(Some((made, earlier))),
                Err(err) => lost = Some(err.message),
            }
        }
        if let Some(revision) = &earlier.revision {
            let made = match RevisionId::new(revision.clone()) {
                Ok(revision) => {
                    self.inner
                        .git
                        .prepare_at(request, &revision, gitwork::TIMEOUT)
                        .await
                }
                Err(err) => Err(err),
            };
            match made {
                Ok(made) => {
                    if let Some(why) = lost {
                        self.inner
                            .store
                            .write_background(move |tx| {
                                run_continue::fall_back_to_revision(tx, run_id, &why)
                            })
                            .await
                            .map_err(record)?;
                    }
                    return Ok(Some((made, earlier)));
                }
                Err(err) => {
                    let from = earlier.run_id;
                    let (worker, branch) = self
                        .inner
                        .store
                        .read(move |c| run_continue::origin(c, from))
                        .await
                        .map_err(|err| format!("could not read the run: {err}"))?;
                    if let Some(worker) = worker {
                        return Err(format!(
                            "cannot continue the card's change: its newest revision {short} was \
                             made on worker {worker} (run {from}, branch {branch}) and is not in \
                             this server's repository ({why}). Bring that branch from the \
                             worker's clone into the repository and run again, or start fresh \
                             from the base branch",
                            short = revision.get(..12).unwrap_or(revision),
                            branch = branch.as_deref().unwrap_or("unknown"),
                            why = err.message,
                        ));
                    }
                    lost = Some(err.message);
                }
            }
        }
        let why = lost.unwrap_or_else(|| "nothing of it is left".to_string());
        self.inner
            .store
            .write_background(move |tx| run_continue::fall_back(tx, run_id, &why))
            .await
            .map_err(record)?;
        Ok(None)
    }

    /// Looks at the working copy of a run whose process has ended and removes
    /// it when it has no changes. `None` when the run has none to settle.
    /// Never turns a problem into a failure of the run: when unsure it keeps.
    async fn settle(&self, run_id: i64) -> Option<WorktreeEnd> {
        let target = match self
            .inner
            .store
            .read(move |c| runs::worktree_target(c, run_id))
            .await
        {
            Ok(Some(target)) if target.state == WorktreeState::Created => target,
            Ok(_) => return None,
            Err(err) => {
                tracing::warn!(run = run_id, error = %err, "could not read the run's working copy");
                return None;
            }
        };
        let path = Path::new(&target.path);
        if !path.exists() {
            return Some(WorktreeEnd::none("the working copy was not created"));
        }
        let base = gitwork::base_revision(target.base_commit.as_deref());
        let inspected = match &base {
            Ok(base) => self
                .inner
                .git
                .changes(path, base, gitwork::TIMEOUT)
                .await
                .map_err(|err| err.message),
            Err(why) => Err(why.clone()),
        };
        let (found, base) = match (inspected, base) {
            (Ok(found), Ok(base)) => (found, base),
            (Err(why), _) | (_, Err(why)) => {
                tracing::warn!(run = run_id, %why, "could not inspect the working copy; keeping it");
                let why = crate::gitwork::scrub(&why, &target.repo);
                return Some(WorktreeEnd::kept(
                    false,
                    0,
                    0,
                    Some(format!("could not inspect the working copy: {why}")),
                ));
            }
        };
        let evidence = found.evidence();
        if found.has_changes() {
            return Some(
                WorktreeEnd::kept(true, found.changed_files(), evidence.commit_count, None)
                    .with_files(found.files(), found.unlisted)
                    .with_evidence(evidence),
            );
        }
        if !self.is_planned_path(run_id, &target) {
            return Some(
                WorktreeEnd::kept(
                    false,
                    0,
                    0,
                    Some(
                        "the working copy is not under this server's data folder; left alone"
                            .into(),
                    ),
                )
                .with_evidence(evidence),
            );
        }
        match self
            .inner
            .git
            .release(
                &Source::Local {
                    repo: PathBuf::from(&target.repo),
                },
                path,
                &target.branch,
                &base,
                gitwork::TIMEOUT,
            )
            .await
        {
            Ok(()) => Some(WorktreeEnd::removed().with_evidence(evidence)),
            Err(err) => {
                let why = err.message;
                tracing::warn!(run = run_id, %why, "could not remove the working copy; keeping it");
                let why = crate::gitwork::scrub(&why, &target.repo);
                Some(
                    WorktreeEnd::kept(
                        false,
                        0,
                        0,
                        Some(format!("could not remove the working copy: {why}")),
                    )
                    .with_evidence(evidence),
                )
            }
        }
    }

    /// Looks at the working copies interrupted runs left without anyone having
    /// looked, after a crash above all. Nothing is removed. A copy that cannot
    /// be read stays as it is and is tried again at the next start.
    async fn inspect_leftovers(&self) -> Result<(), StoreError> {
        let ids = self.inner.store.read(runs::uninspected_copies).await?;
        for run_id in ids {
            let target = self
                .inner
                .store
                .read(move |c| runs::worktree_target(c, run_id))
                .await?;
            let Some(target) = target else {
                continue;
            };
            let path = Path::new(&target.path);
            if !self.is_planned_path(run_id, &target) || !path.exists() {
                continue;
            }
            let base = match gitwork::base_revision(target.base_commit.as_deref()) {
                Ok(base) => base,
                Err(why) => {
                    tracing::warn!(run = run_id, %why, "could not inspect the kept working copy");
                    continue;
                }
            };
            let found = match self.inner.git.changes(path, &base, gitwork::TIMEOUT).await {
                Ok(found) => found,
                Err(err) => {
                    let why = err.message;
                    tracing::warn!(run = run_id, %why, "could not inspect the kept working copy");
                    continue;
                }
            };
            let evidence = found.evidence();
            let end = if found.has_changes() {
                WorktreeEnd::kept(true, found.changed_files(), evidence.commit_count, None)
                    .with_files(found.files(), found.unlisted)
            } else {
                WorktreeEnd::kept(false, 0, 0, Some(runs::INSPECTED_CLEAN.to_string()))
            }
            .with_evidence(evidence);
            self.inner
                .store
                .write_background(move |tx| runs::record_inspection(tx, run_id, &end))
                .await?;
        }
        Ok(())
    }

    /// For a run somebody else already finished.
    async fn record_worktree(&self, run_id: i64, end: WorktreeEnd) {
        let result = self
            .inner
            .store
            .write_background(move |tx| runs::record_worktree(tx, run_id, &end))
            .await;
        if let Err(err) = result {
            tracing::warn!(run = run_id, error = %err, "could not record the working copy of a finished run");
        }
    }

    /// For a run somebody else already finished: what the transcript file held
    /// once the process was gone.
    async fn record_transcript(&self, run_id: i64, end: TranscriptEnd) {
        let result = self
            .inner
            .store
            .write_background(move |tx| runs::record_transcript(tx, run_id, end))
            .await;
        if let Err(err) = result {
            tracing::warn!(run = run_id, error = %err, "could not record the transcript of a finished run");
        }
    }

    /// Records the end of a run, retrying a transient write failure.
    async fn finish(&self, run_id: i64, actor: Option<i64>, outcome: Outcome) {
        for attempt in 1..=FINISH_ATTEMPTS {
            let this = outcome.clone();
            let result = self
                .inner
                .store
                .write_background(move |tx| runs::finish_run(tx, now_millis(), actor, run_id, this))
                .await;
            match result {
                Ok(true) => return,
                Ok(false) => {
                    // Already finished by a person's cancel: keep what was captured.
                    if outcome.status == RunStatus::Canceled {
                        let this = outcome.clone();
                        let kept = self
                            .inner
                            .store
                            .write_background(move |tx| {
                                runs::record_output(
                                    tx,
                                    run_id,
                                    this.exit_code,
                                    &this.output_tail,
                                    this.truncated,
                                )
                            })
                            .await;
                        if let Err(err) = kept {
                            tracing::warn!(run = run_id, error = %err, "could not keep the output of a canceled run");
                        }
                    }
                    if let Some(usage) = outcome.usage {
                        let kept = self
                            .inner
                            .store
                            .write_background(move |tx| runs::record_usage(tx, run_id, usage))
                            .await;
                        if let Err(err) = kept {
                            tracing::warn!(run = run_id, error = %err, "could not keep the usage of a run");
                        }
                    }
                    if let Some(end) = outcome.transcript {
                        self.record_transcript(run_id, end).await;
                    }
                    if let Some(end) = outcome.worktree.clone() {
                        self.record_worktree(run_id, end).await;
                    }
                    return;
                }
                Err(StoreError::Closed) => break,
                Err(StoreError::Rejected(why)) => {
                    tracing::error!(run = run_id, %why, "could not record the end of a run");
                    return;
                }
                Err(err) => {
                    tracing::warn!(run = run_id, attempt, error = %err, "could not record the end of a run");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
        tracing::error!(
            run = run_id,
            "the end of a run could not be recorded; the next start will mark it interrupted"
        );
    }

    /// Runs the process to its end. `None` when the run was already finished
    /// by someone else (canceled before it started).
    async fn drive(
        &self,
        run_id: i64,
        key: &str,
        control: &Control,
    ) -> Option<(Outcome, Option<i64>)> {
        let fail = |text: String| Some((Outcome::new(RunStatus::Failed).error(text), None));
        let (detail, agent, context, build_key, pending, base_folder, seen, question) = match self
            .inner
            .store
            .read(move |c| {
                let detail = runs::get_run(c, run_id)?;
                let agent = agents::agent_config(c, detail.run.agent_id)?;
                let context = match detail.run.context_id {
                    Some(id) => {
                        if detail.run.project_context_id.is_some() && !aurora_store::project_contexts::launch_matches(c, id, &agent)? {
                            return Err(Rejection::Invalid("agent execution settings changed after the run was queued; start a new run".into()).into());
                        }
                        Some(contexts::context_config(c, id)?)
                    }
                    None => None,
                };
                let build_key = detail
                    .run
                    .context_id
                    .map(|id| threads::build_key(c, id))
                    .transpose()?;
                let build_key = match build_key {
                    Some(id) => Some((id, threads::build_slot(c, run_id)?)),
                    None => None,
                };
                let (pending, base_folder) = match detail.run.context_id {
                    Some(id) => (threads::pending_fork(c, id)?, threads::folder(c, id)?),
                    None => (None, None),
                };
                let seen = match detail.run.context_id {
                    Some(id) => threads::seen_commit(c, id)?,
                    None => None,
                };
                let question = aurora_store::questions::is_question(c, run_id)?;
                Ok((
                    detail, agent, context, build_key, pending, base_folder, seen, question,
                ))
            })
            .await
        {
            Ok(found) => found,
            Err(err) => return fail(format!("could not load the run: {err}")),
        };
        if detail.run.status != RunStatus::Starting {
            return None;
        }
        let Some(mut private) = agent.private.clone() else {
            return fail("the agent's command is not available".into());
        };
        // A question is answered away from any folder the agent works in.
        if question {
            private.work_dir = None;
        }
        // What a context needs from this agent program; none for a program
        // that has no provider (it runs without resuming).
        let adapter = adapter::for_agent(agent.tool.as_deref(), &private.command);
        let provider = adapter.and_then(|a| a.sessions);
        let mut resume: Option<String> = match (&context, provider) {
            (Some(context), Some(_)) if detail.run.context_resumed => context.session_ref.clone(),
            _ => None,
        };
        let mut fork = pending.filter(|_| resume.is_none() && provider.is_some());
        // Used only when the run has no working copy. A thread forked from a
        // base then uses the base's folder.
        let context_dir = match base_folder {
            Some(name) => Some(self.base_folder(&name)),
            None => (self.inner.config.options.context_folders
                && context.is_some()
                && private.work_dir.is_none())
            .then(|| {
                self.inner
                    .config
                    .data_dir
                    .join("contexts")
                    .join(detail.run.context_id.unwrap_or_default().to_string())
            }),
        };
        let timeout = self
            .inner
            .config
            .options
            .timeout_override
            .unwrap_or_else(|| {
                Duration::from_secs(u64::try_from(agent.timeout_seconds).unwrap_or(3600))
            });

        let mut tree = None;
        let mut repo_path = None;
        if detail.run.worktree_state == WorktreeState::Created {
            let target = match self
                .inner
                .store
                .read(move |c| runs::worktree_target(c, run_id))
                .await
            {
                Ok(Some(target)) => target,
                Ok(None) => return fail("could not create worktree: the run records none".into()),
                Err(err) => return fail(format!("could not load the run: {err}")),
            };
            if let Err(why) = self.make_worktree(run_id, &target).await {
                let why = crate::gitwork::scrub(&why, &target.repo);
                return fail(format!("could not create worktree: {why}"));
            }
            tree = Some((PathBuf::from(&target.path), target.branch));
            repo_path = Some(target.repo);
        }

        let RunDetail {
            run: started_run,
            message: mut first_message,
            ..
        } = detail;
        let code_dir = tree
            .as_ref()
            .map(|(path, _)| path.clone())
            .or_else(|| private.work_dir.as_ref().map(PathBuf::from));
        // What the session knows the code at: its base's commit, or for a
        // resumed one the commit it saw last.
        let known = match &fork {
            Some(fork) => fork.commit.clone(),
            None => seen.filter(|_| resume.is_some()),
        };
        if !started_run.edited
            && let Some(changes) = self
                .tell_changes(run_id, code_dir.as_deref(), known.as_deref())
                .await
        {
            first_message = changes;
        }
        let args = match spawn::context_args(
            &private.command,
            private.args,
            started_run.context_model.as_deref(),
            started_run.context_effort.as_deref(),
        ) {
            Ok(args) => args,
            Err(why) => return fail(why),
        };
        let base_url = self
            .inner
            .store
            .public_url()
            .unwrap_or_else(|| self.inner.config.listen_url.clone());
        let mcp = adapter::mcp(adapter, &args, &base_url, key);
        let mut launch = Launch {
            run_id,
            issue: started_run.issue.clone(),
            project: started_run.project.clone(),
            reason: started_run.reason.as_str(),
            command: private.command.clone(),
            args,
            mcp,
            work_dir: private.work_dir.clone(),
            tree,
            context_dir,
            build_dir: build_key.map(|(id, slot)| {
                aurora_exec::build::slot_folder(
                    &self.inner.config.data_dir,
                    id,
                    &started_run.project,
                    slot,
                )
            }),
            build_vars: aurora_exec::build::vars_from_env(),
            data_dir: self.inner.config.data_dir.clone(),
            base_url,
            secret: key.to_string(),
        };
        let session_args = |resume: &Option<String>, fork: &Option<threads::PendingFork>| {
            let mut args: Vec<String> = adapter
                .filter(|_| question)
                .map(|a| a.read_only_args.iter().map(|s| s.to_string()).collect())
                .unwrap_or_default();
            match (resume, fork, provider) {
                (Some(session), _, Some(provider)) => args.extend(provider.resume_args(session)),
                (None, Some(fork), Some(provider)) => {
                    args.extend(provider.fork_args(&fork.session));
                }
                _ => {}
            }
            args
        };
        let mut spawned = match self
            .spawn_agent(
                &launch,
                &first_message,
                session_args(&resume, &fork),
                control,
            )
            .await
        {
            Ok(spawned) => spawned,
            Err(why) => return fail(why),
        };
        failpoints::hit(Point::RunAfterSpawn);

        let tail: SharedTail = Arc::new(Mutex::new(Tail::new(OUTPUT_TAIL_BYTES)));
        // A transcript that cannot be created costs the run its transcript,
        // never the run.
        let mut scrub = Scrubber::new().key(key);
        if let Some(repo) = &repo_path {
            scrub = scrub.repository(repo);
        }
        let transcript = match TranscriptWriter::create(
            &runs::transcript_path(&self.inner.config.data_dir, run_id),
            self.inner.config.transcript_max_bytes,
            scrub,
        ) {
            Ok(writer) => Some(writer),
            Err(err) => {
                tracing::warn!(run = run_id, error = %err, "could not create the transcript file");
                None
            }
        };
        let ticker = transcript.clone().map(|writer| {
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(transcript::FLUSH_EVERY).await;
                    writer.tick();
                }
            })
        });
        let sink = |stream| transcript.clone().map(|writer| Sink { writer, stream });
        let feed = Arc::new(usage::Feed::new(adapter));
        // The session the agent reports is saved on the context as soon as it
        // is reported, so a crash later in the run loses nothing.
        let start_saver = || {
            context.as_ref().map(|context| {
                let me = self.clone();
                let context_id = context.id;
                let mut sessions = feed.sessions();
                tokio::spawn(async move {
                    while sessions.changed().await.is_ok() {
                        let session = sessions.borrow_and_update().clone();
                        if session.is_some() {
                            me.save_session(run_id, context_id, session).await;
                        }
                    }
                })
            })
        };
        let mut saver = start_saver();
        // The plan, changed lines and last action, saved as they change but
        // at most about once a second; the end saves them once more.
        let progress_saver = {
            let me = self.clone();
            let mut changes = feed.progress_changes();
            tokio::spawn(async move {
                while changes.changed().await.is_ok() {
                    tokio::time::sleep(PROGRESS_EVERY).await;
                    let progress = changes.borrow_and_update().clone();
                    me.save_progress(run_id, progress).await;
                }
            })
        };
        let mut stop = control.stop.subscribe();
        enum End {
            Exited(std::io::Result<std::process::ExitStatus>),
            TimedOut,
            Stopped(Stop),
            Budget(BudgetStop),
            Lost(String),
        }
        let max_cost = agent.max_cost_micros;
        let max_duration = agent
            .max_run_seconds
            .and_then(|s| u64::try_from(s).ok())
            .map(Duration::from_secs);
        let began = std::time::Instant::now();
        // At most two: a lost session forks the base again, and a failed fork
        // starts fresh.
        let mut restarts = 0_u8;
        let (end, code, output_tail, truncated) = loop {
            let attempt_began = std::time::Instant::now();
            let seen_before = lock(&tail).seen();
            let Spawned {
                mut child,
                contained,
                pid,
                started_at,
                stdin,
            } = spawned;
            let mut readers = Vec::new();
            if let Some(out) = child.stdout.take() {
                readers.push(tokio::spawn(pump(
                    out,
                    tail.clone(),
                    sink(Stream::Out),
                    Some(feed.clone()),
                )));
            }
            if let Some(err) = child.stderr.take() {
                readers.push(tokio::spawn(pump(
                    err,
                    tail.clone(),
                    sink(Stream::Err),
                    None,
                )));
            }
            if let Some(mut input) = child.stdin.take() {
                tokio::spawn(async move {
                    use tokio::io::AsyncWriteExt;
                    if let Some(text) = stdin {
                        // A process that does not read its input closes the pipe.
                        let _ = input.write_all(text.as_bytes()).await;
                    }
                    let _ = input.shutdown().await;
                });
            }

            let started = self
                .inner
                .store
                .write_background(move |tx| {
                    if restarts > 0 {
                        runs::set_process(tx, run_id, i64::from(pid), started_at)
                    } else {
                        runs::mark_running_process(
                            tx,
                            now_millis(),
                            run_id,
                            i64::from(pid),
                            started_at,
                        )
                    }
                })
                .await;
            let end = match started {
                Err(StoreError::Rejected(_)) => {
                    // Canceled while starting: whoever canceled already finished it.
                    contained.kill(pid).await;
                    let _ = child.kill().await;
                    if let Some(ticker) = &ticker {
                        ticker.abort();
                    }
                    if let Some(saver) = &saver {
                        saver.abort();
                    }
                    if let Some(end) =
                        finish_transcript(transcript.clone(), Some("run canceled")).await
                    {
                        self.record_transcript(run_id, end).await;
                    }
                    return None;
                }
                Err(err) => End::Lost(format!("could not record the start: {err}")),
                Ok(()) => tokio::select! {
                    status = child.wait() => End::Exited(status),
                    () = tokio::time::sleep(timeout) => End::TimedOut,
                    observed = async {
                        match max_cost {
                            Some(max) => feed.cost_above(max).await,
                            None => std::future::pending().await,
                        }
                    } => End::Budget(BudgetStop {
                        limit: BudgetLimit::Cost,
                        max: max_cost.unwrap_or_default(),
                        observed,
                    }),
                    () = async {
                        match max_duration {
                            Some(max) => tokio::time::sleep(max.saturating_sub(began.elapsed())).await,
                            None => std::future::pending().await,
                        }
                    } => End::Budget(BudgetStop {
                        limit: BudgetLimit::Duration,
                        max: max_duration.map_or(0, millis),
                        observed: millis(began.elapsed()),
                    }),
                    changed = stop.wait_for(|s| s.is_some()) => match changed {
                        Ok(reason) => End::Stopped((*reason).unwrap_or(Stop::Shutdown)),
                        Err(_) => End::Stopped(Stop::Shutdown),
                    },
                },
            };
            let mut code = None;
            match &end {
                End::Exited(Ok(status)) => {
                    code = status.code();
                    contained.release();
                }
                End::Exited(Err(_)) => contained.release(),
                End::TimedOut | End::Stopped(_) | End::Budget(_) | End::Lost(_) => {
                    contained.kill(pid).await;
                    let _ = child.kill().await;
                    if let Ok(status) = child.wait().await {
                        code = status.code();
                    }
                }
            }
            drain(readers, || lock(&tail).seen(), READER_GRACE).await;
            let (output_tail, truncated) = lock(&tail).finish();
            // A resume or a fork the agent program could not do: the saved
            // session is dropped, the run and the issue say so, and the agent
            // is started again with a first message that matches.
            let said = lock(&tail).seen().saturating_sub(seen_before);
            let mut from = output_tail
                .len()
                .saturating_sub(usize::try_from(said).unwrap_or(usize::MAX));
            while !output_tail.is_char_boundary(from) {
                from += 1;
            }
            if let (true, Some(provider), End::Exited(Ok(status)), Some(context)) =
                (resume.is_some() || fork.is_some(), provider, &end, &context)
                && restarts < 2
                && provider.resume_failed(
                    &output_tail[from..],
                    status.success(),
                    feed.session().is_some(),
                    attempt_began.elapsed(),
                )
            {
                if let Some(saver) = saver.take() {
                    saver.abort();
                }
                feed.forget_session();
                match self
                    .restart_fresh(run_id, context.id, started_run.edited, resume.is_none())
                    .await
                {
                    Ok(next) => {
                        restarts += 1;
                        resume = None;
                        fork = next.fork;
                        saver = start_saver();
                        if let Some(name) = next.folder {
                            launch.context_dir = Some(self.base_folder(&name));
                        }
                        let mut message = next.message;
                        if !started_run.edited
                            && let Some(changed) = self
                                .tell_changes(
                                    run_id,
                                    code_dir.as_deref(),
                                    fork.as_ref().and_then(|fork| fork.commit.as_deref()),
                                )
                                .await
                        {
                            message = changed;
                        }
                        match self
                            .spawn_agent(&launch, &message, session_args(&resume, &fork), control)
                            .await
                        {
                            Ok(next) => {
                                spawned = next;
                                continue;
                            }
                            Err(why) => break (End::Lost(why), code, output_tail, truncated),
                        }
                    }
                    Err(err) => {
                        tracing::warn!(run = run_id, error = %err, "could not start the context fresh");
                    }
                }
            }
            break (end, code, output_tail, truncated);
        };
        if let Some(ticker) = &ticker {
            ticker.abort();
        }
        if let Some(saver) = saver.take() {
            saver.abort();
        }
        progress_saver.abort();
        self.save_progress(run_id, feed.final_progress()).await;
        // The session the run ends with, saved again: the last report may have
        // come after the saver last looked. Only the latest run of a context
        // may write it.
        if let Some(context) = &context {
            self.save_session(run_id, context.id, feed.session()).await;
        }
        // A process that failed after the provider said its usage limit was
        // reached ended because of the limit, not because of a fault of its own.
        let limit_hit = match &end {
            End::Exited(Ok(status)) if !status.success() => feed.limit_hit(),
            End::Exited(Err(_)) => feed.limit_hit(),
            _ => None,
        };
        let marker: Option<String> = match &end {
            End::Exited(_) if limit_hit.is_some() => Some(limit_text(limit_hit.as_ref())),
            End::Exited(Ok(status)) if status.success() => None,
            End::Exited(Ok(status)) => Some(match status.code() {
                Some(code) => format!("process exited with code {code}"),
                None => "process ended by a signal".to_string(),
            }),
            End::Exited(Err(_)) => Some("could not wait for the process".to_string()),
            End::TimedOut => Some("run timed out".to_string()),
            End::Stopped(Stop::Cancel(_)) => Some("run canceled".to_string()),
            End::Stopped(Stop::Shutdown) => Some("server stopped".to_string()),
            End::Budget(stop) => Some(format!("run stopped: {}", budget_text(stop))),
            End::Lost(_) => Some("could not record the start of the run".to_string()),
        };
        let transcript_end = finish_transcript(transcript, marker.as_deref()).await;

        let mut outcome = match &end {
            End::Exited(_) if limit_hit.is_some() => {
                let mut outcome =
                    Outcome::new(RunStatus::Canceled).error(limit_text(limit_hit.as_ref()));
                outcome.limit_hit = Some(runs::LimitHit {
                    reset_at: limit_hit.and_then(|seen| seen.reset_at),
                });
                outcome
            }
            End::Exited(Ok(status)) if status.success() => Outcome::new(RunStatus::Succeeded),
            End::Exited(Ok(status)) => Outcome::new(RunStatus::Failed).error(match status.code() {
                Some(code) => format!("exited with code {code}"),
                None => "ended by a signal".to_string(),
            }),
            End::Exited(Err(err)) => Outcome::new(RunStatus::Failed)
                .error(format!("could not wait for the process: {err}")),
            End::TimedOut => Outcome::new(RunStatus::Failed)
                .error(format!("timed out after {} s", describe(timeout))),
            End::Stopped(Stop::Cancel(_)) => Outcome::new(RunStatus::Canceled),
            End::Stopped(Stop::Shutdown) => {
                Outcome::new(RunStatus::Interrupted).error("server stopped")
            }
            End::Budget(stop) => {
                let mut outcome = Outcome::new(RunStatus::Canceled).error(budget_text(stop));
                outcome.budget_stop = Some(*stop);
                outcome
            }
            End::Lost(why) => Outcome::new(RunStatus::Failed).error(why.clone()),
        };
        outcome.usage = feed.finish();
        let report = feed.final_report();
        outcome.question = report.question;
        outcome.choices = report.choices;
        outcome.refused = report.refused;
        outcome.plan_verdict = report.verdict;
        outcome.item_marks = report.items;
        outcome.statement = Some(report.statement);
        if question {
            outcome.answer = answer_of(adapter, feed.last_words(), &output_tail);
        }
        outcome.exit_code = code.map(i64::from);
        outcome.output_tail = output_tail;
        outcome.truncated = truncated;
        outcome.transcript = transcript_end;
        let actor = match end {
            End::Stopped(Stop::Cancel(actor)) => actor,
            _ => None,
        };
        Some((outcome, actor))
    }

    // ---- contexts ----

    /// Starts the agent's process for a run and notes its pid.
    async fn spawn_agent(
        &self,
        launch: &Launch,
        message: &str,
        extra_args: Vec<String>,
        control: &Control,
    ) -> Result<Spawned, String> {
        let launch = launch.clone();
        let message = message.to_string();
        let prepared = tokio::task::spawn_blocking(move || {
            spawn::prepare(&spawn::Spec {
                run_id: launch.run_id,
                issue: &launch.issue,
                project: &launch.project,
                reason: launch.reason,
                message: &message,
                command: &launch.command,
                args: &launch.args,
                work_dir: launch.work_dir.as_deref(),
                worktree: launch
                    .tree
                    .as_ref()
                    .map(|(path, branch)| (path.as_path(), branch.as_str())),
                context_dir: launch.context_dir.as_deref(),
                build: launch
                    .build_dir
                    .as_deref()
                    .map(|folder| (folder, launch.build_vars.as_slice())),
                extra_args: &extra_args,
                mcp: launch.mcp.as_ref().map(adapter::Mcp::config),
                data_dir: &launch.data_dir,
                base_url: &launch.base_url,
                key: &launch.secret,
            })
            .map(|prepared| (prepared, launch.run_id))
        })
        .await;
        let (prepared, run_id) = match prepared {
            Ok(Ok(prepared)) => prepared,
            Ok(Err(why)) => return Err(why),
            Err(_) => return Err("preparing the process failed unexpectedly".into()),
        };
        let spawn::Prepared { mut command, stdin } = prepared;
        let (child, contained) = platform::spawn(&mut command)
            .map_err(|err| format!("could not start the agent's command: {err}"))?;
        let pid = child.id().unwrap_or(0);
        control.pid.store(pid, Ordering::SeqCst);
        tracing::debug!(
            run = run_id,
            pid,
            held_by = contained.kind(),
            "agent process started"
        );
        Ok(Spawned {
            child,
            contained,
            pid,
            started_at: process_identity(pid),
            stdin,
        })
    }

    /// Saves the session a run reported (or, `None`, only that the run used
    /// the context) on its context. A failure is logged without the session
    /// and never fails the run.
    async fn save_progress(&self, run_id: i64, progress: runs::Progress) {
        if progress == runs::Progress::default() {
            return;
        }
        let result = self
            .inner
            .store
            .write_background(move |tx| runs::record_progress(tx, run_id, &progress).map(|_| ()))
            .await;
        if let Err(err) = result {
            tracing::warn!(run = run_id, error = %err, "could not save the progress of a run");
        }
    }

    async fn save_session(&self, run_id: i64, context_id: i64, session: Option<String>) {
        let result = self
            .inner
            .store
            .write_background(move |tx| {
                contexts::record_use(tx, now_millis(), context_id, run_id, session.as_deref())
                    .map(|_| ())
            })
            .await;
        if let Err(err) = result {
            tracing::warn!(run = run_id, context = context_id, error = %err, "could not save the context's session");
        }
    }

    /// See [`start_over`].
    async fn restart_fresh(
        &self,
        run_id: i64,
        context_id: i64,
        edited: bool,
        forked: bool,
    ) -> Result<StartOver, StoreError> {
        let public_url = self.inner.store.public_url();
        self.inner
            .store
            .write_background(move |tx| {
                start_over(
                    tx,
                    now_millis(),
                    run_id,
                    context_id,
                    edited,
                    forked,
                    public_url.as_deref(),
                )
            })
            .await
    }

    /// Where a thread forked from a base runs on this computer.
    fn base_folder(&self, name: &str) -> PathBuf {
        self.inner.config.data_dir.join("base-folders").join(name)
    }

    /// Tells a forked or resumed session what changed in the code since
    /// `commit`: the run's first message with that added, `None` when there is
    /// nothing to add.
    async fn tell_changes(
        &self,
        run_id: i64,
        code: Option<&Path>,
        commit: Option<&str>,
    ) -> Option<String> {
        let commit = commit?;
        let changes = self.inner.git.changes_since(code?, commit).await;
        let written = self
            .inner
            .store
            .write_background(move |tx| {
                runs::append_message(tx, run_id, &changes)?;
                Ok(runs::get_run(tx, run_id)?.message)
            })
            .await;
        match written {
            Ok(message) => Some(message),
            Err(err) => {
                tracing::warn!(run = run_id, error = %err, "could not tell a run what changed in the code");
                None
            }
        }
    }

    // ---- cancel and shutdown ----

    /// Stops the process of a run a person canceled. The cancel itself (the
    /// run becomes `canceled`, its key is revoked) is `runs::finish_run` in the
    /// request's own transaction; this only ends the process afterwards and
    /// returns once the run is settled (or after a few seconds).
    pub async fn stop_process(&self, run_id: i64, actor: Option<i64>) {
        self.stop_and_wait(run_id, actor, STOP_WAIT).await;
    }

    /// [`Self::stop_process`] for a request that answers with the settled run.
    pub(crate) async fn stop_and_settle(&self, run_id: i64, actor: Option<i64>) {
        self.stop_and_wait(run_id, actor, SETTLE_WAIT).await;
    }

    async fn stop_and_wait(&self, run_id: i64, actor: Option<i64>, wait: Duration) {
        let control = lock(&self.inner.active).get(&run_id).cloned();
        if let Some(control) = control {
            let mut done = control.done.subscribe();
            control.stop.send_replace(Some(Stop::Cancel(actor)));
            let _ = tokio::time::timeout(wait, done.wait_for(|d| *d)).await;
        }
    }

    /// Stops the dispatcher, kills the children and marks their runs
    /// `interrupted`, within the shutdown budget.
    pub async fn shutdown(&self) {
        self.inner.stopping.store(true, Ordering::SeqCst);
        self.inner.halt.send_replace(true);
        let controls: Vec<Arc<Control>> = lock(&self.inner.active).values().cloned().collect();
        let mut waits = Vec::new();
        for control in &controls {
            let mut done = control.done.subscribe();
            control.stop.send_replace(Some(Stop::Shutdown));
            waits.push(async move {
                let _ = done.wait_for(|d| *d).await;
            });
        }
        let all_done = async {
            for wait in waits {
                wait.await;
            }
        };
        if tokio::time::timeout(SHUTDOWN_WAIT, all_done).await.is_err() {
            tracing::warn!(
                "some runs did not stop in time; the final sweep marks them interrupted"
            );
        }
        self.stop_all_builds().await;
        self.inner.review_checks.stop_all();
        let handle = lock(&self.inner.reviews).take();
        if let Some(handle) = handle {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        let handle = lock(&self.inner.dispatcher).take();
        if let Some(handle) = handle {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        let handle = lock(&self.inner.scheduler).take();
        if let Some(handle) = handle {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        let handle = lock(&self.inner.reaper).take();
        if let Some(handle) = handle {
            let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
        }
        let boot = self.inner.boot_id.clone();
        match self
            .inner
            .store
            .write_background(move |tx| runs::interrupt_boot(tx, now_millis(), &boot))
            .await
        {
            Ok(done) if !done.is_empty() => {
                tracing::info!(runs = ?done, "marked unfinished runs interrupted");
            }
            Ok(_) => {}
            Err(err) => tracing::error!(error = %err, "could not mark unfinished runs interrupted"),
        }
    }

    /// How many runs have a live task, for tests.
    pub fn live_runs(&self) -> usize {
        lock(&self.inner.active).len()
    }

    /// Whether the runner is still working on `run_id`: its process, its
    /// transcript and, after a cancel, settling it. A run that is finished in
    /// the database but live here still has output to come (its end marker).
    pub fn is_live(&self, run_id: i64) -> bool {
        lock(&self.inner.active).contains_key(&run_id)
    }

    /// The size cap of one run's transcript file.
    pub fn transcript_max_bytes(&self) -> u64 {
        self.inner.config.transcript_max_bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_keys_split_at_the_last_dash() {
        assert_eq!(split_issue("TRK-12"), Some(("TRK".into(), 12)));
        assert_eq!(split_issue("A-B-3"), Some(("A-B".into(), 3)));
        assert_eq!(split_issue("TRK-0"), None);
        assert_eq!(split_issue("TRK"), None);
        assert_eq!(split_issue("TRK-x"), None);
    }

    #[tokio::test]
    async fn a_task_that_panics_is_started_again_and_one_that_returns_is_not() {
        let starts = Arc::new(AtomicU32::new(0));
        let counter = starts.clone();
        keep_running("test", Duration::from_millis(1), move || {
            let counter = counter.clone();
            async move {
                if counter.fetch_add(1, Ordering::SeqCst) < 2 {
                    panic!("deliberate");
                }
            }
        })
        .await;
        assert_eq!(
            starts.load(Ordering::SeqCst),
            3,
            "two panics, then a clean end"
        );
    }

    #[test]
    fn timeouts_read_naturally() {
        assert_eq!(describe(Duration::from_secs(3600)), "3600");
        assert_eq!(describe(Duration::from_millis(1500)), "1.5");
    }
}
