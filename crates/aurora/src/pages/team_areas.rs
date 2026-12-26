//! The Projects section of a team's window: a list of its projects, one section
//! per project with its instructions and folders, and the versions of the
//! instructions. Each is a form of its own that posts back to the window. The
//! rules live in `aurora_store::team_areas`.

use aurora_store::area_versions::{State, Version};
use aurora_store::team_areas::{self, AreaText, TeamProject};
use aurora_store::teams::{Team, TeamSort};
use aurora_store::{Store, StoreError, now_millis};
use axum::extract::{Path, State as AxumState};
use axum::response::Response;
use axum::{Extension, Form};
use maud::{Markup, html};
use serde::Deserialize;

use aurora_store::auth::Principal;

use super::contexts::apply;
use super::project_settings_view::{ICON_BACK, ICON_CHEVRON, block, head_text};
use super::teams::{self, PROJECTS, PageData, window_id};
use super::{listing, shell};
use crate::routes::ApiError;

/// What one team's window shows about its projects.
#[derive(Default)]
pub(super) struct Projects {
    pub rows: Vec<TeamProject>,
    /// The versions of each area's instructions; only the owner gets them.
    pub versions: Vec<(i64, Vec<Version>)>,
}

/// An area's text that was refused, to be shown in its form again.
pub(super) struct TypedArea {
    pub section: String,
    pub instructions: String,
    pub paths: String,
    pub limit: bool,
}

/// The section of one row of the list.
fn section_of(row: &TeamProject) -> String {
    match &row.area {
        Some(area) => format!("area-{}", area.id),
        None => format!("project-{}", row.key),
    }
}

/// Whether `name` is a section made here.
pub(super) fn is_section(name: &str) -> bool {
    ["area-", "project-", "versions-"].iter().any(|prefix| {
        name.strip_prefix(prefix)
            .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric()))
    })
}

fn title(team: &Team, rows: &[TeamProject], row: &TeamProject) -> String {
    let several = rows.iter().filter(|r| r.key == row.key).count() > 1;
    match &row.area {
        Some(area) if several => format!("{} in {} \u{b7} {}", team.name, row.name, area.name),
        _ => format!("{} in {}", team.name, row.name),
    }
}

fn back(section: &str, words: &str) -> Markup {
    html! {
        button.window-back type="button" data-show=(section) {
            (shell::icon(ICON_BACK)) (words)
        }
    }
}

fn path_badges(paths: &[String]) -> Markup {
    html! {
        @for path in paths.iter().take(2) { span.badge.mono data-variant="outline" { (path) } }
        @if paths.len() > 2 {
            span.badge data-variant="outline" title=(paths.join(", ")) { "+" (paths.len() - 2) }
        }
    }
}

fn list(data: &PageData, team: &Team, projects: &Projects) -> Markup {
    let human = team.sort == TeamSort::Human;
    html! {
        @if projects.rows.is_empty() {
            div.dash-quiet {
                (listing::tile(6, listing::ICON_FOLDERS))
                p {
                    strong { "No project yet" }
                    @if human { "Add one to give the team folders and instructions there." }
                    @else { "The team can work nowhere until a project is added." }
                }
            }
        } @else {
            ul.window-rows.rows-areas {
                @for row in &projects.rows {
                    @let paths = row.area.as_ref().map_or(&[][..], |area| area.paths.as_slice());
                    li {
                        (listing::tile(2, listing::ICON_FOLDERS))
                        div {
                            span.row-name {
                                button.btn.row-link type="button" data-variant="link"
                                    data-show=(section_of(row)) { (row.name) }
                                @if row.area.as_ref().is_some_and(|a| a.pending_version.is_some()) {
                                    " " span.badge data-variant="secondary" { "Waiting for approval" }
                                }
                            }
                            span.meta.row-line {
                                @if paths.is_empty() { "No folders yet" }
                                @else if human { "Folders are hints for the member's agent" }
                                @else if row.area.as_ref().is_some_and(|a| a.limit_paths) {
                                    "May change only its folders"
                                } @else { "May change any folder" }
                            }
                        }
                        span.window-badges.wide-only { (path_badges(paths)) }
                        span.badge data-variant="outline" { (row.key) }
                        (shell::icon(ICON_CHEVRON))
                    }
                }
            }
        }
        @if data.owner && !addable(data, projects).is_empty() {
            div {
                button.btn type="button" data-variant="outline" data-size="sm" data-action="open-dialog"
                    data-dialog=(format!("add-project-{}", team.user_id)) {
                    (shell::icon(listing::ICON_PLUS)) "Add a project"
                }
            }
        }
    }
}

