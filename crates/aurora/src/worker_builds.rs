//! The worker's side of a build of a team's base over HTTP: what the poll
//! hands out, and the reports on a build (`/worker/builds/{id}/...`). The rules
//! live in `aurora_store::remote_base_builds`. As with runs, the server alone
//! reads what the program printed: the session, the map, the size and the cost
//! are taken from the build's transcript, so the worker needs no knowledge of
//! the tool.

use std::path::Path as FsPath;

use aurora_store::remote_base_builds::{self as remote, Claimed, Held};
use aurora_store::request_log::{self, Replayed, Run};
use aurora_store::runs::Usage;
use aurora_store::rusqlite::Transaction;
use aurora_store::team_base_build::End;
use aurora_store::{Rejection, Store, StoreError, now_millis};
use axum::Extension;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::auth::{Access, no_store};
use crate::idem;
use crate::routes::{ApiError, ApiJson, ApiResult};
use crate::runner::adapter::{self, Adapter};
use crate::runner::base_build;
use crate::runner::spawn;
use crate::runner::usage::Feed;
use crate::transcript;
use crate::worker_output::{self, Before, Of, OutputBody, Outputs};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct HeldBuild {
    build_id: i64,
    lease_id: String,
}

pub(crate) fn held(builds: &[HeldBuild]) -> Vec<Held> {
    builds
        .iter()
        .map(|build| Held {
            build_id: build.build_id,
            lease_id: build.lease_id.clone(),
        })
        .collect()
}

/// Everything a worker needs to start a claimed build.
#[derive(Debug, Serialize)]
pub(crate) struct BuildSpec {
    build_id: i64,
    lease_id: String,
    lease_until: i64,
    project: String,
    tool: String,
    command: String,
    args: Vec<String>,
    mcp: Option<adapter::Mcp>,
    /// The message, without where the checkout is.
    message: String,
    /// Added to the message, with `{commit}` and `{checkout}` filled in.
    where_note: String,
    /// The folder the session is held in, under the worker's working folder.
    folder: String,
    clone_url: String,
    base_branch: Option<String>,
    timeout_seconds: i64,
    max_run_seconds: Option<i64>,
    server_url: String,
}

/// Claims a build for the worker and makes its spec, in `tx`.
pub(crate) fn claim(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    server_url: &str,
) -> Result<Option<BuildSpec>, StoreError> {
    let Some(claimed) = remote::claim(tx, now, worker_id)? else {
        return Ok(None);
    };
    let Claimed {
        build_id,
        lease_id,
        lease_until,
        agent,
        team_user_id,
        project_id,
        project,
        message,
        model,
        effort,
        clone_url,
        base_branch,
    } = claimed;
    let Some(private) = agent.private.clone() else {
        return Err(Rejection::Invalid("the team has no command".into()).into());
    };
    let args = spawn::context_args(
        &private.command,
        private.args,
        model.as_deref(),
        effort.as_deref(),
    )
    .map_err(Rejection::Invalid)?;
    // A build has no key, so its MCP config names no server.
    let found = adapter::for_agent(agent.tool.as_deref(), &private.command);
    let mcp = adapter::mcp(found, &args, "", "").map(|mcp| adapter::Mcp {
        text: r#"{"mcpServers":{}}"#.to_string(),
        ..mcp
    });
    Ok(Some(BuildSpec {
        build_id,
        lease_id,
        lease_until,
        project,
        tool: agent.tool.clone().unwrap_or_default(),
        command: private.command,
        args,
        mcp,
        message,
        where_note: base_build::where_note().to_string(),
        folder: format!("{team_user_id}-{project_id}"),
        clone_url,
        base_branch,
        timeout_seconds: agent.timeout_seconds,
        max_run_seconds: agent.max_run_seconds,
        server_url: server_url.to_string(),
    }))
}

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
pub(crate) struct StartedBody {
    lease_id: String,
    /// The commit of the checkout.
    commit: String,
    /// The folder on the worker that holds the session.
    folder: String,
}

