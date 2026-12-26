//! Project settings › Teams: which team holds what, the areas no team holds,
//! and the shared paths.

use aurora_store::agents;
use aurora_store::auth::Principal;
use aurora_store::project_contexts::{self, ProjectContext};
use aurora_store::teams::{self, Duty, Team, TeamSort};
use aurora_store::{Store, StoreError, now_millis, projects, team_areas, write_limit};
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect};
use axum::{Extension, Form};
use maud::{Markup, html};
use serde::Deserialize;

use super::contexts::{apply, fresh_request_id};
use super::project_settings::{self, Save, Shown};
use super::project_settings_view::{block, head, quiet, row_arrow};
use super::{PageResult, listing};
use crate::routes::ApiError;

struct Section {
    /// The teams that hold areas here, each with its areas.
    holding: Vec<(Team, Vec<ProjectContext>)>,
    /// Role teams that work here and hold nothing.
    roles: Vec<Team>,
    unowned: Vec<ProjectContext>,
    /// The teams an area can be given to.
    takers: Vec<Team>,
    shared: Vec<String>,
    owner: bool,
    request_id: String,
}

/// How many teams hold an area of the project.
pub(super) fn count(areas: &[ProjectContext]) -> usize {
    let mut holders: Vec<i64> = areas
        .iter()
        .filter(|area| !area.archived)
        .filter_map(|area| area.team_user_id)
        .collect();
    holders.sort_unstable();
    holders.dedup();
    holders.len()
}

/// `GET /p/{key}/settings/teams`.
pub(super) async fn page(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    headers: HeaderMap,
    Path(key): Path<String>,
) -> PageResult {
    let at = key.clone();
    let window = store
        .read(move |conn| {
            let section = load(conn, &actor, &at)?;
            let shown = Shown {
                section: "teams",
                address: format!("/p/{at}/settings/teams"),
                body: body(&at, &section),
                save: section.owner.then_some(Save::Changes),
            };
            project_settings::window(conn, &actor, &at, &shown)
        })
        .await?;
    Ok(project_settings::respond(&store, actor, key, &headers, StatusCode::OK, window).await?)
}

fn load(
    conn: &aurora_store::rusqlite::Connection,
    actor: &Principal,
    key: &str,
) -> Result<Section, StoreError> {
    let project = projects::get_project(conn, key)?;
    let areas: Vec<_> = project_contexts::list(conn, key)?
        .into_iter()
        .filter(|area| !area.archived)
        .collect();
    let all = teams::list(conn)?;
    let registry = agents::list_agents(conn, actor)?;
    let works_here = |team: &Team| {
        registry
            .iter()
            .any(|a| a.user_id == team.user_id && a.projects.iter().any(|p| p == key))
    };
    let mut holding = Vec::new();
    let mut roles = Vec::new();
    for team in &all {
        let held: Vec<_> = areas
            .iter()
            .filter(|area| area.team_user_id == Some(team.user_id))
            .cloned()
            .collect();
        if !held.is_empty() {
            holding.push((team.clone(), held));
        } else if team.duty == Duty::Role && team.enabled && works_here(team) {
            roles.push(team.clone());
        }
    }
    Ok(Section {
        holding,
        roles,
        unowned: areas
            .into_iter()
            .filter(|area| area.team_user_id.is_none())
            .collect(),
        takers: all.into_iter().filter(|team| team.enabled).collect(),
        shared: write_limit::shared_paths(conn, project.id)?,
        owner: actor.is_owner(),
        request_id: fresh_request_id(),
    })
}

fn icon(team: &Team) -> &'static str {
    match team.sort {
        TeamSort::Agent => listing::ICON_BOT,
        TeamSort::Human => listing::ICON_PEOPLE,
    }
}

/// The team's window, at `section` of it.
fn window_address(team: i64, section: &str) -> String {
    format!(
        "/settings/teams?team={team}&section={section}#{}/{section}",
        super::teams::window_id(team)
    )
}

