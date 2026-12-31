//! The routes a worker calls with its own key: the poll (heartbeat, settings,
//! stops and at most one claimed run) and the reports on a run it holds. The
//! rules live in `aurora_store::remote_runs`; see "Remote runs" in
//! `docs/api.md`.
//!
//! Only a worker key gets in; every other key, the owner's included, is
//! refused, so a person cannot claim runs or report for a worker by hand.
//!
//! **The long poll.** A poll that asks to wait (`wait_secs`) and finds nothing
//! to say is held: each pass runs in a writer transaction that is rolled back
//! when it has nothing to answer, so the request id is recorded exactly once,
//! by the pass that answers. Between passes only reads run
//! (`remote_runs::worth_polling`), so a waiting worker costs the writer
//! nothing while the queue is quiet. Shutdown answers every waiting poll at
//! once (see [`Polls`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use aurora_store::agents;
use aurora_store::contexts;
use aurora_store::outcome::RepoEvidence;
use aurora_store::questions;
use aurora_store::remote_base_builds;
use aurora_store::remote_runs::{self, Beat, Held, MadeCopy};
use aurora_store::request_log::{self, Reply};
use aurora_store::run_continue;
use aurora_store::runs::{self, Outcome, RunStatus, WorktreeEnd, WorktreeState};
use aurora_store::rusqlite::Transaction;
use aurora_store::threads;
use aurora_store::worker_folders;
use aurora_store::workers::{self, SettingsVersion, Tool};
use aurora_store::{Rejection, Store, StoreError, now_millis};
use axum::Extension;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;

use crate::auth::{Access, no_store};
use crate::idem;
use crate::routes::{ApiError, ApiJson, ApiResult};
use crate::runner::{self, adapter, render_first_message, settle_context, spawn};
use crate::shield::Guard;
use crate::transcript;
use crate::worker_builds::{self, BuildSpec, HeldBuild};
use crate::worker_output::Outputs;

/// The longest a poll is held.
pub const MAX_WAIT: Duration = Duration::from_secs(25);
/// How often a held poll looks again.
const RECHECK: Duration = Duration::from_millis(500);
/// Runs a claim may pass over in one poll because their first message could
/// not be rendered (each ends `failed`); the next poll goes on.
const MAX_CLAIM_ATTEMPTS: usize = 5;

const NO_PUBLIC_URL: &str = "this server has no public URL (--public-url), so it hands no runs \
                             to workers: an agent on another machine could not reach it";

/// Ends held polls when the server shuts down, so the HTTP drain does not
/// wait for them. Cheap to clone.
#[derive(Clone)]
pub struct Polls {
    stop: Arc<watch::Sender<bool>>,
}

impl Default for Polls {
    fn default() -> Self {
        Polls {
            stop: Arc::new(watch::channel(false).0),
        }
    }
}

impl Polls {
    /// Every held poll answers now; new ones do not wait.
    pub fn stop_all(&self) {
        self.stop.send_replace(true);
    }

    fn stopping(&self) -> bool {
        *self.stop.borrow()
    }
}

