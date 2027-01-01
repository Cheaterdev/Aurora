//! The Teams tab of Settings: the list of agent and human teams, and the
//! windows they are edited in (an agent team's is in `agent_team.rs`). The
//! rules live in `aurora_store::teams`.
//!
//! `?team=<id>&section=<name>` draws that team's window open; every form that
//! posts comes back to it.

use aurora_store::agents::{self, Agent, NewAgent};
use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::dashboard::{self, Dashboard};
use aurora_store::runs;
use aurora_store::rusqlite::{Connection, Transaction};
use aurora_store::team_areas::{self, HistoryLine};
use aurora_store::teams::{self, Duty, Named, NewHumanTeam, Team, TeamPatch, TeamSort};
use aurora_store::{Store, StoreError, area_versions, now_millis, projects};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;

use super::contexts::{apply, fresh_request_id};
use super::data::{self, AgentData};
use super::team_areas::{Projects, TypedArea, is_section};
use super::{PageResult, html_response, no_store, ok};
use crate::claude_args::{self, Settings};
use crate::routes::ApiError;

const PAGE: &str = "/settings/teams";

/// The sections of a team's window.
pub(super) const OVERVIEW: &str = "overview";
pub(super) const MEMBERS: &str = "members";
pub(super) const INSTRUCTIONS: &str = "instructions";
pub(super) const PROJECTS: &str = "projects";
pub(super) const CONNECT: &str = "connect";
pub(super) const HISTORY: &str = "history";
pub(super) const RIGHTS: &str = "rights";
pub(super) const QUEUE: &str = "queue";
pub(super) const SESSION: &str = "session";
pub(super) const ENGINE: &str = "engine";
pub(super) const KEYS: &str = "keys";
pub(super) const CHATS: &str = "chats";

pub(super) fn window_id(team: i64) -> String {
    format!("team-window-{team}")
}

#[derive(Deserialize, Default)]
pub(super) struct PageQuery {
    done: Option<String>,
    team: Option<i64>,
    section: Option<String>,
}

/// What a row of an agent team shows besides the team.
pub(super) struct AgentFacts {
    pub agent: Agent,
    pub running: i64,
    pub waiting: usize,
}

pub(super) struct Row {
    pub team: Team,
    /// `None` for a team of people.
    pub agent: Option<AgentFacts>,
    /// Cards not finished or canceled; a team with any cannot be deleted.
    pub open_cards: i64,
    /// Filled for the team whose window is drawn; see `page_data`.
    pub projects: Projects,
    /// The team's changes, the newest first; filled like `projects`.
    pub history: Vec<HistoryLine>,
}

pub(super) struct PageData {
    pub user: User,
    pub owner: bool,
    pub rows: Vec<Row>,
    /// Everybody with an account, those who are disabled too.
    pub people: Vec<User>,
    pub notice: Option<&'static str>,
    /// The team whose window is drawn open, and the section shown in it.
    pub open: Option<(i64, String)>,
    /// Key and name of every project.
    pub all_projects: Vec<(String, String)>,
    /// An area's text that was refused.
    pub typed_area: Option<TypedArea>,
    /// Why the last change was refused.
    pub error: Option<String>,
    /// The new team that was refused, to show its dialog again.
    pub typed: Option<Typed>,
    pub request_id: String,
    /// The agent team whose window is open.
    pub agent: Option<AgentData>,
    /// What each agent team used today and this week.
    pub usage: Dashboard,
    /// Working copies and processes left behind; owner only.
    pub housekeeping: Option<crate::housekeeping::Report>,
    /// Why a working copy was not removed as asked.
    pub housekeeping_notice: Option<String>,
}

/// What was typed into "New team".
pub(super) struct Typed {
    pub name: String,
    pub description: String,
    pub agent: bool,
}

fn notice_text(code: Option<&str>) -> Option<&'static str> {
    Some(match code? {
        "created" => "The team was made.",
        "saved" => "Saved.",
        "deleted" => "The team was deleted.",
        _ => return None,
    })
}

fn section_name(name: Option<&str>) -> String {
    if let Some(name) = name.filter(|name| is_section(name)) {
        return name.to_string();
    }
    [
        MEMBERS,
        CONNECT,
        HISTORY,
        INSTRUCTIONS,
        PROJECTS,
        RIGHTS,
        QUEUE,
        SESSION,
        ENGINE,
        KEYS,
        CHATS,
    ]
    .into_iter()
    .find(|known| Some(*known) == name)
    .unwrap_or(OVERVIEW)
    .to_string()
}

