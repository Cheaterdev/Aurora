//! The Teams tab of Settings: the list of agent and human teams, and the
//! window of a human team with its members. An agent team is still edited on
//! its agent's page. The rules live in `aurora_store::teams`.
//!
//! Every form posts and comes back with `?team=<id>&section=<name>`, which
//! draws that team's window open.

use aurora_store::agents::{self, Agent};
use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::runs;
use aurora_store::rusqlite::{Connection, Transaction};
use aurora_store::teams::{self, Duty, Named, NewHumanTeam, Team, TeamPatch, TeamSort};
use aurora_store::{Store, StoreError, now_millis};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;

use super::contexts::{apply, fresh_request_id};
use super::{PageResult, html_response, ok};
use crate::routes::ApiError;

const PAGE: &str = "/settings/teams";

/// A section of a human team's window.
pub(super) const OVERVIEW: &str = "overview";
pub(super) const MEMBERS: &str = "members";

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
}

pub(super) struct PageData {
    pub user: User,
    pub owner: bool,
    pub rows: Vec<Row>,
    /// Everybody with an account, those who are disabled too.
    pub people: Vec<User>,
    pub notice: Option<&'static str>,
    /// The team whose window is drawn open, and the section shown in it.
    pub open: Option<(i64, &'static str)>,
    /// Why the last change was refused.
    pub error: Option<String>,
    /// The new team that was refused, to show its dialog again.
    pub typed: Option<(String, String)>,
    pub request_id: String,
}

fn notice_text(code: Option<&str>) -> Option<&'static str> {
    Some(match code? {
        "created" => "The team was made. Add the people who are in it.",
        "saved" => "Saved.",
        "deleted" => "The team was deleted.",
        _ => return None,
    })
}

fn section_name(name: Option<&str>) -> &'static str {
    match name {
        Some(MEMBERS) => MEMBERS,
        _ => OVERVIEW,
    }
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
        error: None,
        typed: None,
        request_id: fresh_request_id(),
    })
}

/// `GET /settings/teams`. Every person may look; only the owner changes.
pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Query(query): Query<PageQuery>,
) -> PageResult {
    let mut data = store.read(move |c| load(c, &principal)).await?;
    data.notice = notice_text(query.done.as_deref());
    data.open = query
        .team
        .map(|team| (team, section_name(query.section.as_deref())));
    Ok(ok(super::teams_view::page(&data)))
}

fn back(done: &str, window: Option<(i64, &str)>) -> Response {
    let window = window
        .map(|(team, section)| format!("&team={team}&section={section}"))
        .unwrap_or_default();
    Redirect::to(&format!("{PAGE}?done={done}{window}")).into_response()
}

/// The page again with the reason.
async fn refused(
    store: &Store,
    principal: Principal,
    err: ApiError,
    open: Option<(i64, &'static str)>,
    typed: Option<(String, String)>,
) -> Result<Response, ApiError> {
    let status = err.status();
    if !principal.is_owner() {
        return Ok(err.into_response());
    }
    let mut data = store.read(move |c| load(c, &principal)).await?;
    data.error = Some(err.message().to_string());
    data.open = open;
    data.typed = typed;
    Ok(html_response(status, super::teams_view::page(&data)))
}

/// Runs a change of the teams once per form, and comes back to where it was
/// sent from.
async fn change(
    store: &Store,
    principal: Principal,
    request_id: &str,
    fingerprint: String,
    done: &str,
    window: Option<(i64, &'static str)>,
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
        Ok(()) => Ok(back(done, window)),
        Err(err) => refused(store, principal, err, window, None).await,
    }
}

#[derive(Deserialize)]
pub(super) struct NewForm {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    request_id: String,
}

/// `POST /settings/teams/new`: a new team of people, with nobody in it yet.
pub(super) async fn create(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Form(form): Form<NewForm>,
) -> Result<Response, ApiError> {
    let fingerprint = serde_json::json!(["create-team", form.name, form.description]).to_string();
    let new = NewHumanTeam {
        name: form.name.clone(),
        description: form.description.clone(),
        ..NewHumanTeam::default()
    };
    let result = apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[fingerprint.as_bytes()],
        move |tx| teams::create_human(tx, now_millis(), &principal, new).map(drop),
    )
    .await;
    match result {
        Ok(()) => {
            let name = form.name;
            let made = store
                .read(move |c| teams::find(c, &Named::Name(name)))
                .await?;
            Ok(back("created", Some((made, MEMBERS))))
        }
        Err(err) => {
            let typed = Some((form.name, form.description));
            refused(&store, principal, err, None, typed).await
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
        Some((id, OVERVIEW)),
        move |tx| {
            let team = teams::get(tx, id)?;
            if team.sort != TeamSort::Human {
                return Err(StoreError::from(aurora_store::Rejection::Invalid(
                    "an agent team is edited on its agent's page".into(),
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
        Some((id, MEMBERS)),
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
        Some((id, MEMBERS)),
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
        Err(err) => refused(&store, principal, err, Some((id, OVERVIEW)), None).await,
    }
}