/// `POST /worker/builds/{id}/started`.
pub(crate) async fn started(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    Path(id): Path<i64>,
    ApiJson(body): ApiJson<StartedBody>,
) -> ApiResult<Response> {
    let worker_id = worker_of(&access)?;
    idem::json(&store, StatusCode::OK, move |tx| {
        let running = remote::started(
            tx,
            now_millis(),
            worker_id,
            id,
            &body.lease_id,
            &body.commit,
            &body.folder,
        )?;
        Ok(json!({ "running": running }))
    })
    .await
}

enum Checked {
    Replay(Replayed),
    Holds {
        at: remote::OutputAt,
        adapter: Option<&'static Adapter>,
        max_cost: Option<i64>,
    },
}

/// `POST /worker/builds/{id}/output`, as the output of a run is taken.
pub(crate) async fn output(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    Extension(outputs): Extension<Outputs>,
    Path(id): Path<i64>,
    ApiJson(body): ApiJson<OutputBody>,
) -> ApiResult<Response> {
    let worker_id = worker_of(&access)?;
    worker_output::check_batch(&body)?;
    let key = idem::request_key();
    let slot = outputs.slot(Of::Build(id));
    let mut open = slot.lock().await;

    let lease = body.lease_id.clone();
    let retention = store.request_retention();
    let checked = store
        .write(move |tx| {
            let now = now_millis();
            if let Some(key) = &key
                && let Some(replayed) = request_log::claim(tx, key, now, retention)?
            {
                return Ok(Checked::Replay(replayed));
            }
            let at = remote::output_at(tx, now, worker_id, id, &lease)?;
            let (agent, _) = remote::agent_and_folder(tx, id)?;
            Ok(Checked::Holds {
                at,
                adapter: adapter_of(&agent),
                max_cost: agent.max_cost_micros,
            })
        })
        .await;
    let (at, adapter, max_cost) = match checked {
        Ok(Checked::Replay(replayed)) => {
            return Ok(no_store(idem::respond(Run::Replayed(replayed))));
        }
        Ok(Checked::Holds {
            at,
            adapter,
            max_cost,
        }) => (at, adapter, max_cost),
        Err(err) => {
            if matches!(err, StoreError::Rejected(Rejection::Conflict(_))) {
                *open = None;
                outputs.forget(Of::Build(id));
            }
            return Err(err.into());
        }
    };
    let before = Before {
        offset: at.offset,
        file_bytes: at.file_bytes,
        started: Some(at.claimed_at),
        adapter,
    };
    let placed =
        match worker_output::place(&store, &outputs, Of::Build(id), &mut open, before, &body)
            .await?
        {
            Ok(placed) => placed,
            Err(answer) => return Ok(answer),
        };
    let cost = worker_output::cost_of(open.as_ref());
    let lease = body.lease_id.clone();
    let (end, file_bytes) = (placed.end, placed.file_bytes);
    let answer = idem::json(&store, StatusCode::OK, move |tx| {
        let now = now_millis();
        remote::record_output(tx, now, worker_id, id, &lease, end, file_bytes)?;
        if let (Some(cost), Some(max)) = (cost, max_cost)
            && cost > max
        {
            remote::over_budget(tx, now, id, cost)?;
        }
        Ok(json!({ "offset": end }))
    })
    .await;
    if answer.is_err() {
        *open = None;
    }
    answer.map(no_store)
}

fn adapter_of(agent: &aurora_store::agents::Agent) -> Option<&'static Adapter> {
    adapter::for_agent(
        agent.tool.as_deref(),
        agent.private.as_ref().map_or("", |p| p.command.as_str()),
    )
}

/// How the worker says the program ended.
#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Ended {
    Exited,
    TimedOut,
    Canceled,
    NotStarted,
    WorkingCopyFailed,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FinishBody {
    lease_id: String,
    end: Ended,
    exit_code: Option<i64>,
    /// What went wrong, in the worker's words.
    error: Option<String>,
}

/// What the program's standard output held.
struct Read {
    session: Option<String>,
    map: Option<String>,
    tokens: Option<i64>,
    error: bool,
    limit: Option<String>,
    usage: Option<Usage>,
}