/// What the window of `team` shows about its projects.
fn load_projects(
    conn: &Connection,
    reader: &Principal,
    team: &Team,
    allowed: &[String],
) -> Result<Projects, StoreError> {
    let rows = team_areas::projects_of(conn, team, allowed)?;
    let mut versions = Vec::new();
    if reader.is_owner() {
        for row in &rows {
            if let Some(area) = &row.area {
                let list = area_versions::list(conn, reader, &row.key, area.id)?;
                versions.push((area.id, list));
            }
        }
    }
    Ok(Projects { rows, versions })
}

fn load(conn: &Connection, reader: &Principal) -> Result<PageData, StoreError> {
    let mut registry = agents::list_agents(conn, reader)?;
    let mut rows = Vec::new();
    for team in teams::list(conn)? {
        let agent = match registry.iter().position(|a| a.user_id == team.user_id) {
            Some(at) => {
                let agent = registry.swap_remove(at);
                let queue = runs::queue_view(conn, None, Some(agent.id))?;
                Some(AgentFacts {
                    running: queue.running,
                    waiting: queue.queued.len(),
                    agent,
                })
            }
            // Not among the agents this reader is shown.
            None if team.sort == TeamSort::Agent => continue,
            None => None,
        };
        let open_cards = teams::open_cards(conn, team.user_id)?;
        rows.push(Row {
            team,
            agent,
            open_cards,
            projects: Projects::default(),
            history: Vec::new(),
        });
    }
    let people = store_auth::list_users(conn)?
        .into_iter()
        .filter(|user| user.kind == "human")
        .collect();
    Ok(PageData {
        user: store_auth::get_user(conn, reader.user_id)?,
        owner: reader.is_owner(),
        rows,
        people,
        notice: None,
        open: None,
        all_projects: projects::list_projects(conn)?
            .into_iter()
            .map(|p| (p.key, p.name))
            .collect(),
        typed_area: None,
        error: None,
        typed: None,
        request_id: fresh_request_id(),
        agent: None,
        usage: dashboard::dashboard(conn, now_millis(), None)?,
        housekeeping: None,
        housekeeping_notice: None,
    })
}

/// The page's data with the window `open` names.
async fn page_data(
    store: &Store,
    principal: Principal,
    open: Option<(i64, String)>,
    max_runs: Option<i64>,
) -> Result<PageData, StoreError> {
    let team = open.as_ref().map(|(team, _)| *team);
    let mut data = store
        .read(move |c| {
            let mut page = load(c, &principal)?;
            let shown = team.and_then(|team| page.rows.iter().position(|r| r.team.user_id == team));
            if let Some(at) = shown {
                if let Some(facts) = &page.rows[at].agent {
                    page.agent = Some(data::load_agent(c, &principal, facts.agent.id)?);
                }
                let allowed = page
                    .agent
                    .as_ref()
                    .map_or_else(Vec::new, |agent| agent.agent.projects.clone());
                let row = &mut page.rows[at];
                row.projects = load_projects(c, &principal, &row.team, &allowed)?;
                row.history = team_areas::history(c, row.team.user_id)?;
            }
            Ok(page)
        })
        .await?;
    if let Some(agent) = data.agent.as_mut() {
        agent.max_runs = max_runs;
    }
    data.open = open;
    if data.owner {
        let dir = crate::transcript::data_dir(store);
        let git = crate::gitwork::Git::system();
        let report = crate::housekeeping::report(store, &git, &dir);
        data.housekeeping = Some(report.await?);
    }
    Ok(data)
}

/// `GET /settings/teams`. Every person may look; only the owner changes. The
/// script asks for the window of one team and gets it alone.
pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(runner): Extension<Option<crate::Runner>>,
    headers: axum::http::HeaderMap,
    Query(query): Query<PageQuery>,
) -> PageResult {
    let open = query
        .team
        .map(|team| (team, section_name(query.section.as_deref())));
    let max_runs = runner.map(|runner| runner.max_runs());
    let mut data = page_data(&store, principal, open, max_runs).await?;
    data.notice = notice_text(query.done.as_deref());
    if super::project_settings::scripted(&headers)
        && let Some(window) = super::teams_view::open_window(&data)
    {
        return Ok(no_store(ok(window)));
    }
    Ok(no_store(ok(super::teams_view::page(&data))))
}

