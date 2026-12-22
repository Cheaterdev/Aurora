//! REST handlers for runs. The rules live in `aurora_store::runs`, the
//! process handling in [`crate::runner`]; this module only maps them to HTTP.
//!
//! The first message and the output of a run can hold secrets: only the owner
//! and members get them. A registered agent's key sees runs of its allowed
//! projects without either.

use std::sync::{Arc, Mutex};

use aurora_store::auth::{Principal, Role};
use aurora_store::outcome::RunOutcome;
use aurora_store::runs::{self, Created, Outcome, Run, RunDetail, RunFilter, RunReason, RunStatus};
use aurora_store::{Rejection, Store, StoreError, agents, now_millis, projects};
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Access;
use crate::gitwork::{self, Git, Provider};
use crate::idem;
use crate::routes::{ApiError, ApiJson, ApiQuery, ApiResult};
use crate::runner::{Runner, StartRequest};
use crate::{session, transcript};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StartBody {
    /// `KEY-n`.
    issue: String,
    /// The first message, replacing the rendered one; sent verbatim.
    message: Option<String>,
    /// A comment of the issue the template may refer to.
    trigger_comment_id: Option<i64>,
    /// Start the run's working copy from this branch instead of the project's
    /// base branch.
    base_branch: Option<String>,
    /// The agent context the run continues (one of the agent's own, active).
    /// Without it a single-context agent uses its only context and any other
    /// agent runs without one.
    context_id: Option<i64>,
    /// The same by name; the context is made when the agent has none of that
    /// name. Not together with `context_id`.
    context_name: Option<String>,
    /// Start from the base branch even when the card's earlier run left
    /// unfinished work that would otherwise be carried over.
    #[serde(default)]
    fresh: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ListQuery {
    issue: Option<String>,
    agent: Option<i64>,
    status: Option<String>,
    has_changes: Option<bool>,
    outcome: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

fn invalid(reason: impl Into<String>) -> ApiError {
    StoreError::from(Rejection::Invalid(reason.into())).into()
}

fn not_for_agents(principal: &Principal, what: &str) -> Result<(), ApiError> {
    if principal.role == Role::Agent {
        return Err(StoreError::from(Rejection::Forbidden(format!("agents cannot {what}"))).into());
    }
    Ok(())
}

fn parse_issue(text: &str) -> Result<(String, i64), ApiError> {
    text.rsplit_once('-')
        .and_then(|(key, number)| Some((key.to_string(), number.parse::<i64>().ok()?)))
        .filter(|(key, number)| !key.is_empty() && *number > 0)
        .ok_or_else(|| invalid("issue must look like KEY-12"))
}

/// An agent's key never learns where on this machine things are: no working
/// copy folder and no note (a note may quote git), and nothing about what
/// start-up did to a process (`reaped` names a pid).
pub(crate) fn agent_view(run: &Run) -> Value {
    let mut value = serde_json::to_value(run).unwrap_or(Value::Null);
    if let Some(map) = value.as_object_mut() {
        map.remove("worktree_path");
        map.remove("worktree_note");
        map.remove("reaped");
    }
    value
}

/// A `base_branch` override needs a project with a repository and an agent
/// without a fixed `work_dir`, and a branch that exists.
async fn check_base_branch(
    store: &Store,
    agent_id: i64,
    project: &str,
    branch: &str,
) -> Result<(), ApiError> {
    let key = project.to_string();
    let (repo, fixed) = store
        .read(move |c| {
            let project = projects::get_project(c, &key)?;
            let agent = agents::agent_config(c, agent_id)?;
            let fixed = agent.private.is_some_and(|p| p.work_dir.is_some());
            Ok((project.repo_path, fixed))
        })
        .await?;
    let Some(repo) = repo else {
        return Err(invalid(format!(
            "project {project} has no repository, so base_branch has no effect"
        )));
    };
    if fixed {
        return Err(invalid(
            "the agent has a fixed work_dir and gets no working copy, so base_branch has no effect",
        ));
    }
    Git::system()
        .check_base(std::path::Path::new(&repo), branch, gitwork::TIMEOUT)
        .await
        .map_err(|err| invalid(gitwork::scrub(&err.message, &repo)))
}

fn runner_missing() -> ApiError {
    ApiError::new(
        StatusCode::SERVICE_UNAVAILABLE,
        "the runner is not running on this server",
    )
}

/// Starts a run by hand. The row, its key and its message are written in the
/// transaction that also records the request id; the process starts after the
/// commit, and only when this request was the one that applied (a replay
/// finds nothing to start).
pub(crate) async fn start_run(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(runner): Extension<Option<Runner>>,
    Path(agent_id): Path<i64>,
    ApiJson(body): ApiJson<StartBody>,
) -> ApiResult<Response> {
    not_for_agents(&principal, "start runs")?;
    let runner = runner.ok_or_else(runner_missing)?;
    let (project, number) = parse_issue(&body.issue)?;
    let base_branch = body
        .base_branch
        .map(|branch| branch.trim().to_string())
        .filter(|branch| !branch.is_empty());
    if let Some(branch) = &base_branch {
        check_base_branch(&store, agent_id, &project, branch).await?;
    }
    if body.context_id.is_some() && body.context_name.is_some() {
        return Err(invalid("pass context_id or context_name, not both"));
    }
    let request = StartRequest {
        agent_id,
        project,
        number,
        reason: RunReason::Manual,
        trigger_event_id: None,
        comment_id: body.trigger_comment_id,
        actor: Some(principal.user_id),
        message: body.message,
        base_branch,
        context_id: body.context_id,
        context_name: body.context_name,
        fresh: body.fresh,
    };
    let applied: Arc<Mutex<Option<Created>>> = Arc::new(Mutex::new(None));
    let slot = applied.clone();
    let creator = runner.clone();
    let response = idem::json(&store, StatusCode::CREATED, move |tx| {
        let created = creator.create_in_tx(tx, now_millis(), &request)?;
        let detail = runs::get_run(tx, created.run.id)?;
        *slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(created);
        Ok(detail)
    })
    .await?;
    let created = applied
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .take();
    if let Some(created) = created {
        // A queued run is not launched; the scheduler is asked to look at it.
        runner.wake();
        runner.launch(created);
    }
    Ok(response)
}

pub(crate) async fn list_runs(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(access): Extension<Access>,
    ApiQuery(query): ApiQuery<ListQuery>,
) -> ApiResult<Response> {
    let issue = query.issue.as_deref().map(parse_issue).transpose()?;
    if let Some((key, _)) = &issue {
        access.check_project(key)?;
    }
    let status = match query.status.as_deref() {
        None | Some("") => None,
        Some(text) => Some(RunStatus::parse(text).ok_or_else(|| {
            invalid(
                "status must be queued, starting, running, succeeded, failed, interrupted or canceled",
            )
        })?),
    };
    let outcome = match query.outcome.as_deref() {
        None | Some("") => None,
        Some(text) => Some(RunOutcome::parse(text).ok_or_else(|| {
            invalid(format!(
                "outcome must be one of {}",
                RunOutcome::ALL.map(RunOutcome::as_str).join(", ")
            ))
        })?),
    };
    let filter = RunFilter {
        issue,
        agent_id: query.agent,
        status,
        outcome,
        allowed_projects: access.allowed().map(<[String]>::to_vec),
        has_changes: query.has_changes,
        limit: query.limit,
        offset: query.offset,
    };
    let list = store.read(move |c| runs::list_runs(c, &filter)).await?;
    if principal.role == Role::Agent {
        let views: Vec<Value> = list.iter().map(agent_view).collect();
        return Ok(Json(views).into_response());
    }
    Ok(Json(list).into_response())
}

pub(crate) async fn get_run(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(access): Extension<Access>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    let detail = store.read(move |c| runs::get_run(c, id)).await?;
    access.check_project(&detail.run.project)?;
    if principal.role == Role::Agent {
        return Ok(Json(agent_view(&detail.run)).into_response());
    }
    Ok(Json(detail).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UsageQuery {
    /// First UTC day, `YYYY-MM-DD`; default 29 days before `to`.
    from: Option<String>,
    /// Last UTC day, inclusive; default today.
    to: Option<String>,
}

/// What runs cost and took, summed per project, per agent and per UTC day of
/// the day they finished. A restricted key sees only its allowed projects.
pub(crate) async fn get_usage(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    ApiQuery(query): ApiQuery<UsageQuery>,
) -> ApiResult<Response> {
    let allowed = access.allowed().map(<[String]>::to_vec);
    let report = store
        .read(move |c| {
            runs::usage_report(
                c,
                query.from.as_deref().filter(|s| !s.is_empty()),
                query.to.as_deref().filter(|s| !s.is_empty()),
                allowed.as_deref(),
            )
        })
        .await?;
    Ok(Json(report).into_response())
}

/// What the dashboard page shows, as data: the runs going, the queue, the last
/// runs that ended, today's cost and throughput. No messages, output, paths or
/// pids, so a restricted key gets the same fields for its allowed projects.
pub(crate) async fn get_dashboard(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
) -> ApiResult<Response> {
    let allowed = access.allowed().map(<[String]>::to_vec);
    let data = store
        .read(move |c| aurora_store::dashboard::dashboard(c, now_millis(), allowed.as_deref()))
        .await?;
    Ok(Json(data).into_response())
}

/// Cancels a run: it becomes `canceled` and its key is revoked in this
/// request's transaction (that transaction also records the request id, so a
/// repeat is replayed, not applied twice); the process tree is stopped right
/// after the commit. The answer waits, for at most 25 seconds, until the runner
/// has ended the process, written the transcript's end marker and settled the
/// working copy, and then reports the run as it is by then. When it does not
/// settle in time, or on a replay, the answer is the run as it was committed
/// (`worktree_state` may still say `created`; a later `GET` shows the settled
/// run). A run that is already finished answers `409`. A run a remote worker
/// holds is not ended here: the worker is asked to stop it (its next poll
/// says so) and the answer is the run, still active, with `cancel_requested`.
pub(crate) async fn cancel_run(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(runner): Extension<Option<Runner>>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    not_for_agents(&principal, "cancel runs")?;
    let runner = runner.ok_or_else(runner_missing)?;
    let applied = Arc::new(Mutex::new(false));
    let flag = applied.clone();
    let user = principal.user_id;
    let response = idem::json(&store, StatusCode::OK, move |tx| {
        let run = runs::get_run(tx, id)?.run;
        if run.status.is_active() && run.worker_id.is_some() {
            // A worker holds the process: it is asked to stop it and reports
            // the end; the lease ends the run if it never does.
            aurora_store::remote_runs::request_cancel(tx, now_millis(), Some(user), id)?;
            return runs::get_run(tx, id);
        }
        let changed = runs::finish_run(
            tx,
            now_millis(),
            Some(user),
            id,
            Outcome::new(RunStatus::Canceled),
        )?;
        if !changed {
            return Err(StoreError::from(Rejection::Conflict(
                "the run already finished".into(),
            )));
        }
        *flag.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        runs::get_run(tx, id)
    })
    .await?;
    let ran = *applied
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if ran {
        // A queued run has no process: this returns at once and only the
        // wake matters (a running run's slot is free now, too).
        runner.wake();
        runner.stop_and_settle(id, Some(user)).await;
        if let Ok(settled) = store.read(move |c| runs::get_run(c, id)).await {
            return Ok((StatusCode::OK, Json(settled)).into_response());
        }
    }
    Ok(response)
}

/// A person starts a run that waits for the usage limit to reset now instead.
/// Gates and limits still apply when the scheduler promotes it.
pub(crate) async fn start_run_now(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(runner): Extension<Option<Runner>>,
    Path(id): Path<i64>,
) -> ApiResult<Response> {
    not_for_agents(&principal, "start waiting runs")?;
    let response = idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::run_restart::start_now(tx, id)?;
        runs::get_run(tx, id)
    })
    .await?;
    if let Some(runner) = runner {
        runner.wake();
    }
    Ok(response)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueueQuery {
    /// Only this agent's queue.
    agent: Option<i64>,
}

/// The run queue: how many runs are going against the overall limit and the
/// queued runs, oldest first with their position and what holds each back. A
/// restricted key sees only the runs of its allowed projects (and `running`
/// counts only those). `queue_full_drops` counts triggers dropped because
/// their agent's queue was full since the server started.
pub(crate) async fn get_queue(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    Extension(runner): Extension<Option<Runner>>,
    ApiQuery(query): ApiQuery<QueueQuery>,
) -> ApiResult<Response> {
    let runner = runner.ok_or_else(runner_missing)?;
    let allowed = access.allowed().map(<[String]>::to_vec);
    let agent = query.agent;
    let view = store
        .read(move |c| {
            if let Some(id) = agent {
                agents::agent_config(c, id)?;
            }
            runs::queue_view(c, allowed.as_deref(), agent)
        })
        .await?;
    Ok(Json(json!({
        "running": view.running,
        "limit": runner.max_runs(),
        "queued": view.queued,
        "queue_full_drops": runner.queue_full_drops(),
    }))
    .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TranscriptQuery {
    /// A byte offset from a previous answer's `next`; default 0.
    after: Option<u64>,
    /// About how many bytes of lines to return; default 64 KiB, at most 256 KiB.
    limit: Option<u64>,
    /// `session`: also answer with `items`, see [`crate::session`].
    view: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TextQuery {
    /// `1`: answer with `Content-Disposition: attachment`.
    download: Option<String>,
}

/// What the transcript endpoints need to know before they touch the file.
/// Whoever reads output is an owner or a member: the output can hold secrets
/// and a registered agent's key never sees it (it may belong to another run).
async fn readable_run(
    store: &Store,
    principal: &Principal,
    access: &Access,
    id: i64,
) -> Result<runs::RunDetail, ApiError> {
    let detail = store.read(move |c| runs::get_run(c, id)).await?;
    access.check_project(&detail.run.project)?;
    not_for_agents(principal, "read transcripts")?;
    Ok(detail)
}

fn no_transcript() -> ApiError {
    StoreError::from(Rejection::NotFound("transcript".into())).into()
}

fn blocking_failed(err: impl std::fmt::Display) -> ApiError {
    tracing::warn!(error = %err, "could not read a transcript");
    ApiError::new(
        StatusCode::INTERNAL_SERVER_ERROR,
        "the transcript could not be read",
    )
}

/// One page of a run's transcript; see `docs/api.md` for the shape. A run that
/// has not printed anything yet answers with no entries, not `404`; `404` means
/// an unknown run or a finished run that never had a transcript.
pub(crate) async fn get_transcript(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(access): Extension<Access>,
    Extension(runner): Extension<Option<Runner>>,
    Path(id): Path<i64>,
    ApiQuery(query): ApiQuery<TranscriptQuery>,
) -> ApiResult<Response> {
    let RunDetail { run, message, .. } = readable_run(&store, &principal, &access, id).await?;
    // Asked before the file is read: a run that was finished and not live
    // before the read has its last line in the file by then.
    let writing = runner.as_ref().is_some_and(|r| r.is_live(id));
    let finished = !run.status.is_active();
    let after = query.after.unwrap_or(0);
    let limit = usize::try_from(query.limit.unwrap_or(transcript::DEFAULT_PAGE_BYTES as u64))
        .unwrap_or(transcript::MAX_PAGE_BYTES)
        .clamp(1, transcript::MAX_PAGE_BYTES);
    let path = runs::transcript_path(&transcript::data_dir(&store), id);
    let as_session = query.view.as_deref() == Some("session");
    let complete = finished && !writing;
    let page = tokio::task::spawn_blocking(move || {
        Ok::<_, std::io::Error>(if as_session {
            session::read(&path, after, limit, complete)?.map(|s| (s.page, Some(s.items)))
        } else {
            transcript::read_page(&path, after, limit)?.map(|page| (page, None))
        })
    })
    .await
    .map_err(blocking_failed)?
    .map_err(blocking_failed)?;
    let body = match page {
        Some((page, items)) => {
            let mut body = json!({
                "entries": page.entries,
                "next": page.next,
                "done": complete && page.at_end,
                "truncated": page.truncated || run.transcript_truncated,
                "status": run.status,
            });
            if let Some(mut items) = items {
                // The prompt that started the run is the conversation's
                // first message; it is not in the transcript.
                if after == 0 && !message.is_empty() {
                    items.insert(0, session::Item::Prompt { text: message });
                }
                body["items"] = json!(items);
            }
            body
        }
        None if !finished => {
            let mut body = json!({
                "entries": [],
                "next": after,
                "done": false,
                "truncated": false,
                "status": run.status,
            });
            if as_session {
                let first = after == 0 && !message.is_empty();
                let items: Vec<_> = first
                    .then_some(session::Item::Prompt { text: message })
                    .into_iter()
                    .collect();
                body["items"] = json!(items);
            }
            body
        }
        None => return Err(no_transcript()),
    };
    let mut response = Json(body).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// The whole transcript as `text/plain`, for people.
pub(crate) async fn get_transcript_text(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(access): Extension<Access>,
    Path(id): Path<i64>,
    ApiQuery(query): ApiQuery<TextQuery>,
) -> ApiResult<Response> {
    let run = readable_run(&store, &principal, &access, id).await?.run;
    let path = runs::transcript_path(&transcript::data_dir(&store), id);
    let text = tokio::task::spawn_blocking(move || transcript::read_text(&path))
        .await
        .map_err(blocking_failed)?
        .map_err(blocking_failed)?;
    let Some(text) = text else {
        if run.status.is_active() {
            return Ok(text_response(String::new(), None));
        }
        return Err(no_transcript());
    };
    let name =
        matches!(query.download.as_deref(), Some("1" | "true")).then(|| format!("run-{id}.txt"));
    Ok(text_response(text, name))
}

fn text_response(text: String, attachment: Option<String>) -> Response {
    let mut response = (
        StatusCode::OK,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        text,
    )
        .into_response();
    if let Some(name) = attachment
        && let Ok(value) = HeaderValue::from_str(&format!("attachment; filename=\"{name}\""))
    {
        response
            .headers_mut()
            .insert(header::CONTENT_DISPOSITION, value);
    }
    response
}
