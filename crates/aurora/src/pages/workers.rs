//! The Workers tab of Settings (owner only): the machines that run agents for this
//! server, their state, tools and runs, their settings form, the history of
//! `worker.*` events, why worker runs wait, a pairing code to add a worker,
//! and revoking one. The rules live in `aurora_store::workers`.
//!
//! A pairing code is in the answer to the form that made it and nowhere
//! else: the request log keeps an empty body, so a repeated form can only say
//! that the code was shown once.

use std::collections::BTreeMap;

use aurora_store::agents::{self, Agent};
use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::events::{self, Event};
use aurora_store::projects::{self, Project};
use aurora_store::remote_runs::ONLINE_WITHIN_MS;
use aurora_store::request_log::{self, Reply, RequestKey, Run};
use aurora_store::runs::{self, QueueEntry};
use aurora_store::rusqlite::Connection;
use aurora_store::workers::{self, CustomTool, HeldRun, Settings, SettingsVersion, Tool, Worker};
use aurora_store::{Rejection, Store, StoreError, now_millis};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;

use super::contexts::{apply, fresh_request_id};
use super::keys::server_address;
use super::{PageResult, WorkerProgram, html_response, ok};
use crate::routes::ApiError;

/// How many history entries a worker shows.
const HISTORY: i64 = 50;

/// Whether a worker takes new runs now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerState {
    Online,
    Offline,
    Paused,
}

/// One entry of a worker's history: what happened, when, by whom.
pub struct HistoryEntry {
    pub event: Event,
    pub actor: Option<String>,
}

pub struct WorkerView {
    pub worker: Worker,
    pub online: bool,
    pub settings: SettingsVersion,
    pub tools: Vec<(Tool, i64)>,
    pub runs: Vec<HeldRun>,
    /// Newest first.
    pub history: Vec<HistoryEntry>,
}

impl WorkerView {
    pub fn state(&self) -> WorkerState {
        if !self.settings.settings.enabled {
            WorkerState::Paused
        } else if self.online {
            WorkerState::Online
        } else {
            WorkerState::Offline
        }
    }
}

/// A pairing code just made, with the server address to give the worker.
pub struct FreshCode {
    pub code: String,
    pub expires: i64,
    pub address: String,
}

pub struct PageData {
    pub user: User,
    /// Live workers, oldest first.
    pub workers: Vec<WorkerView>,
    pub revoked: Vec<Worker>,
    /// Queued runs that wait for a worker, with the reason.
    pub waiting: Vec<QueueEntry>,
    /// Agents the settings form offers: those placed on a worker.
    pub agents: Vec<Agent>,
    pub projects: Vec<Project>,
    /// `false`: no public address is set, so no run is handed to a worker.
    pub public_url: bool,
    /// Whether there is a worker program to download.
    pub program: bool,
    pub now: i64,
    pub notice: Option<&'static str>,
    pub error: Option<String>,
    /// The worker whose settings form was refused, to show it open.
    pub open_settings: Option<i64>,
    pub fresh: Option<FreshCode>,
    pub request_id: String,
}

fn owner_only(principal: &Principal) -> Result<(), StoreError> {
    if principal.is_owner() {
        Ok(())
    } else {
        Err(Rejection::Forbidden("only the owner can manage workers".into()).into())
    }
}

fn notice_text(code: Option<&str>) -> Option<&'static str> {
    Some(match code? {
        "saved" => "The settings were saved. The worker picks them up with its next poll.",
        "revoked" => "The worker was revoked. Its key no longer works.",
        "repeated" => {
            "That form was already sent. A pairing code is shown only once, with the first \
             answer. If you did not copy it, make a new one."
        }
        _ => return None,
    })
}

fn history(conn: &Connection, worker_id: i64) -> Result<Vec<HistoryEntry>, StoreError> {
    let mut names: BTreeMap<i64, String> = BTreeMap::new();
    let mut out = Vec::new();
    // The store gives the newest ones oldest first; the page shows newest first.
    for event in events::entity_events(conn, "worker", worker_id, HISTORY)?
        .into_iter()
        .rev()
    {
        let actor = match event.actor {
            Some(id) => {
                if let std::collections::btree_map::Entry::Vacant(slot) = names.entry(id) {
                    slot.insert(store_auth::get_user(conn, id)?.name);
                }
                names.get(&id).cloned()
            }
            None => None,
        };
        out.push(HistoryEntry { event, actor });
    }
    Ok(out)
}