fn read_back(path: &FsPath, adapter: Option<&'static Adapter>) -> std::io::Result<Read> {
    let feed = Feed::new(adapter);
    let mut at = 0;
    while let Some(page) = transcript::read_page(path, at, transcript::MAX_PAGE_BYTES)? {
        for entry in page.entries.iter().filter(|entry| entry.s == "o") {
            feed.push(entry.d.as_bytes());
        }
        if page.at_end || page.next == at {
            break;
        }
        at = page.next;
    }
    let last = feed.last_words();
    let usage = feed.finish();
    let tokens = last.context_tokens.or_else(|| {
        let used = usage?;
        Some(
            used.input_tokens?
                .saturating_add(used.output_tokens.unwrap_or(0)),
        )
    });
    Ok(Read {
        session: feed.session(),
        map: last.text,
        tokens,
        error: last.error,
        limit: feed
            .limit_hit()
            .map(|seen| crate::runner::limit_text(Some(&seen))),
        usage,
    })
}

fn end_of(body: &FinishBody, read: &Read, folder: Option<String>) -> End {
    let detail = || {
        body.error
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map_or_else(
                || "no reason given".to_string(),
                |text| text.chars().take(500).collect(),
            )
    };
    let failed = |why: String| End::Failed(read.limit.clone().unwrap_or(why));
    match body.end {
        Ended::Exited => match body.exit_code {
            Some(0) if read.error => {
                End::Failed("the program reported that the session ended in an error".into())
            }
            Some(0) => match folder {
                Some(folder) => End::Done {
                    session: read.session.clone(),
                    map: read.map.clone(),
                    tokens: read.tokens,
                    folder,
                },
                None => End::Failed("the worker never reported the program as started".into()),
            },
            Some(code) => failed(format!("the program exited with code {code}")),
            None => failed("the program was ended by a signal".into()),
        },
        Ended::TimedOut => failed("the build took longer than its time limit".into()),
        Ended::Canceled => End::Canceled("canceled on the worker".into()),
        Ended::NotStarted => End::Failed(format!(
            "the worker could not start the program: {}",
            detail()
        )),
        Ended::WorkingCopyFailed => End::Failed(format!(
            "the worker could not check out the project: {}",
            detail()
        )),
    }
}

/// `POST /worker/builds/{id}/finish`: the base is stored, waiting for a
/// person, when the session holds all a base needs; else the build fails and
/// says why.
pub(crate) async fn finish(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    Extension(outputs): Extension<Outputs>,
    Path(id): Path<i64>,
    ApiJson(body): ApiJson<FinishBody>,
) -> ApiResult<Response> {
    let worker_id = worker_of(&access)?;
    let slot = outputs.slot(Of::Build(id));
    let mut open = slot.lock().await;
    let lease = body.lease_id.clone();
    let (recorded, adapter, folder) = store
        .read(move |c| {
            let recorded = remote::recorded_output(c, worker_id, id, &lease)?;
            let (agent, folder) = remote::agent_and_folder(c, id)?;
            Ok((recorded, adapter_of(&agent), folder))
        })
        .await?;
    let read = match recorded.filter(|recorded| recorded.offset > 0) {
        Some(recorded) => {
            outputs
                .seal(&store, Of::Build(id), &mut open, recorded.file_bytes)
                .await?;
            let path = base_build::transcript_path(&transcript::data_dir(&store), id);
            tokio::task::spawn_blocking(move || read_back(&path, adapter))
                .await
                .ok()
                .and_then(Result::ok)
                .ok_or_else(|| {
                    ApiError::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "the transcript could not be read; report the end again",
                    )
                })?
        }
        None => Read {
            session: None,
            map: None,
            tokens: None,
            error: false,
            limit: None,
            usage: None,
        },
    };
    outputs.forget(Of::Build(id));
    idem::json(&store, StatusCode::OK, move |tx| {
        let changed = remote::finish(
            tx,
            now_millis(),
            worker_id,
            id,
            &body.lease_id,
            end_of(&body, &read, folder),
            read.usage,
            body.exit_code,
        )?;
        Ok(json!({ "changed": changed }))
    })
    .await
}