fn addable<'a>(data: &'a PageData, projects: &Projects) -> Vec<&'a (String, String)> {
    data.all_projects
        .iter()
        .filter(|(key, _)| projects.rows.iter().all(|row| row.key != *key))
        .collect()
}

fn hidden(data: &PageData, row: &TeamProject) -> Markup {
    html! {
        input type="hidden" name="request_id" value=(data.request_id);
        input type="hidden" name="project" value=(row.key);
        @if let Some(area) = &row.area { input type="hidden" name="area" value=(area.id); }
    }
}

fn approve_form(data: &PageData, team: &Team, row: &TeamProject, version: i64) -> Markup {
    html! {
        form method="post" action={ "/settings/teams/" (team.user_id) "/areas/approve" }
            data-busy="Approving\u{2026}" {
            (hidden(data, row))
            input type="hidden" name="version" value=(version);
            button.btn type="submit" data-variant="primary" data-size="sm" { "Approve these instructions" }
        }
    }
}

fn area_body(data: &PageData, team: &Team, row: &TeamProject, projects: &Projects) -> Markup {
    let human = team.sort == TeamSort::Human;
    let section = section_of(row);
    let area = row.area.as_ref();
    let instructions = area.map_or("", |a| a.instructions.as_str());
    let paths = area.map_or_else(String::new, |a| a.paths.join("\n"));
    let cards = format!(
        "{} of this team in this project.",
        listing::count(
            usize::try_from(row.open_cards).unwrap_or_default(),
            "open card",
            "open cards"
        )
    );
    if !data.owner {
        return html! {
            (block("Instructions for this project", "Added to the team's own instructions.", html! {
                @if instructions.trim().is_empty() { p.meta { "None yet." } }
                @else { p.window-text { (instructions) } }
            }))
            (block("Folders", "Where the team's work lives.", html! {
                @if paths.is_empty() { p.meta { "None." } }
                @else { p.window-text { (paths) } }
            }))
            (block("Cards", &cards, html! {}))
        };
    }
    let typed = data.typed_area.as_ref().filter(|t| t.section == section);
    let form = format!("{}-{section}", window_id(team.user_id));
    let id = |field: &str| format!("{form}-{field}");
    let versions = area.and_then(|area| {
        projects
            .versions
            .iter()
            .find(|(id, versions)| *id == area.id && !versions.is_empty())
            .map(|(id, _)| *id)
    });
    let waiting = area.and_then(|area| area.pending_version.map(|version| (area, version)));
    html! {
        @if let Some((area, version)) = waiting {
            div.alert role="note" {
                (shell::icon(listing::ICON_INFO))
                h2 { "Waiting for approval" }
                section {
                    p {
                        "The team wrote version " (version)
                        " of these instructions. Runs are not told them until a person approves."
                    }
                    div.window-buttons {
                        (approve_form(data, team, row, version))
                        button.btn type="button" data-variant="outline" data-size="sm"
                            data-show={ "versions-" (area.id) } { "Versions" }
                    }
                }
            }
        }
        form.window-section #(form) method="post"
            action={ "/settings/teams/" (team.user_id) "/areas" }
            data-busy="Saving\u{2026}" data-keep data-unsaved[typed.is_some()] {
            (hidden(data, row))
            div.field {
                label.label for=(id("instructions")) { "Instructions for this project" }
                textarea.textarea id=(id("instructions")) name="instructions" rows="6" maxlength="20000" {
                    "\n" (typed.map_or(instructions, |t| t.instructions.as_str()))
                }
                p.hint { "Added to the team's own instructions on every card here." }
            }
            div.field {
                label.label for=(id("paths")) { "Folders, one per line" }
                textarea.textarea.mono id=(id("paths")) name="paths" rows="3" spellcheck="false" {
                    "\n" (typed.map_or(paths.as_str(), |t| t.paths.as_str()))
                }
                p.hint {
                    @if human {
                        "Hints: they say where the work lives. Aurora cannot limit what a person's own agent changes."
                    } @else {
                        "Where the team's work lives."
                    }
                }
            }
            @if !human {
                label.window-check {
                    input.input type="checkbox" role="switch" name="limit" value="on"
                        checked[typed.map_or_else(|| area.is_none_or(|a| a.limit_paths), |t| t.limit)];
                    "Runs may change only these folders (and the shared ones)"
                }
            }
        }
        @if let Some(id) = versions.filter(|_| waiting.is_none()) {
            div {
                button.btn type="button" data-variant="outline" data-size="sm"
                    data-show={ "versions-" (id) } { "Versions" }
            }
        }
        (block("Cards", &cards, html! {}))
        div {
            button.btn type="button" data-variant="outline" data-size="sm" data-action="open-dialog"
                data-dialog=(remove_id(team, row)) { "Remove from this project" }
        }
    }
}

