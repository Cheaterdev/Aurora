//! The settings of a project: one window over the page, with a list of
//! sections on the left and one address per section
//! (`/p/{key}/settings/columns`, ...).
//!
//! The script asks for an address and gets the window alone, which it shows
//! over the page the person is on. A browser that opens the address itself
//! gets the project's board with the window on it. Notes, the repository and
//! integration are the owner's; the store checks every change.

use aurora_store::auth::{self, Principal, Role, User};
use aurora_store::documents::DocumentSummary;
use aurora_store::ideas::{self, Approver};
use aurora_store::notes::NotesInfo;
use aurora_store::projects::{self, Column, IssueCounts, IssueType, Label, Project};
use aurora_store::rusqlite::Connection;
use aurora_store::{
    Rejection, Store, StoreError, documents, now_millis, project_contexts, webhooks,
};
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Redirect, Response};
use axum::{Extension, Form};
use maud::Markup;
use serde::Deserialize;

use super::contexts::apply;
use super::{PageResult, data, html_response, project_settings_view as view};
use crate::routes::ApiError;

/// Who looks at which project, and the numbers beside the sections.
pub(super) struct Shell {
    pub project: Project,
    pub owner: bool,
    pub columns: usize,
    pub types: usize,
    pub labels: usize,
    pub contexts: usize,
    /// The teams that hold an area here.
    pub teams: usize,
    pub approvers: usize,
    /// `None` when this person may not see them.
    pub webhooks: Option<usize>,
}

/// What the window shows.
pub(super) struct Shown {
    /// The section marked in the list.
    pub section: &'static str,
    /// The address of what is shown.
    pub address: String,
    pub body: Markup,
    /// The button that sends the text fields of the body, if it has any.
    pub save: Option<Save>,
}