/// The Remove button of a listed working copy.
pub(super) async fn remove_copy(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(run): Path<i64>,
) -> PageResult {
    if !principal.is_owner() {
        return Err(super::PageError::NotFound);
    }
    let dir = crate::transcript::data_dir(&store);
    let git = crate::gitwork::Git::system();
    let actor = principal.user_id;
    let done = crate::copies::remove_for_owner(&store, &git, &dir, run, actor, None).await?;
    let Some(crate::copies::Removal::Kept(why)) = done else {
        return Ok(Redirect::to(&format!("{PAGE}#housekeeping")).into_response());
    };
    let mut data = page_data(&store, principal, None, None).await?;
    data.housekeeping_notice = Some(format!(
        "The working copy of run {run} was not removed: {why}"
    ));
    let page = ok(super::teams_view::page(&data));
    Ok(no_store(
        (axum::http::StatusCode::CONFLICT, page).into_response(),
    ))
}

pub(super) fn back(done: &str, window: Option<(i64, &str)>) -> Response {
    let window = window
        .map(|(team, section)| format!("&team={team}&section={section}"))
        .unwrap_or_default();
    Redirect::to(&format!("{PAGE}?done={done}{window}")).into_response()
}

/// The page again with the reason.
pub(super) async fn refused(
    store: &Store,
    principal: Principal,
    err: ApiError,
    open: Option<(i64, String)>,
    typed: Option<Typed>,
    typed_area: Option<TypedArea>,
) -> Result<Response, ApiError> {
    let status = err.status();
    if !principal.is_owner() {
        return Ok(err.into_response());
    }
    let mut data = page_data(store, principal, open, None).await?;
    data.error = Some(err.message().to_string());
    data.typed = typed;
    data.typed_area = typed_area;
    Ok(html_response(status, super::teams_view::page(&data)))
}

/// Runs a change of the teams once per form, and comes back to where it was
/// sent from.
pub(super) async fn change(
    store: &Store,
    principal: Principal,
    request_id: &str,
    fingerprint: String,
    done: &str,
    window: Option<(i64, String)>,
    what: impl FnOnce(&Transaction<'_>) -> Result<(), StoreError> + Send + 'static,
) -> Result<Response, ApiError> {
    let result = apply(
        store,
        &principal,
        Some(request_id),
        &[fingerprint.as_bytes()],
        what,
    )
    .await;
    match result {
        Ok(()) => Ok(back(
            done,
            window.as_ref().map(|(t, section)| (*t, section.as_str())),
        )),
        Err(err) => refused(store, principal, err, window, None, None).await,
    }
}

#[derive(Deserialize)]
pub(super) struct NewForm {
    name: String,
    #[serde(default)]
    description: String,
    /// Who is in it: `agent` or `people`.
    #[serde(default)]
    sort: String,
    #[serde(default)]
    request_id: String,
}

/// An agent team starts as Claude Code with the usual settings and no project;
/// the rest is set in its window.
fn new_agent(name: &str, description: &str) -> Result<NewAgent, StoreError> {
    let args = claude_args::build(&Settings::for_new_agent(), None)
        .map_err(|why| StoreError::from(aurora_store::Rejection::Invalid(why)))?;
    Ok(NewAgent {
        name: Some(name.to_string()),
        description: Some(description.to_string()),
        command: "claude".into(),
        args,
        ..NewAgent::default()
    })
}

/// `POST /settings/teams/new`: a new agent team, or a team of people with
/// nobody in it yet.
pub(super) async fn create(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<NewForm>,
) -> Result<Response, ApiError> {
    let agent = form.sort == "agent";
    let fingerprint =
        serde_json::json!(["create-team", form.sort, form.name, form.description]).to_string();
    let (name, description) = (form.name.clone(), form.description.clone());
    let result = apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[fingerprint.as_bytes()],
        move |tx| {
            if agent {
                let new = new_agent(&name, &description)?;
                teams::create_agent(tx, now_millis(), &principal, new, Duty::Owner, &[]).map(drop)
            } else {
                let new = NewHumanTeam {
                    name,
                    description,
                    ..NewHumanTeam::default()
                };
                teams::create_human(tx, now_millis(), &principal, new).map(drop)
            }
        },
    )
    .await;
    match result {
        Ok(()) => {
            let name = form.name;
            let made = store
                .read(move |c| teams::find(c, &Named::Name(name)))
                .await?;
            let section = if agent { PROJECTS } else { MEMBERS };
            Ok(back("created", Some((made, section))))
        }
        Err(err) => {
            let typed = Some(Typed {
                name: form.name,
                description: form.description,
                agent,
            });
            refused(&store, principal, err, None, typed, None).await
        }
    }
}