fn versions_body(data: &PageData, team: &Team, row: &TeamProject, versions: &[Version]) -> Markup {
    html! {
        @for version in versions {
            section.window-block {
                h3 {
                    "Version " (version.version) " "
                    @match version.state {
                        State::InForce => span.badge data-variant="secondary" { "In force" },
                        State::Waiting => span.badge data-variant="outline" { "Waiting for approval" },
                        State::Past => span.badge data-variant="outline" { "Past" },
                    }
                }
                p.meta {
                    @if let Some(by) = &version.by { "by " (by) " \u{b7} " }
                    (super::time::when_tag(version.created))
                }
                pre.ctx-preview { (version.instructions) }
                @if version.state == State::Waiting {
                    (approve_form(data, team, row, version.version))
                }
            }
        }
    }
}

/// The list, and behind it a section for every project and its versions.
/// `shown` is the section the window opens with.
pub(super) fn sections(
    data: &PageData,
    team: &Team,
    projects: &Projects,
    shown: &str,
    message: Option<&Markup>,
) -> Markup {
    let said = |name: &str| message.filter(|_| name == shown);
    html! {
        section.window-section data-section=(PROJECTS) aria-label="Projects" hidden[shown != PROJECTS] {
            (super::window::to_list("Team"))
            (head_text("Projects", html! { "Where it works: folders and instructions per project." }, html! {}))
            @if let Some(message) = said(PROJECTS) { (message) }
            (list(data, team, projects))
        }
        @for row in &projects.rows {
            @let name = section_of(row);
            @let heading = title(team, &projects.rows, row);
            section.window-section data-section=(name) aria-label=(heading) hidden[shown != name] {
                (back(PROJECTS, "Projects"))
                (head_text(&heading, html! { "What applies to this team's work in this project." }, html! {}))
                @if let Some(message) = said(&name) { (message) }
                (area_body(data, team, row, projects))
            }
            @if let Some(area) = &row.area {
                @if let Some((_, versions)) = projects.versions.iter().find(|(id, _)| *id == area.id) {
                    @let at = format!("versions-{}", area.id);
                    section.window-section data-section=(at) aria-label="Versions" hidden[shown != at] {
                        (back(&name, &heading))
                        (head_text("Versions of the instructions", html! { "The newest first." }, html! {}))
                        @if let Some(message) = said(&at) { (message) }
                        (versions_body(data, team, row, versions))
                    }
                }
            }
        }
    }
}

fn remove_id(team: &Team, row: &TeamProject) -> String {
    format!("remove-project-{}-{}", team.user_id, section_of(row))
}

/// The dialogs the sections open, for the owner.
pub(super) fn dialogs(data: &PageData, team: &Team, projects: &Projects) -> Markup {
    if !data.owner {
        return html! {};
    }
    let add = format!("add-project-{}", team.user_id);
    let free = addable(data, projects);
    html! {
        (listing::dialog(&add, false, html! {
            form method="post" action={ "/settings/teams/" (team.user_id) "/projects" }
                data-busy="Adding\u{2026}" {
                input type="hidden" name="request_id" value=(data.request_id);
                (listing::dialog_parts(&add, "Add a project", "The team gets an area there.", html! {
                    section {
                        div.field {
                            label.label for={ (add) "-project" } { "Project" }
                            select.select id={ (add) "-project" } name="project" {
                                @for (key, name) in &free {
                                    option value=(key) { (name) " (" (key) ")" }
                                }
                            }
                        }
                    }
                    footer {
                        (listing::cancel())
                        button.btn type="submit" data-variant="primary" { "Add" }
                    }
                }))
            }
        }))
        @for row in &projects.rows {
            @let id = remove_id(team, row);
            dialog.dialog.confirm-dialog id=(id) aria-labelledby={ (id) "-title" }
                aria-describedby={ (id) "-about" } {
                form method="post" action={ "/settings/teams/" (team.user_id) "/areas/remove" }
                    data-busy="Removing\u{2026}" {
                    (hidden(data, row))
                    (listing::dialog_parts(&id, &format!("Remove from {}?", row.name),
                        "Its open cards there keep the team until you move them. Its instructions and folders there are left without a team.",
                        html! {
                        footer {
                            (listing::cancel())
                            button.btn data-variant="destructive" type="submit" { "Remove" }
                        }
                    }))
                }
            }
        }
    }
}