#[derive(Deserialize)]
pub(super) struct OldAddress {
    key: String,
    /// What followed `settings/contexts/`: `new` or a context's id.
    rest: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct OldQuery {
    setup: Option<i64>,
}

/// The addresses of the contexts that are gone. One context leads the owner to
/// the window of the team that holds it, everything else to this section.
pub(super) async fn moved(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(address): Path<OldAddress>,
    Query(query): Query<OldQuery>,
) -> PageResult {
    let key = address.key.clone();
    let asked = address
        .rest
        .and_then(|rest| rest.parse::<i64>().ok())
        .or(query.setup);
    let held = store
        .read(move |conn| {
            let areas = project_contexts::list(conn, &key)?;
            Ok(asked.filter(|_| actor.is_owner()).and_then(|id| {
                areas
                    .iter()
                    .find(|area| area.id == id && !area.archived)
                    .and_then(|area| Some((area.team_user_id?, id)))
            }))
        })
        .await?;
    let to = match held {
        Some((team, area)) => window_address(team, &format!("area-{area}")),
        None => format!("/p/{}/settings/teams", address.key),
    };
    Ok(Redirect::to(&to).into_response())
}

fn path_badges(paths: &[&String]) -> Markup {
    html! {
        @for path in paths.iter().take(2) { span.badge.mono data-variant="outline" { (path) } }
        @if paths.len() > 2 {
            span.badge data-variant="outline" { "+" (paths.len() - 2) }
        }
    }
}

fn give_dialog(key: &str, section: &Section, area: &ProjectContext) -> Markup {
    let id = format!("give-area-{}", area.id);
    listing::dialog(
        &id,
        false,
        html! {
            form method="post" action={ "/p/" (key) "/settings/teams/give" } data-busy="Giving\u{2026}" {
                input type="hidden" name="request_id" value=(section.request_id);
                input type="hidden" name="area" value=(area.id);
                (listing::dialog_parts(&id, "Give the area to a team",
                    "Its instructions and folders move with it.", html! {
                    section {
                        @if section.takers.is_empty() {
                            p { "There is no team yet." }
                        } @else {
                            div.field {
                                label.label for={ (id) "-team" } { "Team" }
                                select.select id={ (id) "-team" } name="team" {
                                    @for team in &section.takers {
                                        option value=(team.user_id) { (team.name) }
                                    }
                                }
                            }
                        }
                    }
                    footer {
                        (listing::cancel())
                        button.btn type="submit" data-variant="primary"
                            disabled[section.takers.is_empty()] { "Give" }
                    }
                }))
            }
        },
    )
}

fn body(key: &str, section: &Section) -> Markup {
    let about =
        "Who holds which part of this project. Edit a team to change its folders or instructions.";
    let shared_about = "Any team may change these, even while limited to its own folders.";
    html! {
        (head(key, "Teams", about, html! {}))
        @if section.holding.is_empty() {
            (quiet(listing::ICON_PEOPLE, "No team holds anything here",
                "Add this project to a team to give it folders and instructions.",
                html! { a.btn data-variant="outline" data-size="sm" href="/settings/teams" { "Open Teams" } }))
        } @else {
            ul.window-rows.rows-contexts {
                @for (team, areas) in &section.holding {
                    @let paths = areas.iter().flat_map(|area| &area.paths).collect::<Vec<_>>();
                    li {
                        (listing::tile(listing::hue(team.user_id), icon(team)))
                        div {
                            span.row-name {
                                a.row-link href=(window_address(team.user_id, &format!("area-{}", areas[0].id))) {
                                    (team.name)
                                }
                                @if areas.iter().any(|area| area.pending_version.is_some()) {
                                    " " span.badge data-variant="secondary" { "Waiting for approval" }
                                }
                            }
                            span.meta.row-line { (team.description) }
                        }
                        span.window-badges.wide-only { (path_badges(&paths)) }
                        span.meta.wide-only {
                            (if team.sort == TeamSort::Human { "Human" } else { "Agent" })
                        }
                        (row_arrow())
                    }
                }
            }
        }
        @if !section.roles.is_empty() {
            (block("Role teams here", "They act on anyone's cards.", html! {
                div.window-badges {
                    @for team in &section.roles {
                        a.badge data-variant="outline"
                            href=(window_address(team.user_id, "projects")) { (team.name) }
                    }
                }
            }))
        }
        @if !section.unowned.is_empty() {
            (block("Areas without a team", "No team holds these. Give one to a team, or archive it.", html! {
                ul.window-rows.rows-team {
                    @for area in &section.unowned {
                        li {
                            (listing::tile(6, listing::ICON_FOLDERS))
                            div {
                                span.row-name { (area.name) }
                                span.meta {
                                    @if area.paths.is_empty() { "No folders" }
                                    @else { (area.paths.join(", ")) }
                                }
                            }
                            @if section.owner {
                                div.window-buttons {
                                    button.btn type="button" data-variant="outline" data-size="sm"
                                        data-action="open-dialog"
                                        data-dialog={ "give-area-" (area.id) } { "Give to a team" }
                                    form method="post" data-busy="Archiving\u{2026}"
                                        action={ "/p/" (key) "/settings/teams/archive" } {
                                        input type="hidden" name="request_id" value=(section.request_id);
                                        input type="hidden" name="area" value=(area.id);
                                        button.btn type="submit" data-variant="ghost" data-size="sm" { "Archive" }
                                    }
                                }
                            }
                        }
                    }
                }
                @if section.owner {
                    @for area in &section.unowned { (give_dialog(key, section, area)) }
                }
            }))
        }
        @if section.owner {
            form.window-form #window-form data-form="shared-paths" data-keep {
                (block("Shared paths", shared_about, html! {
                    textarea.textarea.mono #shared-paths name="paths" rows="3" spellcheck="false"
                        aria-label="Shared paths, one per line" placeholder="One path per line" {
                        (section.shared.join("\n"))
                    }
                }))
            }
        } @else {
            (block("Shared paths", shared_about, html! {
                @if section.shared.is_empty() { p.meta { "None." } }
                @else { div.window-badges { (path_badges(&section.shared.iter().collect::<Vec<_>>())) } }
            }))
        }
    }
}