fn load(
    conn: &Connection,
    principal: &Principal,
    done: Option<&str>,
    public_url: bool,
) -> Result<PageData, StoreError> {
    owner_only(principal)?;
    let now = now_millis();
    let mut live = Vec::new();
    let mut revoked = Vec::new();
    for worker in workers::list_workers(conn)? {
        if worker.is_revoked() {
            revoked.push(worker);
            continue;
        }
        let id = worker.id;
        live.push(WorkerView {
            online: worker
                .last_seen
                .is_some_and(|seen| now.saturating_sub(seen) <= ONLINE_WITHIN_MS),
            settings: workers::settings(conn, id)?,
            tools: workers::list_tools(conn, id)?,
            runs: workers::held_runs(conn, id)?,
            history: history(conn, id)?,
            worker,
        });
    }
    let waiting = runs::queue_view(conn, None, None)?
        .queued
        .into_iter()
        .filter(|entry| entry.waiting_on == "worker")
        .collect();
    let agents = agents::list_agents(conn, principal)?
        .into_iter()
        .filter(|agent| agent.placement == agents::PLACEMENT_WORKER)
        .collect();
    Ok(PageData {
        user: store_auth::get_user(conn, principal.user_id)?,
        workers: live,
        revoked,
        waiting,
        agents,
        projects: projects::list_projects(conn)?,
        public_url,
        program: false,
        now,
        notice: notice_text(done),
        error: None,
        open_settings: None,
        fresh: None,
        request_id: fresh_request_id(),
    })
}

async fn load_page(
    store: &Store,
    program: &WorkerProgram,
    principal: Principal,
    done: Option<String>,
) -> Result<PageData, StoreError> {
    let public_url = store.public_url().is_some();
    let mut data = store
        .read(move |c| load(c, &principal, done.as_deref(), public_url))
        .await?;
    data.program = program.present();
    Ok(data)
}

#[derive(Deserialize)]
pub(super) struct PageQuery {
    done: Option<String>,
}

/// Where the page lives; the forms keep posting to `/workers/...`, which the
/// worker program's own addresses (under `/api/v1`) do not share.
const PAGE: &str = "/settings/workers";

/// `GET /workers`: the page moved into Settings; the notice code goes along.
pub(super) async fn moved(Query(query): Query<PageQuery>) -> Response {
    match query
        .done
        .as_deref()
        .filter(|code| notice_text(Some(code)).is_some())
    {
        Some(code) => back(code, None),
        None => Redirect::to(PAGE).into_response(),
    }
}

/// `GET /settings/workers`.
pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    program: &WorkerProgram,
    done: Option<String>,
) -> PageResult {
    match load_page(&store, program, principal, done).await {
        Ok(data) => Ok(ok(super::workers_view::page(&data))),
        Err(err @ StoreError::Rejected(Rejection::Forbidden(_))) => {
            Ok(ApiError::from(err).into_response())
        }
        Err(err) => Err(err.into()),
    }
}

fn back(done: &str, worker: Option<i64>) -> Response {
    let anchor = worker.map(|id| format!("#worker-{id}")).unwrap_or_default();
    Redirect::to(&format!("{PAGE}?done={done}{anchor}")).into_response()
}

/// The page again with the reason.
async fn refused(
    store: &Store,
    program: &WorkerProgram,
    principal: Principal,
    err: ApiError,
    open_settings: Option<i64>,
) -> Result<Response, ApiError> {
    let status = err.status();
    let message = err.message().to_string();
    if !principal.is_owner() {
        return Ok(err.into_response());
    }
    let mut data = load_page(store, program, principal, None).await?;
    data.error = Some(message);
    data.open_settings = open_settings;
    Ok(html_response(status, super::workers_view::page(&data)))
}

#[derive(Deserialize)]
pub(super) struct PlainForm {
    request_id: String,
}