#[derive(Deserialize)]
pub(super) struct RowForm {
    project: String,
    area: Option<i64>,
    version: Option<i64>,
    #[serde(default)]
    instructions: String,
    #[serde(default)]
    paths: String,
    limit: Option<String>,
    #[serde(default)]
    request_id: String,
}

fn unix_lines(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// `POST /settings/teams/{id}/projects`: adds a project to the team.
pub(super) async fn add(
    AxumState(store): AxumState<Store>,
    Extension(principal): Extension<Principal>,
    Path(team): Path<i64>,
    Form(form): Form<RowForm>,
) -> Result<Response, ApiError> {
    let key = form.project;
    let fingerprint = serde_json::json!(["add-project", team, key]).to_string();
    teams::change(
        &store,
        principal,
        &form.request_id,
        fingerprint,
        "saved",
        Some((team, PROJECTS.to_string())),
        move |tx| team_areas::add_project(tx, now_millis(), &principal, team, &key).map(drop),
    )
    .await
}

/// `POST /settings/teams/{id}/areas`: the instructions and folders of one
/// project.
pub(super) async fn save(
    AxumState(store): AxumState<Store>,
    Extension(principal): Extension<Principal>,
    Path(team): Path<i64>,
    Form(form): Form<RowForm>,
) -> Result<Response, ApiError> {
    let section = match form.area {
        Some(area) => format!("area-{area}"),
        None => format!("project-{}", form.project),
    };
    let instructions = unix_lines(&form.instructions);
    let paths = unix_lines(&form.paths);
    let limit = form.limit.is_some();
    let fingerprint = serde_json::json!([
        "save-area",
        team,
        form.project,
        form.area,
        instructions,
        paths,
        limit
    ])
    .to_string();
    let typed = TypedArea {
        section: section.clone(),
        instructions: instructions.clone(),
        paths: paths.clone(),
        limit,
    };
    let (key, area) = (form.project.clone(), form.area);
    let done_at = if area.is_some() {
        section.clone()
    } else {
        PROJECTS.to_string()
    };
    let result = apply(
        &store,
        &principal,
        Some(&form.request_id),
        &[fingerprint.as_bytes()],
        move |tx| {
            let human = aurora_store::teams::get(tx, team)?.sort == TeamSort::Human;
            let text = AreaText {
                instructions,
                paths: paths
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_string)
                    .collect(),
                limit_paths: (!human).then_some(limit),
            };
            team_areas::save_area(tx, now_millis(), &principal, team, &key, area, text).map(drop)
        },
    )
    .await;
    match result {
        Ok(()) => Ok(teams::back("saved", Some((team, &done_at)))),
        // A refused text stays in the section it was typed in.
        Err(err) => {
            let open = Some((team, section));
            teams::refused(&store, principal, err, open, None, Some(typed)).await
        }
    }
}

/// `POST /settings/teams/{id}/areas/remove`.
pub(super) async fn remove(
    AxumState(store): AxumState<Store>,
    Extension(principal): Extension<Principal>,
    Path(team): Path<i64>,
    Form(form): Form<RowForm>,
) -> Result<Response, ApiError> {
    let (key, area) = (form.project, form.area);
    let fingerprint = serde_json::json!(["remove-project", team, key, area]).to_string();
    teams::change(
        &store,
        principal,
        &form.request_id,
        fingerprint,
        "saved",
        Some((team, PROJECTS.to_string())),
        move |tx| team_areas::remove_project(tx, now_millis(), &principal, team, &key, area),
    )
    .await
}

/// `POST /settings/teams/{id}/areas/approve`.
pub(super) async fn approve(
    AxumState(store): AxumState<Store>,
    Extension(principal): Extension<Principal>,
    Path(team): Path<i64>,
    Form(form): Form<RowForm>,
) -> Result<Response, ApiError> {
    let (Some(area), Some(version)) = (form.area, form.version) else {
        return Err(ApiError::from(StoreError::from(
            aurora_store::Rejection::Invalid("which version of which area?".into()),
        )));
    };
    let key = form.project;
    let fingerprint = serde_json::json!(["approve-area", team, key, area, version]).to_string();
    teams::change(
        &store,
        principal,
        &form.request_id,
        fingerprint,
        "saved",
        Some((team, format!("area-{area}"))),
        move |tx| team_areas::approve(tx, now_millis(), &principal, team, &key, area, version),
    )
    .await
}