/// The worker the key belongs to; `403` for any other key.
fn worker_of(access: &Access) -> ApiResult<i64> {
    match access {
        Access::Worker(id) => Ok(*id),
        _ => Err(StoreError::from(Rejection::Forbidden(
            "only a worker key can call the worker routes".into(),
        ))
        .into()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HeldRun {
    run_id: i64,
    lease_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PollBody {
    /// The runs the worker holds, each with the lease it was given.
    #[serde(default)]
    runs: Vec<HeldRun>,
    /// What the worker found of its tools; absent leaves the last report.
    tools: Option<Vec<Tool>>,
    /// The worker makes a run's copy at `start` of the spec. One that does
    /// not say so is given no run that needs it.
    #[serde(default)]
    starts_at_revision: bool,
    /// The builds of team bases the worker holds.
    #[serde(default)]
    builds: Vec<HeldBuild>,
    /// The worker can build a team's base. One that does not say so is given
    /// none.
    #[serde(default)]
    builds_bases: bool,
    /// The worker removes the folders of removed threads. One that does not say
    /// so is told of none.
    #[serde(default)]
    removes_folders: bool,
    /// The context ids whose folders it has removed since it was told.
    #[serde(default)]
    removed_contexts: Vec<i64>,
    /// Those it was told of and could not remove yet.
    #[serde(default)]
    kept_contexts: Vec<i64>,
    /// Hold the answer up to this long (at most 25 s) while there is nothing
    /// to say; only when the worker has a free slot.
    #[serde(default)]
    wait_secs: u64,
}

impl PollBody {
    fn held(&self) -> Vec<Held> {
        self.runs
            .iter()
            .map(|run| Held {
                run_id: run.run_id,
                lease_id: run.lease_id.clone(),
            })
            .collect()
    }
}

/// Everything a worker needs to start a claimed run. Tool knowledge stays
/// here: the arguments already carry the context's model and effort, and
/// `extra_args` the tool's resume arguments.
#[derive(Serialize)]
struct RunSpec {
    run_id: i64,
    lease_id: String,
    lease_until: i64,
    /// The run's own key, shown once; revoked when the run ends.
    key: String,
    issue: String,
    project: String,
    reason: &'static str,
    agent_id: i64,
    agent: String,
    tool: String,
    command: String,
    args: Vec<String>,
    extra_args: Vec<String>,
    /// The base's folder (under `base-folders`) a forked thread without a
    /// working copy runs in, instead of the context's own.
    thread_folder: Option<String>,
    /// The commit the session knows the code at (the forked base's, or the one
    /// a resumed thread saw last): the worker adds to the message what changed
    /// in its copy since.
    changes_since: Option<String>,
    /// What the program prints when `extra_args` name a session it cannot
    /// continue: the worker then asks for a new start.
    gone: Option<&'static str>,
    /// The MCP config file the tool's adapter asks for (it holds the key):
    /// the worker writes `text` privately as the run's `mcp.json`, substitutes
    /// `{mcp_config}` and adds `args` after the agent's own.
    mcp: Option<adapter::Mcp>,
    work_dir: Option<String>,
    message: String,
    /// `None` for a run with a working copy, so that a worker of any version
    /// starts it there and not in a context's folder.
    context_id: Option<i64>,
    /// Names the build folder: a team's threads in a project share one.
    build_key: Option<i64>,
    /// Which of those folders: runs at once never share one.
    build_slot: i64,
    /// The working copy to make, when the run has one (`clone_url` is set):
    /// `branch` is the new branch, made from `base_branch` (`None`: the
    /// repository's default) in the worker's clone of `clone_url`, under its
    /// working folder; `started` says where. No credential is ever part of
    /// it: the worker's git uses its own account's.
    branch: Option<String>,
    base_branch: Option<String>,
    clone_url: Option<String>,
    /// The earlier work the copy starts from instead of `base_branch`.
    start: Option<Start>,
    timeout_seconds: i64,
    max_run_seconds: Option<i64>,
    /// The address the agent reaches the server at; MCP is `<server_url>/mcp`.
    server_url: String,
}

/// The revision a run continues from. The worker must have it in its clone or
/// get it from `clone_url`; else the run fails.
#[derive(Serialize)]
struct Start {
    revision: String,
    /// What the run's changes are measured from: the earlier run's base.
    base_ref: Option<String>,
    base_commit: String,
    /// Where the revision is, for the failure message: the run that made it,
    /// its branch and its worker (`None`: the server).
    run_id: i64,
    branch: Option<String>,
    worker: Option<String>,
}

fn start_of(tx: &Transaction<'_>, run_id: i64) -> Result<Option<Start>, StoreError> {
    let Some(earlier) = run_continue::target(tx, run_id)? else {
        return Ok(None);
    };
    let Some(revision) = earlier.revision else {
        return Ok(None);
    };
    let (worker, branch) = run_continue::origin(tx, earlier.run_id)?;
    Ok(Some(Start {
        revision,
        base_ref: earlier.base_ref,
        base_commit: earlier.base_commit,
        run_id: earlier.run_id,
        branch,
        worker,
    }))
}

#[derive(Serialize)]
struct PollAnswer {
    settings: SettingsVersion,
    #[serde(flatten)]
    beat: Beat,
    free_slots: i64,
    offer: Option<RunSpec>,
    /// A build of a team's base to make; at most one of this and `offer`.
    build: Option<BuildSpec>,
    /// Folders `contexts/<id>` of removed threads for the worker to remove.
    remove_contexts: Vec<i64>,
    #[serde(flatten)]
    builds: remote_base_builds::Beat,
    #[serde(skip_serializing_if = "Option::is_none")]
    notice: Option<&'static str>,
}

/// How a run's program is told which session to start from.
struct SessionStart {
    extra_args: Vec<String>,
    thread_folder: Option<String>,
    changes_since: Option<String>,
    gone: Option<&'static str>,
}

fn session_start(
    tx: &Transaction<'_>,
    run_id: i64,
    context: Option<i64>,
    resumed: bool,
    folder_needed: bool,
    adapter: Option<&'static adapter::Adapter>,
) -> Result<SessionStart, StoreError> {
    let mut start = SessionStart {
        extra_args: Vec::new(),
        thread_folder: None,
        changes_since: None,
        gone: None,
    };
    let Some(context) = context else {
        return Ok(start);
    };
    let edited: bool = tx.query_row("SELECT edited FROM run WHERE id = ?1", [run_id], |row| {
        row.get(0)
    })?;
    if folder_needed {
        start.thread_folder = threads::folder(tx, context)?;
    }
    let Some(provider) = adapter.and_then(|a| a.sessions) else {
        return Ok(start);
    };
    if resumed {
        if let Some(session) = contexts::context_config(tx, context)?.session_ref {
            start.extra_args = provider.resume_args(&session);
            start.changes_since = threads::seen_commit(tx, context)?.filter(|_| !edited);
        }
    } else if let Some(fork) = threads::pending_fork(tx, context)? {
        start.extra_args = provider.fork_args(&fork.session);
        start.changes_since = fork.commit.filter(|_| !edited);
    }
    start.gone = (!start.extra_args.is_empty()).then_some(provider.gone_text);
    Ok(start)
}

/// Keeps the program of a question's run from changing anything.
fn read_only(session: &mut SessionStart, adapter: Option<&'static adapter::Adapter>) {
    let args = adapter.map_or(&[][..], |a| a.read_only_args);
    session
        .extra_args
        .splice(0..0, args.iter().map(|arg| arg.to_string()));
}

type Said = (
    crate::runner::adapter::claude::provider::report::FinalReport,
    Option<String>,
);

/// What a finished run said at its end and, for a question's run, what it
/// answered: both read back from its output as the worker streamed it.
async fn said(store: &Store, run_id: i64) -> ApiResult<Option<Said>> {
    let (agent, question) = store
        .read(move |c| {
            let agent = agents::agent_config(c, runs::get_run(c, run_id)?.run.agent_id)?;
            Ok((agent, questions::is_question(c, run_id)?))
        })
        .await?;
    let adapter = adapter::for_agent(
        agent.tool.as_deref(),
        agent.private.as_ref().map_or("", |p| p.command.as_str()),
    );
    let path = runs::transcript_path(&transcript::data_dir(store), run_id);
    let read = tokio::task::spawn_blocking(move || -> std::io::Result<_> {
        let feed = runner::usage::Feed::new(adapter);
        let mut printed = String::new();
        let mut at = 0;
        while let Some(page) = transcript::read_page(&path, at, transcript::MAX_PAGE_BYTES)? {
            for entry in page.entries.iter().filter(|entry| entry.s == "o") {
                feed.push(entry.d.as_bytes());
                printed.push_str(&entry.d);
            }
            if page.at_end || page.next == at {
                break;
            }
            at = page.next;
        }
        feed.finish();
        let answer = question
            .then(|| runner::answer_of(adapter, feed.last_words(), &printed))
            .flatten();
        Ok((feed.final_report(), answer))
    })
    .await;
    match read {
        Ok(Ok(said)) => Ok(Some(said)),
        Ok(Err(err)) => {
            tracing::warn!(run = run_id, error = %err, "could not read what a run said");
            Ok(None)
        }
        Err(err) => {
            tracing::warn!(run = run_id, error = %err, "could not read what a run said");
            Ok(None)
        }
    }
}

/// The most of a worker's account of the code's changes that is kept.
const MAX_CHANGES_CHARS: usize = 8000;

fn add_changes(tx: &Transaction<'_>, run_id: i64, changes: &str) -> Result<(), StoreError> {
    let text: String = changes.chars().take(MAX_CHANGES_CHARS).collect();
    runs::append_message(tx, run_id, &text)
}

/// The run could not continue or fork its session: a new start, as a local
/// run makes it.
fn restart(tx: &Transaction<'_>, run_id: i64, server_url: &str) -> Result<Value, StoreError> {
    let run = runs::get_run(tx, run_id)?.run;
    let Some(context) = run.context_id else {
        return Err(Rejection::Conflict("the run has no session to start over".into()).into());
    };
    let edited: bool = tx.query_row("SELECT edited FROM run WHERE id = ?1", [run_id], |row| {
        row.get(0)
    })?;
    let next = runner::start_over(
        tx,
        now_millis(),
        run_id,
        context,
        edited,
        !run.context_resumed,
        Some(server_url),
    )?;
    let agent = agents::agent_config(tx, run.agent_id)?;
    let command = agent.private.as_ref().map_or("", |p| p.command.as_str());
    let adapter = adapter::for_agent(agent.tool.as_deref(), command);
    let question = questions::is_question(tx, run_id)?;
    let folder_needed = run.worktree_state == WorktreeState::None
        && (question || agent.private.as_ref().is_none_or(|p| p.work_dir.is_none()));
    let mut session = session_start(tx, run_id, Some(context), false, folder_needed, adapter)?;
    if question {
        read_only(&mut session, adapter);
    }
    Ok(json!({
        "message": next.message,
        "extra_args": session.extra_args,
        "thread_folder": session.thread_folder,
        "changes_since": session.changes_since,
        "gone": session.gone,
    }))
}

/// The spec of a claimed run whose first message is rendered.
fn spec_of(
    tx: &Transaction<'_>,
    claimed: &remote_runs::Claimed,
    key: &str,
    server_url: &str,
) -> Result<RunSpec, StoreError> {
    let detail = runs::get_run(tx, claimed.promotion.created.run.id)?;
    let run = detail.run;
    let agent = agents::agent_config(tx, run.agent_id)?;
    let mut private = agent
        .private
        .ok_or_else(|| StoreError::from(Rejection::Invalid("the agent has no command".into())))?;
    let question = questions::is_question(tx, run.id)?;
    // A question is answered away from any folder the agent works in.
    if question {
        private.work_dir = None;
    }
    let args = spawn::context_args(
        &private.command,
        private.args,
        run.context_model.as_deref(),
        run.context_effort.as_deref(),
    )
    .map_err(|why| StoreError::from(Rejection::Invalid(why)))?;
    let adapter = adapter::for_agent(agent.tool.as_deref(), &private.command);
    let mcp = adapter::mcp(adapter, &args, server_url, key);
    let (requested_base, base_ref, clone_url): (Option<String>, Option<String>, Option<String>) =
        tx.query_row(
            "SELECT requested_base_branch, base_ref,
                    CASE WHEN worktree_state = 'created' THEN worktree_repo END
             FROM run WHERE id = ?1",
            [run.id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
    let has_copy = clone_url.is_some();
    let folder_needed = !has_copy && private.work_dir.is_none();
    let mut session = session_start(
        tx,
        run.id,
        run.context_id,
        run.context_resumed,
        folder_needed,
        adapter,
    )?;
    if question {
        read_only(&mut session, adapter);
    }
    // For a run with a working copy, `base_ref` already holds the run's own
    // request or the project's setting.
    let base_branch = if has_copy { base_ref } else { requested_base };
    let start = if has_copy {
        start_of(tx, run.id)?
    } else {
        None
    };
    Ok(RunSpec {
        start,
        run_id: run.id,
        lease_id: claimed.lease_id.clone(),
        lease_until: claimed.lease_until,
        key: key.to_string(),
        issue: run.issue,
        project: run.project,
        reason: run.reason.as_str(),
        agent_id: agent.id,
        agent: agent.name,
        tool: agent.tool.unwrap_or_default(),
        command: private.command,
        args,
        extra_args: session.extra_args,
        thread_folder: session.thread_folder,
        changes_since: session.changes_since,
        gone: session.gone,
        mcp,
        work_dir: private.work_dir,
        message: detail.message,
        context_id: run.context_id.filter(|_| folder_needed),
        build_key: run
            .context_id
            .map(|id| threads::build_key(tx, id))
            .transpose()?,
        build_slot: threads::build_slot(tx, run.id)?,
        branch: run.branch,
        base_branch,
        clone_url,
        timeout_seconds: agent.timeout_seconds,
        max_run_seconds: agent.max_run_seconds,
        server_url: server_url.to_string(),
    })
}

/// Claims a run and renders its first message, in `tx`.
fn claim_one(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    server_url: &str,
) -> Result<Option<RunSpec>, StoreError> {
    for _ in 0..MAX_CLAIM_ATTEMPTS {
        // Claims are tied to their worker and lease, not to a boot.
        let Some(mut claimed) = remote_runs::claim(tx, now, worker_id, "worker")? else {
            return Ok(None);
        };
        let promotion = &mut claimed.promotion;
        if promotion.created.run.edited {
            settle_context(tx, now, promotion.created.run.id)?;
        } else {
            render_first_message(
                tx,
                now,
                &mut promotion.created,
                promotion.comment_id,
                promotion.actor,
                Some(server_url),
            )?;
        }
        let Some(key) = promotion.created.key.clone() else {
            continue;
        };
        return spec_of(tx, &claimed, &key, server_url).map(Some);
    }
    Ok(None)
}

/// One pass of a poll. `Ok(None)` when there is nothing to answer and the
/// poll may wait: the caller then rolls the pass back.
fn poll_pass(
    tx: &Transaction<'_>,
    worker_id: i64,
    address: &str,
    body: &PollBody,
    server_url: Option<&str>,
    last: bool,
) -> Result<Option<PollAnswer>, StoreError> {
    let now = now_millis();
    if let Some(tools) = &body.tools {
        workers::record_tools(tx, now, worker_id, tools)?;
    }
    remote_runs::record_start_support(tx, worker_id, body.starts_at_revision)?;
    let beat = remote_runs::heartbeat(tx, now, worker_id, Some(address), &body.held())?;
    remote_base_builds::record_support(tx, worker_id, body.builds_bases)?;
    let builds =
        remote_base_builds::heartbeat(tx, now, worker_id, &worker_builds::held(&body.builds))?;
    worker_folders::removed(tx, worker_id, &body.removed_contexts)?;
    let remove_contexts = if body.removes_folders {
        worker_folders::pending(tx, worker_id, &body.kept_contexts)?
    } else {
        Vec::new()
    };
    // A build before a run: a person is waiting for it.
    let (build, offer, notice) = match server_url {
        Some(url) => match worker_builds::claim(tx, now, worker_id, url)? {
            Some(build) => (Some(build), None, None),
            None => (None, claim_one(tx, now, worker_id, url)?, None),
        },
        None => (None, None, Some(NO_PUBLIC_URL)),
    };
    let news = offer.is_some()
        || build.is_some()
        || !beat.abandon.is_empty()
        || !beat.cancel.is_empty()
        || !builds.abandon_builds.is_empty()
        || !builds.cancel_builds.is_empty()
        || !remove_contexts.is_empty()
        // Committed at once: rolled back, `worth_polling` would see them still
        // owed and write twice a second.
        || !body.removed_contexts.is_empty();
    if !news && !last {
        return Ok(None);
    }
    Ok(Some(PollAnswer {
        settings: workers::settings(tx, worker_id)?,
        free_slots: remote_runs::free_slots(tx, worker_id)?,
        beat,
        offer,
        build,
        remove_contexts,
        builds,
        notice,
    }))
}

/// The answer as sent, and as kept for a replay: the run's key and its
/// first message are not stored, so a replay names the claimed run and its
/// lease and says the spec was shown once.
fn poll_reply(answer: &PollAnswer) -> Result<Reply, StoreError> {
    let body = serde_json::to_string(answer)?;
    if answer.offer.is_none() && answer.build.is_none() {
        return Ok(Reply::new(StatusCode::OK.as_u16(), body));
    }
    let mut stored = serde_json::to_value(answer)?;
    if let Some(offer) = stored.get_mut("offer").filter(|offer| !offer.is_null()) {
        *offer = json!({
            "run_id": offer["run_id"],
            "lease_id": offer["lease_id"],
            "lease_until": offer["lease_until"],
            "replayed": true,
            "note": "this request was already answered; the run's spec and key were shown once",
        });
    }
    if let Some(build) = stored.get_mut("build").filter(|build| !build.is_null()) {
        *build = json!({
            "build_id": build["build_id"],
            "lease_id": build["lease_id"],
            "lease_until": build["lease_until"],
            "replayed": true,
            "note": "this request was already answered; the build's spec was shown once",
        });
    }
    Ok(Reply {
        status: StatusCode::OK.as_u16(),
        body,
        stored_body: Some(stored.to_string()),
        keep: false,
    })
}

/// `POST /worker/poll`: the heartbeat. Renews the leases of the runs the
/// worker lists, says which to abandon and which a person asked to stop,
/// carries the current settings and claims at most one run.
pub(crate) async fn poll(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    Extension(polls): Extension<Polls>,
    guard: Guard,
    ApiJson(body): ApiJson<PollBody>,
) -> ApiResult<Response> {
    let worker_id = worker_of(&access)?;
    let key = idem::request_key();
    let address = guard.ip.to_string();
    let body = Arc::new(body);
    let server_url = store.public_url();
    let wait = Duration::from_secs(body.wait_secs).min(MAX_WAIT);
    let free = store
        .read(move |c| remote_runs::free_slots(c, worker_id))
        .await?;
    let deadline = Instant::now() + if free > 0 { wait } else { Duration::ZERO };
    let mut stop = polls.stop.subscribe();
    loop {
        let last = Instant::now() >= deadline || polls.stopping();
        let quiet = Arc::new(AtomicBool::new(false));
        let (flag, key, address, pass_body, url) = (
            quiet.clone(),
            key.clone(),
            address.clone(),
            body.clone(),
            server_url.clone(),
        );
        let retention = store.request_retention();
        let outcome = store
            .write(move |tx| {
                request_log::run(
                    tx,
                    key.as_ref(),
                    now_millis(),
                    retention,
                    || match poll_pass(tx, worker_id, &address, &pass_body, url.as_deref(), last)? {
                        Some(answer) => poll_reply(&answer),
                        None => {
                            flag.store(true, Ordering::SeqCst);
                            Err(StoreError::from(Rejection::Conflict(
                                "nothing to answer yet".into(),
                            )))
                        }
                    },
                )
            })
            .await;
        match outcome {
            Ok(run) => return Ok(no_store(idem::respond(run))),
            Err(_) if quiet.load(Ordering::SeqCst) => {}
            Err(err) => return Err(err.into()),
        }
        // Wait until something may have changed, the time is up or the
        // server stops.
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || polls.stopping() {
                break;
            }
            tokio::select! {
                () = tokio::time::sleep(RECHECK.min(left)) => {}
                _ = stop.changed() => {}
            }
            let held = body.held();
            let builds = worker_builds::held(&body.builds);
            let kept = body.removes_folders.then(|| body.kept_contexts.clone());
            let worth = store
                .read(move |c| {
                    let now = now_millis();
                    if let Some(kept) = kept
                        && !worker_folders::pending(c, worker_id, &kept)?.is_empty()
                    {
                        return Ok(true);
                    }
                    Ok(remote_runs::worth_polling(c, now, worker_id, &held)?
                        || remote_base_builds::worth_polling(c, now, worker_id, &builds)?)
                })
                .await?;
            if worth {
                break;
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StartedBody {
    lease_id: String,
    pid: i64,
    /// The working copy the worker made, for a run whose spec asked for one.
    worktree: Option<MadeCopyBody>,
    /// What changed in the code since the base, as added to the message.
    changes: Option<String>,
    /// The program could not continue or fork the session it was given: the
    /// answer's `restart` says how to start it again.
    #[serde(default)]
    fresh: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MadeCopyBody {
    path: String,
    base_ref: String,
    base_commit: String,
}

/// `POST /worker/runs/{id}/started`: the worker started the run's process.
pub(crate) async fn started(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    Path(run_id): Path<i64>,
    ApiJson(body): ApiJson<StartedBody>,
) -> ApiResult<Response> {
    let worker_id = worker_of(&access)?;
    if body.pid <= 0 {
        return Err(invalid("pid must be a positive number"));
    }
    let copy = body.worktree.map(|copy| MadeCopy {
        path: copy.path,
        base_ref: copy.base_ref,
        base_commit: copy.base_commit,
    });
    let server_url = store.public_url().unwrap_or_default();
    idem::json(&store, StatusCode::OK, move |tx| {
        let now = now_millis();
        let changed = remote_runs::started(
            tx,
            now,
            worker_id,
            run_id,
            &body.lease_id,
            body.pid,
            copy.as_ref(),
        )?;
        if changed && let Some(changes) = &body.changes {
            add_changes(tx, run_id, changes)?;
        }
        let mut answer = json!({ "run": report_view(tx, run_id)?, "changed": changed });
        if body.fresh && !changed {
            answer["restart"] = restart(tx, run_id, &server_url)?;
        }
        Ok(answer)
    })
    .await
}

/// How the worker says a run's process ended.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum End {
    /// The process exited by itself; `exit_code` says how.
    Exited,
    /// The worker killed it at the agent's timeout.
    TimedOut,
    /// The worker stopped it because a person asked (a poll said `cancel`).
    Canceled,
    /// The process could not be started.
    NotStarted,
    /// The working copy could not be made (a clone or fetch failed, the base
    /// branch is missing): the process was never started.
    WorkingCopyFailed,
}

/// What became of the working copy, as the worker found it after the process
/// ended. The same rules as the server's own runs: removed only when it has
/// no changes, kept otherwise.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum CopyState {
    /// It was never made.
    None,
    Removed,
    Kept,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CopyEnd {
    state: CopyState,
    #[serde(default)]
    has_changes: bool,
    #[serde(default)]
    changed_files: i64,
    /// Commits beyond the base commit.
    #[serde(default)]
    ahead: i64,
    note: Option<String>,
    #[serde(default)]
    files: Vec<String>,
    #[serde(default)]
    files_cut: bool,
    evidence: Option<RepoEvidence>,
}

impl CopyEnd {
    fn into_end(self) -> WorktreeEnd {
        let note = self
            .note
            .filter(|note| !note.trim().is_empty())
            .map(|note| note.chars().take(300).collect::<String>());
        let mut end = match self.state {
            CopyState::None => {
                WorktreeEnd::none(note.unwrap_or_else(|| "the working copy was not made".into()))
            }
            CopyState::Removed => WorktreeEnd::removed(),
            CopyState::Kept => {
                // Commits with no file named: the worker could not list them.
                let committed =
                    self.ahead > 0 || self.evidence.as_ref().is_some_and(|repo| repo.head_moved);
                let cut = self.files_cut || (committed && self.files.is_empty());
                WorktreeEnd::kept(self.has_changes, self.changed_files, self.ahead, note)
                    .with_files(self.files, cut)
            }
        };
        if let Some(evidence) = self.evidence {
            end = end.with_evidence(evidence);
        }
        end
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FinishBody {
    lease_id: String,
    end: End,
    exit_code: Option<i64>,
    /// What went wrong, in the worker's words (for `not_started`, say).
    error: Option<String>,
    /// The working copy, for a run whose spec asked for one.
    worktree: Option<CopyEnd>,
    /// As in `started`, for a session forked after a new start.
    changes: Option<String>,
}

fn outcome_of(body: &FinishBody) -> Outcome {
    let detail = body
        .error
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(|text| text.chars().take(500).collect::<String>());
    let mut outcome = match (body.end, body.exit_code) {
        (End::Exited, Some(0)) => Outcome::new(RunStatus::Succeeded),
        (End::Exited, Some(code)) => {
            Outcome::new(RunStatus::Failed).error(format!("exited with code {code}"))
        }
        (End::Exited, None) => Outcome::new(RunStatus::Failed).error("ended by a signal"),
        (End::TimedOut, _) => Outcome::new(RunStatus::Failed).error("timed out on the worker"),
        (End::Canceled, _) => Outcome::new(RunStatus::Canceled),
        (End::NotStarted, _) => Outcome::new(RunStatus::Failed).error(format!(
            "the worker could not start the process: {}",
            detail.clone().unwrap_or_else(|| "no reason given".into())
        )),
        (End::WorkingCopyFailed, _) => Outcome::new(RunStatus::Failed).error(format!(
            "the worker could not make the working copy: {}",
            detail.clone().unwrap_or_else(|| "no reason given".into())
        )),
    };
    if let Some(detail) = detail
        && !matches!(body.end, End::NotStarted | End::WorkingCopyFailed)
    {
        let error = outcome.error.take();
        outcome.error = Some(match error {
            Some(error) => format!("{error}: {detail}"),
            None => detail,
        });
    }
    outcome.exit_code = body.exit_code;
    outcome
}

/// `POST /worker/runs/{id}/finish`: the worker reports how the run ended. A
/// run that already ended (a repeat, or its lease ran out first) answers
/// `changed: false` with the run as it is.
pub(crate) async fn finish(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    Extension(outputs): Extension<Outputs>,
    Path(run_id): Path<i64>,
    ApiJson(mut body): ApiJson<FinishBody>,
) -> ApiResult<Response> {
    let worker_id = worker_of(&access)?;
    let mut outcome = outcome_of(&body);
    outcome.worktree = match body.worktree.take() {
        Some(copy) => Some(copy.into_end()),
        None if matches!(body.end, End::WorkingCopyFailed) => Some(WorktreeEnd::none(
            "the worker could not make the working copy",
        )),
        // A local cancel settles its copy afterwards; nobody will for this one.
        None if matches!(body.end, End::Canceled) => Some(WorktreeEnd::kept(
            false,
            0,
            0,
            Some("the worker did not report its working copy; it stays on the worker".into()),
        )),
        None => None,
    };
    outcome.transcript = outputs
        .close(&store, worker_id, run_id, &body.lease_id)
        .await?;
    if let Some((report, answer)) = said(&store, run_id).await? {
        outcome.question = report.question;
        outcome.refused = report.refused;
        outcome.plan_verdict = report.verdict;
        outcome.item_marks = report.items;
        outcome.statement = Some(report.statement);
        outcome.answer = answer;
    }
    idem::json(&store, StatusCode::OK, move |tx| {
        let now = now_millis();
        if let Some(changes) = &body.changes
            && remote_runs::holds(tx, now, worker_id, run_id, &body.lease_id)?
        {
            add_changes(tx, run_id, changes)?;
        }
        let changed = remote_runs::finish(tx, now, worker_id, run_id, &body.lease_id, outcome)?;
        Ok(json!({ "run": report_view(tx, run_id)?, "changed": changed }))
    })
    .await
}

/// What a worker learns of a run it reports on: its state, nothing of the
/// card or the people.
fn report_view(tx: &Transaction<'_>, run_id: i64) -> Result<Value, StoreError> {
    let run = runs::get_run(tx, run_id)?.run;
    Ok(json!({
        "id": run.id,
        "status": run.status,
        "outcome": run.outcome,
        "error": run.error,
        "lease_until": run.lease_until,
        "cancel_requested": run.cancel_requested.is_some(),
    }))
}

fn invalid(reason: &str) -> ApiError {
    StoreError::from(Rejection::Invalid(reason.into())).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn end_of(report: Value) -> WorktreeEnd {
        serde_json::from_value::<CopyEnd>(report)
            .unwrap()
            .into_end()
    }

    #[test]
    fn commits_reported_without_files_make_the_list_incomplete() {
        let ahead = json!({ "state": "kept", "has_changes": true, "ahead": 1 });
        assert!(end_of(ahead).files_cut);
        let marked = json!({
            "state": "kept", "has_changes": true, "ahead": 1,
            "files": ["a.txt"], "files_cut": true,
        });
        assert!(end_of(marked).files_cut);
        let listed =
            json!({ "state": "kept", "has_changes": true, "ahead": 1, "files": ["a.txt"] });
        assert!(!end_of(listed).files_cut);
        let nothing = json!({ "state": "kept", "has_changes": false });
        assert!(!end_of(nothing).files_cut);
    }
}