#[derive(Deserialize)]
pub(super) struct SaveForm {
    name: String,
    #[serde(default)]
    description: String,
    duty: Duty,
    /// The switch; absent when it is off, and on a person's own team.
    enabled: Option<String>,
    #[serde(default)]
    request_id: String,
}

/// `POST /settings/teams/{id}/save`: the overview of a team of people.
pub(super) async fn save(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
    Form(form): Form<SaveForm>,
) -> Result<Response, ApiError> {
    let fingerprint = serde_json::json!([
        "save-team",
        id,
        form.name,
        form.description,
        form.duty,
        form.enabled
    ])
    .to_string();
    let request_id = form.request_id.clone();
    change(
        &store,
        principal,
        &request_id,
        fingerprint,
        "saved",
        Some((id, OVERVIEW.to_string())),
        move |tx| {
            let team = teams::get(tx, id)?;
            if team.sort != TeamSort::Human {
                return Err(StoreError::from(aurora_store::Rejection::Invalid(
                    "an agent team is saved through the API".into(),
                )));
            }
            let patch = TeamPatch {
                name: Some(form.name),
                description: Some(form.description),
                duty: Some(form.duty),
                enabled: (!team.personal).then_some(form.enabled.is_some()),
                ..TeamPatch::default()
            };
            teams::update(tx, now_millis(), &principal, id, patch).map(drop)
        },
    )
    .await
}

#[derive(Deserialize)]
pub(super) struct AddForm {
    person: i64,
    #[serde(default)]
    request_id: String,
}

#[derive(Deserialize)]
pub(super) struct PlainForm {
    #[serde(default)]
    request_id: String,
}

/// The members of the team after `edit` changed them.
fn set_members(
    tx: &Transaction<'_>,
    principal: &Principal,
    id: i64,
    edit: impl FnOnce(&mut Vec<i64>),
) -> Result<(), StoreError> {
    let mut members: Vec<i64> = teams::get(tx, id)?
        .members
        .iter()
        .map(|member| member.user_id)
        .collect();
    edit(&mut members);
    let patch = TeamPatch {
        members: Some(members),
        ..TeamPatch::default()
    };
    teams::update(tx, now_millis(), principal, id, patch).map(drop)
}

/// `POST /settings/teams/{id}/members`.
pub(super) async fn add_member(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
    Form(form): Form<AddForm>,
) -> Result<Response, ApiError> {
    let person = form.person;
    let fingerprint = serde_json::json!(["add-member", id, person]).to_string();
    change(
        &store,
        principal,
        &form.request_id,
        fingerprint,
        "saved",
        Some((id, MEMBERS.to_string())),
        move |tx| set_members(tx, &principal, id, |members| members.push(person)),
    )
    .await
}

/// `POST /settings/teams/{id}/members/{user}/remove`.
pub(super) async fn remove_member(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((id, person)): Path<(i64, i64)>,
    Form(form): Form<PlainForm>,
) -> Result<Response, ApiError> {
    let fingerprint = serde_json::json!(["remove-member", id, person]).to_string();
    change(
        &store,
        principal,
        &form.request_id,
        fingerprint,
        "saved",
        Some((id, MEMBERS.to_string())),
        move |tx| {
            set_members(tx, &principal, id, |members| {
                members.retain(|member| *member != person);
            })
        },
    )
    .await
}

/// `POST /settings/teams/{id}/delete`, after the confirmation dialog.
pub(super) async fn delete(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(id): Path<i64>,
    Form(form): Form<PlainForm>,
) -> Result<Response, ApiError> {
    let fingerprint = serde_json::json!(["delete-team", id]).to_string();
    let result = apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[fingerprint.as_bytes()],
        move |tx| teams::remove_human(tx, now_millis(), &principal, id),
    )
    .await;
    match result {
        Ok(()) => Ok(back("deleted", None)),
        Err(err) => {
            let open = Some((id, OVERVIEW.to_string()));
            refused(&store, principal, err, open, None, None).await
        }
    }
}