/// `POST /workers/pairing-codes`: a one-time code, shown in a dialog.
pub(super) async fn create_pairing_code(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(program): Extension<WorkerProgram>,
    headers: HeaderMap,
    Form(form): Form<PlainForm>,
) -> Result<Response, ApiError> {
    if let Err(err) = owner_only(&principal) {
        return Ok(ApiError::from(err).into_response());
    }
    let request = match Some(form.request_id.as_str()).filter(|id| !id.is_empty()) {
        Some(id) => Some(
            RequestKey::new(principal.user_id, id, &[b"create-pairing-code"])
                .map_err(|rejection| ApiError::from(StoreError::from(rejection)))?,
        ),
        None => None,
    };
    let now = now_millis();
    let retention = store.request_retention();
    let by = principal;
    // The code goes back in memory only; the log is given nothing.
    let result = store
        .write(move |tx| {
            request_log::run(tx, request.as_ref(), now, retention, || {
                let made = workers::create_pairing_code(tx, now, &by)?;
                Ok(Reply {
                    status: 200,
                    body: serde_json::to_string(&(&made.code, made.expires))?,
                    stored_body: Some(String::new()),
                    keep: false,
                })
            })
        })
        .await;
    match result {
        Ok(Run::Fresh(reply)) => {
            let (code, expires): (String, i64) =
                serde_json::from_str(&reply.body).map_err(StoreError::from)?;
            let mut data = load_page(&store, &program, principal, None).await?;
            data.fresh = Some(FreshCode {
                code,
                expires,
                address: server_address(&store, &headers),
            });
            Ok(ok(super::workers_view::page(&data)))
        }
        Ok(Run::Replayed(_)) => Ok(back("repeated", None)),
        Err(err) => refused(&store, &program, principal, ApiError::from(err), None).await,
    }
}

/// `POST /workers/{id}/revoke`, after the confirmation dialog.
pub(super) async fn revoke(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(program): Extension<WorkerProgram>,
    Path(id): Path<i64>,
    Form(form): Form<PlainForm>,
) -> Result<Response, ApiError> {
    if let Err(err) = owner_only(&principal) {
        return Ok(ApiError::from(err).into_response());
    }
    let by = principal;
    let result = apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[b"revoke-worker", id.to_string().as_bytes()],
        move |tx| workers::revoke(tx, now_millis(), &by, id).map(drop),
    )
    .await;
    match result {
        Ok(()) => Ok(back("revoked", None)),
        Err(err) => refused(&store, &program, principal, err, None).await,
    }
}

fn unprocessable(message: String) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, message)
}

/// The lines of a list, each sent as `<list>.name` and then `<list>.value`. A
/// line without a value is left out.
fn named(pairs: &[(String, String)], list: &str) -> Vec<(String, String)> {
    let all = |part: &str| {
        let field = format!("{list}.{part}");
        pairs
            .iter()
            .filter(move |(k, _)| *k == field)
            .map(|(_, v)| v.trim().to_string())
            .collect::<Vec<_>>()
    };
    all("name")
        .into_iter()
        .zip(all("value"))
        .filter(|(_, value)| !value.is_empty())
        .collect()
}

/// The tools added by hand. A line filled in by half is a mistake, not one
/// taken off the list.
fn own_tools(pairs: &[(String, String)]) -> Result<Vec<CustomTool>, ApiError> {
    let filled = |part: &str| {
        let field = format!("custom_tools.{part}");
        pairs
            .iter()
            .filter(|(k, v)| *k == field && !v.trim().is_empty())
            .count()
    };
    let tools = named(pairs, "custom_tools");
    let whole = tools.iter().filter(|(name, _)| !name.is_empty()).count();
    if whole != filled("name") || whole != filled("value") {
        return Err(unprocessable(
            "a tool of your own needs a name and the command that shows it works".into(),
        ));
    }
    Ok(tools
        .into_iter()
        .map(|(name, test_command)| CustomTool { name, test_command })
        .collect())
}

fn number(what: &str, text: &str) -> Result<u32, ApiError> {
    text.trim()
        .parse()
        .map_err(|_| unprocessable(format!("{what} must be a whole number")))
}

/// The settings a form describes. The store checks the values themselves.
fn settings_from(pairs: &[(String, String)]) -> Result<(Settings, Option<i64>), ApiError> {
    let one = |name: &str| {
        pairs
            .iter()
            .find(|(k, _)| k == name)
            .map_or("", |(_, v)| v.as_str())
    };
    let all = |name: &str| {
        pairs
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .collect::<Vec<_>>()
    };
    let mut tool_runs = BTreeMap::new();
    for (name, value) in named(pairs, "tool_runs") {
        tool_runs.insert(name, number("Runs at once per tool", &value)?);
    }
    let agents = if one("agents_scope") == "only" {
        let mut ids = Vec::new();
        for id in all("agent") {
            ids.push(
                id.parse()
                    .map_err(|_| unprocessable("an agent id must be a number".into()))?,
            );
        }
        Some(ids)
    } else {
        None
    };
    let projects = (one("projects_scope") == "only").then(|| all("project"));
    let work_dir = Some(one("work_dir").trim().to_string()).filter(|d| !d.is_empty());
    let tool_paths = named(pairs, "tool_paths").into_iter().collect();
    let custom_tools = own_tools(pairs)?;
    let clone_urls = named(pairs, "clone_urls").into_iter().collect();
    let version = one("version").trim().parse().ok();
    Ok((
        Settings {
            enabled: one("state") != "paused",
            max_runs: number("Runs at once", one("max_runs"))?,
            tool_runs,
            agents,
            projects,
            work_dir,
            tool_paths,
            custom_tools,
            lease_secs: number("The lease", one("lease_secs"))?,
            clone_urls,
        },
        version,
    ))
}