pub(super) enum Save {
    /// Shown once something was changed.
    Changes,
    /// Always shown, with this word: the form makes something new.
    New(&'static str),
}

/// What a section draws from.
pub(super) enum Section {
    /// The open-cycle switch, for the owner.
    General(Option<bool>),
    Columns(Vec<Column>, IssueCounts),
    Types(Vec<IssueType>, IssueCounts),
    Labels(Vec<Label>, IssueCounts),
    Notes(NotesInfo, Vec<DocumentSummary>),
    Repository,
    Integration(Integration),
    Approvers(Approvers),
}

pub(super) struct Integration {
    pub allowed: bool,
    pub review: bool,
    pub agent_approvals: bool,
    pub validation: bool,
    /// Why integrating would be refused, known beforehand.
    pub checked_out: Option<String>,
}

pub(super) struct Approvers {
    pub owners: Vec<User>,
    pub approvers: Vec<Approver>,
    /// Members who are not approvers yet; only an owner gets them.
    pub others: Vec<User>,
    pub request_id: String,
}

/// The script says who it is with this header, as it does to the API.
pub(super) fn scripted(headers: &HeaderMap) -> bool {
    headers.contains_key("x-requested-with")
}

fn shell(conn: &Connection, actor: &Principal, key: &str) -> Result<Shell, StoreError> {
    let project = projects::get_project(conn, key)?;
    let webhooks = if actor.role == Role::Agent {
        None
    } else {
        Some(webhooks::list(conn, actor, key)?.len())
    };
    let areas = project_contexts::list(conn, key)?;
    Ok(Shell {
        owner: actor.is_owner(),
        columns: projects::list_columns(conn, key)?.len(),
        types: projects::list_issue_types(conn, key)?.len(),
        labels: projects::list_labels(conn, key)?.len(),
        contexts: areas.len(),
        teams: super::project_teams::count(&areas),
        approvers: ideas::list_approvers(conn, key)?.len(),
        webhooks,
        project,
    })
}

/// The window around what a section shows.
pub(super) fn window(
    conn: &Connection,
    actor: &Principal,
    key: &str,
    shown: &Shown,
) -> Result<Markup, StoreError> {
    Ok(view::window(&shell(conn, actor, key)?, shown))
}

/// The window alone for the script, else on the project's board.
pub(super) async fn respond(
    store: &Store,
    actor: Principal,
    key: String,
    headers: &HeaderMap,
    status: StatusCode,
    window: Markup,
) -> Result<Response, StoreError> {
    if scripted(headers) {
        return Ok(html_response(status, window));
    }
    let board = store
        .read(move |c| data::load_board(c, actor.user_id, &key))
        .await?;
    Ok(html_response(
        status,
        super::view::board_with_settings(&board, window),
    ))
}

fn load(
    conn: &Connection,
    actor: &Principal,
    key: &str,
    name: &str,
) -> Result<Section, StoreError> {
    let project = projects::get_project(conn, key)?;
    let owners_only = matches!(name, "notes" | "repository" | "integration");
    if owners_only && !actor.is_owner() {
        return Err(Rejection::NotFound("section".into()).into());
    }
    Ok(match name {
        "general" => Section::General(
            actor
                .is_owner()
                .then(|| aurora_store::cycles::required(conn, project.id))
                .transpose()?,
        ),
        "columns" => Section::Columns(
            projects::list_columns(conn, key)?,
            projects::issue_counts(conn, project.id)?,
        ),
        "types" => Section::Types(
            projects::list_issue_types(conn, key)?,
            projects::issue_counts(conn, project.id)?,
        ),
        "labels" => Section::Labels(
            projects::list_labels(conn, key)?,
            projects::issue_counts(conn, project.id)?,
        ),
        "notes" => Section::Notes(
            aurora_store::notes::info(conn, key)?,
            documents::list_documents(conn, key, false)?,
        ),
        "repository" => Section::Repository,
        "integration" => Section::Integration(Integration {
            allowed: aurora_store::integration::allowed(conn, project.id)?,
            review: aurora_store::review_gate::required(conn, project.id)?,
            agent_approvals: aurora_store::reviews::agent_approvals_count(conn, project.id)?,
            validation: aurora_store::validation_gate::required(conn, project.id)?,
            checked_out: None,
        }),
        "approvers" => Section::Approvers(load_approvers(conn, actor, key)?),
        _ => return Err(Rejection::NotFound("section".into()).into()),
    })
}

/// Owners approve without an entry; agents never approve.
fn load_approvers(
    conn: &Connection,
    actor: &Principal,
    key: &str,
) -> Result<Approvers, StoreError> {
    let approvers = ideas::list_approvers(conn, key)?;
    let (owners, members): (Vec<User>, Vec<User>) = auth::list_users(conn)?
        .into_iter()
        .filter(|user| user.kind == "human")
        .partition(|user| user.role == Role::Owner);
    let others = if actor.is_owner() {
        members
            .into_iter()
            .filter(|user| user.role == Role::Member)
            .filter(|user| !approvers.iter().any(|a| a.user_id == user.id))
            .collect()
    } else {
        Vec::new()
    };
    Ok(Approvers {
        owners,
        approvers,
        others,
        request_id: super::contexts::fresh_request_id(),
    })
}

async fn section(
    store: Store,
    actor: Principal,
    headers: HeaderMap,
    key: String,
    name: Option<String>,
) -> PageResult {
    let at = key.clone();
    let asked = name.clone();
    let (shell, mut section) = store
        .read(move |conn| {
            let shell = shell(conn, &actor, &at)?;
            let section = load(conn, &actor, &at, asked.as_deref().unwrap_or("general"))?;
            Ok((shell, section))
        })
        .await?;
    if let Section::Integration(settings) = &mut section
        && let Some(repo) = &shell.project.repo_path
    {
        settings.checked_out = crate::gitwork::integrate::checked_out_warning(
            &crate::gitwork::Git::system(),
            repo,
            shell.project.base_branch.as_deref(),
        )
        .await;
    }
    let mut shown = view::section(&shell, &section);
    if name.is_none() {
        shown.address = format!("/p/{key}/settings");
    }
    let window = view::window(&shell, &shown);
    Ok(respond(&store, actor, key, &headers, StatusCode::OK, window).await?)
}

/// `GET /p/{key}/settings`: on a phone the list of sections, elsewhere also
/// the first of them.
pub(super) async fn index(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> PageResult {
    section(store, actor, headers, key, None).await
}

/// `GET /p/{key}/settings/{section}`.
pub(super) async fn page(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    headers: HeaderMap,
    Path((key, name)): Path<(String, String)>,
) -> PageResult {
    section(store, actor, headers, key, Some(name)).await
}

/// `GET /p/{key}/settings/approvers`, which the form of the same address
/// needs as a route of its own.
pub(super) async fn approvers(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> PageResult {
    section(store, actor, headers, key, Some("approvers".to_string())).await
}

/// The addresses contexts had before: `/p/{key}/contexts`, `/p/{key}/areas`.
pub(super) async fn contexts_moved(Path(key): Path<String>, RawQuery(query): RawQuery) -> Redirect {
    let query = query.map(|query| format!("?{query}")).unwrap_or_default();
    Redirect::to(&format!("/p/{key}/settings/contexts{query}"))
}

#[derive(Deserialize)]
pub(super) struct ApproverForm {
    user_id: i64,
    allowed: bool,
    request_id: Option<String>,
}

/// `POST /p/{key}/settings/approvers`: the store keeps this to owners.
pub(super) async fn save_approver(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Form(form): Form<ApproverForm>,
) -> Result<Redirect, ApiError> {
    let (user_id, allowed) = (form.user_id, form.allowed);
    let fingerprint = serde_json::json!(["approver", key, user_id, allowed]).to_string();
    let at = key.clone();
    apply(
        &store,
        &principal,
        form.request_id.as_deref(),
        &[fingerprint.as_bytes()],
        move |tx| {
            ideas::set_approver(tx, now_millis(), &principal, &at, user_id, allowed).map(drop)
        },
    )
    .await?;
    Ok(Redirect::to(&format!("/p/{key}/settings/approvers")))
}