#[derive(Deserialize)]
pub(super) struct AreaForm {
    area: i64,
    team: Option<i64>,
    request_id: Option<String>,
}

/// `POST /p/{key}/settings/teams/give`.
pub(super) async fn give(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Form(form): Form<AreaForm>,
) -> Result<Redirect, ApiError> {
    let Some(team) = form.team else {
        return Err(ApiError::from(StoreError::from(
            aurora_store::Rejection::Invalid("choose a team".into()),
        )));
    };
    let area = form.area;
    let fingerprint = serde_json::json!(["give-area", key, area, team]).to_string();
    let at = key.clone();
    apply(
        &store,
        &principal,
        form.request_id.as_deref(),
        &[fingerprint.as_bytes()],
        move |tx| team_areas::give(tx, now_millis(), &principal, &at, area, team),
    )
    .await?;
    Ok(Redirect::to(&format!("/p/{key}/settings/teams")))
}

/// `POST /p/{key}/settings/teams/archive`.
pub(super) async fn archive(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Form(form): Form<AreaForm>,
) -> Result<Redirect, ApiError> {
    let area = form.area;
    let fingerprint = serde_json::json!(["archive-area", key, area]).to_string();
    let at = key.clone();
    apply(
        &store,
        &principal,
        form.request_id.as_deref(),
        &[fingerprint.as_bytes()],
        move |tx| team_areas::archive(tx, now_millis(), &principal, &at, area),
    )
    .await?;
    Ok(Redirect::to(&format!("/p/{key}/settings/teams")))
}