/// `POST /workers/{id}/settings`: the settings form. `version` is the one the
/// form was made from, so a change made meanwhile is not overwritten unseen.
pub(super) async fn save_settings(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(program): Extension<WorkerProgram>,
    Path(id): Path<i64>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    if let Err(err) = owner_only(&principal) {
        return Ok(ApiError::from(err).into_response());
    }
    let (settings, version) = match settings_from(&pairs) {
        Ok(parsed) => parsed,
        Err(err) => return refused(&store, &program, principal, err, Some(id)).await,
    };
    let request_id = pairs
        .iter()
        .find(|(k, _)| k == "request_id")
        .map(|(_, v)| v.clone());
    let fields: Vec<&(String, String)> = pairs.iter().filter(|(k, _)| k != "request_id").collect();
    let fingerprint = serde_json::json!(["worker-settings", id, fields]).to_string();
    let by = principal;
    let result = apply(
        &store,
        &principal,
        request_id.as_deref(),
        &[fingerprint.as_bytes()],
        move |tx| workers::update_settings(tx, now_millis(), &by, id, version, &settings).map(drop),
    )
    .await;
    match result {
        Ok(()) => Ok(back("saved", Some(id))),
        Err(err) => refused(&store, &program, principal, err, Some(id)).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn a_form_becomes_settings() {
        let (s, version) = settings_from(&pairs(&[
            ("version", "3"),
            ("state", "paused"),
            ("max_runs", "2"),
            ("tool_runs.name", "claude"),
            ("tool_runs.value", ""),
            ("tool_runs.name", "codex"),
            ("tool_runs.value", "2"),
            ("agents_scope", "only"),
            ("agent", "4"),
            ("agent", "7"),
            ("projects_scope", "any"),
            ("project", "WEB"),
            ("work_dir", "  D:\\aurora  "),
            ("tool_paths.name", "claude"),
            ("tool_paths.value", "C:\\tools\\claude.exe"),
            ("custom_tools.name", "mytool"),
            ("custom_tools.value", "mytool --version --x=1"),
            ("custom_tools.name", ""),
            ("custom_tools.value", ""),
            ("lease_secs", "300"),
            ("clone_urls.name", "WEB"),
            ("clone_urls.value", "https://example.com/web.git?a=b"),
        ]))
        .ok()
        .unwrap();
        assert_eq!(version, Some(3));
        assert!(!s.enabled);
        assert_eq!(s.max_runs, 2);
        assert_eq!(s.tool_runs.get("codex"), Some(&2));
        assert_eq!(s.tool_runs.len(), 1, "a line without a value is left out");
        assert_eq!(s.custom_tools.len(), 1);
        assert_eq!(s.agents, Some(vec![4, 7]));
        assert_eq!(s.projects, None);
        assert_eq!(s.work_dir.as_deref(), Some("D:\\aurora"));
        assert_eq!(s.custom_tools[0].test_command, "mytool --version --x=1");
        assert_eq!(
            s.clone_urls.get("WEB").map(String::as_str),
            Some("https://example.com/web.git?a=b")
        );
    }

    #[test]
    fn half_a_tool_or_a_bad_number_is_refused() {
        let base = [("max_runs", "1"), ("lease_secs", "300")];
        for (name, command) in [("mytool", ""), ("", "mytool --version")] {
            let mut bad = pairs(&base);
            bad.extend(pairs(&[
                ("custom_tools.name", name),
                ("custom_tools.value", command),
            ]));
            let refused = settings_from(&bad).err().unwrap();
            assert!(refused.message().contains("needs a name and the command"));
        }
        let mut bad = pairs(&base);
        bad[0].1 = "many".into();
        assert!(settings_from(&bad).is_err());
        let (s, _) = settings_from(&pairs(&[
            ("max_runs", "1"),
            ("lease_secs", "300"),
            ("projects_scope", "only"),
        ]))
        .ok()
        .unwrap();
        assert!(s.enabled);
        assert_eq!(s.projects, Some(vec![]));
    }
}
