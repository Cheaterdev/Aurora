//! The HTML of every page, as `maud` templates. `maud` escapes every
//! interpolated value, so user content is never raw HTML; nothing here uses
//! `PreEscaped`. The one exception is a document body, which goes through
//! `crate::markdown::render` and is interpolated as the `Markup` it returns:
//! that renderer is the only producer of unescaped user-derived HTML. Data for
//! the script goes in `data-*` attributes: the content security policy
//! forbids inline script and style.

use std::collections::HashMap;

use aurora_store::agents::Agent;
use aurora_store::auth::{Role, User};
use aurora_store::comments::{Comment, mention_ranges};
use aurora_store::documents::{Document, DocumentDetail, DocumentSummary, LinkedDocument};
use aurora_store::events::Event;
use aurora_store::idea_tracing::Served;
use aurora_store::ideas::{Idea, RequirementKind, RequirementStatus, Stage};
use aurora_store::initiatives::{Health, Initiative, InitiativeStatus, InitiativeView, Progress};
use aurora_store::intake::{LineChange, TriageStatus, line_changes};
use aurora_store::issues::{Issue, Priority};
use aurora_store::links::{Blocker, IssueLinks, LinkedIssue};
use aurora_store::outcome::RunOutcome;
use aurora_store::projects::{Column, IssueType, Label, Project, ProjectOverview, StateType};
use aurora_store::prompt::{TemplateSource, VariableInfo};
use aurora_store::runs::{Run, RunStatus, UsageTotals, WorktreeState};
use aurora_store::search::{Hit, Kind, Segment};
use maud::{DOCTYPE, Markup, html};
use serde_json::Value;

use super::assets;
use super::claude_form;
use super::contexts::fresh_request_id;
use super::data::{
    ActivityData, AgentData, AgentsData, BoardData, CommentsData, DocumentData, DocumentsData,
    HistoryData, HomeData, InitiativeData, InitiativesData, IssueData, PromptData, RevisionData,
    RunPageData, RunsData, SEARCH_PAGE_SIZE, SearchData, SearchOutcome,
};
use super::forms::{self, FieldError, empty_box, error_summary, field_error, label_text};
use super::ideas_view::{self, stage_badge};
use super::initiative_content::{self, requirements_section, sketch_notice};
use super::listing;
use super::shell;
use super::theme;
use super::time::{utc_text, when_tag};
use crate::markdown;

const PRIORITIES: [Priority; 4] = [
    Priority::Urgent,
    Priority::High,
    Priority::Medium,
    Priority::Low,
];

const STATUSES: [InitiativeStatus; 6] = [
    InitiativeStatus::Proposed,
    InitiativeStatus::Planned,
    InitiativeStatus::Active,
    InitiativeStatus::Paused,
    InitiativeStatus::Completed,
    InitiativeStatus::Canceled,
];

pub struct Frame<'a> {
    pub title: &'a str,
    /// `board`, `issue`, `changes`, `run`, `runs`, `dashboard`,`initiatives`, `initiative`, `documents`, `document`, `history`,
    /// `revision`, `home`, `settings`, `sign-in` or `setup`; the script picks its behaviour from it.
    pub page: &'static str,
    pub user: Option<&'a User>,
    pub project: Option<&'a Project>,
    pub last_event: Option<i64>,
    pub issue_id: Option<i64>,
    pub issue_number: Option<i64>,
    pub initiative_id: Option<i64>,
    pub document_id: Option<i64>,
    pub run_id: Option<i64>,
    /// Links about the page as a whole, shown in the top bar.
    pub actions: Option<Markup>,
    /// Draw the full-page northern lights and sparkles whatever the saved
    /// theme, so previewing Aurora lights up the page; the stylesheet shows
    /// them only while the page's theme is Aurora.
    pub sky: bool,
}

impl<'a> Frame<'a> {
    pub fn new(title: &'a str, page: &'static str) -> Self {
        Frame {
            title,
            page,
            user: None,
            project: None,
            last_event: None,
            issue_id: None,
            issue_number: None,
            initiative_id: None,
            document_id: None,
            run_id: None,
            actions: None,
            sky: false,
        }
    }
}

pub(super) fn layout(frame: &Frame<'_>, content: Markup) -> Markup {
    let chosen = theme::current();
    html! {
        (DOCTYPE)
        html lang="en" class=[theme::dark_class(chosen.theme)]
            data-theme=(chosen.theme.as_str()) data-accent=(chosen.accent.as_str()) {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                meta name="color-scheme" content=(theme::color_scheme(chosen.theme));
                title { (frame.title) " \u{2013} Aurora" }
                link rel="icon" type="image/svg+xml" href=(assets::icon_url());
                // First: it declares the layer order the library's rules fall into.
                link rel="stylesheet" href=(assets::css_url());
                link rel="stylesheet" href=(assets::basecoat_css_url());
                link rel="stylesheet" href=(assets::chat_css_url());
                script src=(assets::basecoat_js_url()) defer {}
                script src=(assets::scroller_js_url()) defer {}
                script src=(assets::chat_js_url()) defer {}
                script src=(assets::js_url()) defer {}
            }
            body data-page=(frame.page)
                data-project=[frame.project.map(|p| p.key.as_str())]
                data-last-event=[frame.last_event]
                data-issue-id=[frame.issue_id]
                data-issue-number=[frame.issue_number]
                data-initiative-id=[frame.initiative_id]
                data-document-id=[frame.document_id]
                data-run-id=[frame.run_id] {
                a.skip href="#main" { "Skip to content" }
                div.app {
                    @if chosen.theme == aurora_store::preferences::Theme::Aurora || frame.sky {
                        canvas.aurora-sky.aurora-sky-page data-northern-lights aria-hidden="true" {}
                    }
                    (shell::sidebar(frame))
                    div.app-main {
                        (shell::top_bar(frame, chosen.theme))
                        main #main { (content) }
                    }
                }
                @if frame.user.is_some() {
                    (shell::command_search())
                }
                div #toasts.toasts role="status" aria-live="polite" {}
            }
        }
    }
}

// ---- sign-in, setup, errors ----

/// The field a setup refusal is about: a message that speaks of the password
/// is shown with the password, anything else with the name. The password is
/// never put back in the page.
fn account_error_field(error: Option<&str>) -> &'static str {
    match error {
        Some(text) if text.to_lowercase().contains("password") => "password",
        _ => "name",
    }
}

/// `bad` is the field the message is shown with.
fn account_fields(error: Option<&str>, bad: &str, name: &str, new_password: bool) -> Markup {
    html! {
        div.field {
            label.label for="name" { (label_text("Name", true)) }
            input.input #name name="name" autocomplete="username" required autofocus
                value=(name)
                aria-invalid=[(error.is_some() && bad == "name").then_some("true")]
                aria-describedby=[(error.is_some() && bad == "name").then_some("name-error")];
            (field_error("name", error.filter(|_| bad == "name")))
        }
        div.field {
            label.label for="password" { (label_text("Password", true)) }
            input.input #password name="password" type="password" required
                autocomplete=(if new_password { "new-password" } else { "current-password" })
                aria-invalid=[(error.is_some() && bad == "password").then_some("true")]
                aria-describedby=[(error.is_some() && bad == "password").then_some("password-error")];
            (field_error("password", error.filter(|_| bad == "password")))
        }
    }
}

pub fn sign_in(next: Option<&str>, error: Option<&str>, name: &str) -> Markup {
    let frame = Frame::new("Sign in", "sign-in");
    // The server does not say which of the two was wrong, so the message
    // belongs to the first field.
    let bad = "name";
    layout(
        &frame,
        html! {
            section.card-form.surface-card {
                h1 { "Sign in" }
                @if let Some(error) = error {
                    (error_summary(&[FieldError { id: bad, label: "Sign in", message: error }]))
                }
                form method="post" action="/sign-in" data-busy="Signing in\u{2026}" {
                    (account_fields(error, bad, name, false))
                    @if let Some(next) = next {
                        input type="hidden" name="next" value=(next);
                    }
                    button.btn data-variant="primary" type="submit" { "Sign in" }
                }
            }
        },
    )
}

pub fn setup(error: Option<&str>, name: &str) -> Markup {
    let frame = Frame::new("Set up", "setup");
    let bad = account_error_field(error);
    layout(
        &frame,
        html! {
            section.card-form.surface-card {
                h1 { "Welcome to Aurora" }
                p { "Create the owner account. You will be signed in afterwards." }
                @if let Some(error) = error {
                    (error_summary(&[FieldError { id: bad, label: "Owner account", message: error }]))
                }
                form method="post" action="/setup" data-busy="Creating\u{2026}" {
                    (account_fields(error, bad, name, true))
                    button.btn data-variant="primary" type="submit" { "Create owner" }
                }
            }
        },
    )
}

pub fn message(title: &str, text: &str, user: Option<&User>) -> Markup {
    let mut frame = Frame::new(title, "message");
    frame.user = user;
    layout(
        &frame,
        html! {
            section.card-form.surface-card {
                h1 { (title) }
                p { (text) }
                p { a.btn data-variant="outline" href="/" { "Back to the projects" } }
            }
        },
    )
}

// ---- search ----

/// Matched runs in `<mark>`; every piece of text is escaped by maud.
fn marked(segments: &[Segment]) -> Markup {
    html! {
        @for segment in segments {
            @if segment.matched { mark { (segment.text) } } @else { (segment.text) }
        }
    }
}

fn search_url(data: &SearchData, page: i64) -> String {
    let mut url = format!("/search?q={}", super::encode_component(&data.q));
    if let Some(project) = &data.project {
        url.push_str(&format!("&project={}", super::encode_component(project)));
    }
    if let Some(kind) = data.kind {
        url.push_str(&format!("&kind={}", kind.as_str()));
    }
    if data.include_archived {
        url.push_str("&include_archived=1");
    }
    if page > 1 {
        url.push_str(&format!("&page={page}"));
    }
    url
}

fn kind_label(kind: Kind) -> &'static str {
    match kind {
        Kind::Issue => "Issue",
        Kind::Comment => "Comment",
        Kind::Document => "Document",
        Kind::Idea => "Idea",
    }
}

fn search_hit(hit: &Hit) -> Markup {
    let key = hit.project.as_str();
    let href = match (hit.kind, &hit.issue, &hit.document) {
        (Kind::Issue, Some(issue), _) => format!("/p/{key}/{}", issue.number),
        (Kind::Comment, Some(issue), _) => format!(
            "/p/{key}/{}#comment-{}",
            issue.number,
            hit.comment_id.unwrap_or_default()
        ),
        (_, _, Some(document)) => format!("/p/{key}/documents/{}", document.id),
        _ => format!("/p/{key}"),
    };
    html! {
        li.search-hit.surface-card {
            div.hit-head {
                span.badge data-variant="secondary" { (kind_label(hit.kind)) }
                a.hit-title href=(href) {
                    @if let Some(issue) = &hit.issue {
                        span.key { (issue.identifier) }
                        @if hit.kind == Kind::Issue && !hit.title.is_empty() {
                            (marked(&hit.title))
                        } @else {
                            (issue.title)
                        }
                    } @else if let Some(document) = &hit.document {
                        @if hit.title.is_empty() { (document.title) } @else { (marked(&hit.title)) }
                    }
                }
                @if hit.archived { span.badge data-variant="destructive" { "Archived" } }
                @if hit.exact { span.badge data-variant="outline" { "Identifier match" } }
            }
            @if !hit.snippet.is_empty() {
                p.hit-snippet { (marked(&hit.snippet)) }
            }
        }
    }
}

pub fn search_page(data: &SearchData) -> Markup {
    let mut frame = Frame::new("Search", "search");
    frame.user = Some(&data.user);
    let kinds = [
        (None, "Everything"),
        (Some(Kind::Issue), "Issues"),
        (Some(Kind::Comment), "Comments"),
        (Some(Kind::Document), "Documents"),
    ];
    layout(
        &frame,
        html! {
            section.page.search-page {
                h1 { "Search" }
                form.search-filters.surface-list method="get" action="/search" {
                    div.field {
                        label.label for="search-page-q" { "Words" }
                        input.input #search-page-q type="search" name="q" value=(data.q)
                            maxlength="200" autocomplete="off";
                    }
                    div.field {
                        label.label for="search-project" { "Project" }
                        select.select #search-project name="project" {
                            option value="" selected[data.project.is_none()] { "All projects" }
                            @for project in &data.projects {
                                option value=(project.key)
                                    selected[data.project.as_deref() == Some(project.key.as_str())] {
                                    (project.key) " " (project.name)
                                }
                            }
                        }
                    }
                    div.field {
                        label.label for="search-kind" { "Look in" }
                        select.select #search-kind name="kind" {
                            @for (kind, label) in kinds {
                                option value=(kind.map_or("", Kind::as_str)) selected[data.kind == kind] {
                                    (label)
                                }
                            }
                        }
                    }
                    div.field.check data-orientation="horizontal" {
                        input.input #search-archived type="checkbox" name="include_archived" value="1"
                            checked[data.include_archived];
                        label.label for="search-archived" { "Include archived" }
                    }
                    button.btn data-variant="primary" type="submit" { "Search" }
                }
                @match &data.outcome {
                    SearchOutcome::Idle => {
                        div.empty {
                            header {
                                h2 { "Nothing searched yet." }
                                p {
                                    "Type words to find issues, comments and documents. "
                                    "An identifier such as TRK-12 jumps to that issue."
                                }
                            }
                        }
                    }
                    SearchOutcome::Refused { message, .. } => {
                        div.alert data-variant="destructive" role="alert" {
                            h2 { "The search was refused" }
                            section { p { (message) } }
                        }
                    }
                    SearchOutcome::Found(results) if results.hits.is_empty() => {
                        div.empty role="status" {
                            header {
                                h2 { "Nothing found for \u{201c}" (data.q) "\u{201d}." }
                                p { "Try fewer or different words, or loosen the filters." }
                            }
                        }
                    }
                    SearchOutcome::Found(results) => {
                        @let first = (data.page - 1) * SEARCH_PAGE_SIZE + 1;
                        @let last = first + i64::try_from(results.hits.len()).unwrap_or(0) - 1;
                        p.search-summary role="status" {
                            "Results " (first) "\u{2013}" (last) " of "
                            (results.total) @if results.total_capped { "+" }
                        }
                        ol.search-results {
                            @for hit in &results.hits { (search_hit(hit)) }
                        }
                        nav.pager aria-label="Result pages" {
                            @if data.page > 1 {
                                a.btn data-variant="outline" href=(search_url(data, data.page - 1)) { "Previous" }
                            }
                            span.pager-page { "Page " (data.page) }
                            @if last < results.total {
                                a.btn data-variant="outline" href=(search_url(data, data.page + 1)) { "Next" }
                            }
                        }
                    }
                }
            }
        },
    )
}

// ---- home ----

const PROJECT_ABOUT: &str = "A project holds the issues of one piece of work.";

pub fn home(data: &HomeData) -> Markup {
    let mut frame = Frame::new("Projects", "home");
    frame.user = Some(&data.user);
    let none = ProjectOverview::default();
    let overview = |project: &Project| data.overviews.get(&project.id).unwrap_or(&none);
    let working: usize = data
        .projects
        .iter()
        .map(|p| overview(p).working.len())
        .sum();
    let count = data.projects.len();
    layout(
        &frame,
        html! {
            section.page.projects-page #projects data-view="cards" {
                div.page-head {
                    div.page-title {
                        h1 { "Projects" }
                        @if count > 0 {
                            p.meta {
                                (count) (if count == 1 { " project" } else { " projects" })
                                @if working > 0 {
                                    " · " (working) (if working == 1 { " agent" } else { " agents" }) " working now"
                                }
                            }
                        }
                    }
                    @if count > 0 {
                        div.page-tools {
                            div.input-group {
                                span data-align="inline-start" { (shell::icon(ICON_SEARCH)) }
                                input #project-filter type="search" placeholder="Filter projects"
                                    aria-label="Filter projects by name or key" autocomplete="off";
                            }
                            div.button-group role="group" aria-label="View" {
                                (view_button("cards", "Cards", ICON_GRID, true))
                                (view_button("list", "List", ICON_LIST, false))
                            }
                        }
                    }
                }
                @if count == 0 {
                    div.empty {
                        header {
                            figure { (shell::icon(ICON_FOLDERS)) }
                            h2 { "No projects yet" }
                            p { (PROJECT_ABOUT) }
                        }
                        section {
                            button.btn data-variant="primary" type="button" data-action="new-project"
                                aria-controls="new-project" {
                                (shell::icon(ICON_PLUS)) "Create the first project"
                            }
                        }
                    }
                } @else {
                    div.project-grid {
                        @for project in &data.projects { (project_card(project, overview(project))) }
                        button.new-card type="button" data-action="new-project" aria-controls="new-project" {
                            span.project-tile { (shell::icon(ICON_PLUS)) }
                            span.new-card-name { "New project" }
                            span.meta { (PROJECT_ABOUT) }
                        }
                    }
                    div.item-group.project-rows role="list" {
                        @for project in &data.projects { (project_row(project, overview(project))) }
                        button.item.new-row type="button" data-action="new-project" aria-controls="new-project" {
                            figure { span.project-tile { (shell::icon(ICON_PLUS)) } }
                            section {
                                h3 { "New project" }
                                p { (PROJECT_ABOUT) }
                            }
                        }
                    }
                    div.empty #projects-none hidden {
                        header {
                            figure { (shell::icon(ICON_SEARCH)) }
                            h2 { "No project matches the filter" }
                            p { "Filter by a project's name or key." }
                        }
                        section {
                            button.btn data-variant="outline" type="button" data-action="clear-project-filter" {
                                "Clear the filter"
                            }
                        }
                    }
                }
                (new_project_dialog())
            }
        },
    )
}

fn view_button(view: &str, name: &str, icon: &str, on: bool) -> Markup {
    html! {
        button.btn data-variant=(if on { "secondary" } else { "outline" }) data-size="icon" type="button"
            data-action="project-view" data-view=(view) aria-pressed=(on.to_string()) title=(name) {
            (shell::icon(icon))
            span.sr-only { (name) }
        }
    }
}

/// One of six colours, from the key, so a project keeps its colour.
fn project_hue(key: &str) -> u32 {
    key.bytes().map(u32::from).sum::<u32>() % 6
}

/// The words the filter looks in.
fn project_filter_text(project: &Project) -> String {
    format!("{} {}", project.key, project.name).to_lowercase()
}

/// Key, repository folder and branch, as one muted line.
fn project_place(project: &Project) -> Markup {
    html! {
        span.key { (project.key) }
        @match &project.repo_path {
            Some(path) => {
                span.place title=(path) { (shell::icon(ICON_FOLDER)) (path) }
                @if let Some(branch) = &project.base_branch {
                    span.place { (shell::icon(ICON_BRANCH)) (branch) }
                }
            }
            None => { span { "No repository set" } }
        }
    }
}

fn done_bar(overview: &ProjectOverview) -> Markup {
    let total = overview.to_do + overview.in_progress + overview.done;
    let percent = if total > 0 {
        overview.done * 100 / total
    } else {
        0
    };
    html! {
        // The script sets the bar's width: the pages allow no inline style.
        div.progress role="progressbar" aria-label="Done" aria-valuemin="0" aria-valuemax="100"
            aria-valuenow=(percent) data-value=(percent) { span {} }
    }
}

fn project_menu(project: &Project) -> Markup {
    let id = format!("project-menu-{}", project.id);
    let base = format!("/p/{}", project.key);
    html! {
        div.card-action.dropdown-menu {
            button.btn data-variant="ghost" data-size="icon-sm" type="button" id={ (id) "-trigger" }
                aria-haspopup="menu" aria-controls=(id) aria-expanded="false" {
                (shell::icon(ICON_MORE))
                span.sr-only { (project.name) ": more" }
            }
            div id={ (id) "-popover" } data-popover aria-hidden="true" data-align="end" {
                div role="menu" id=(id) aria-labelledby={ (id) "-trigger" } {
                    a role="menuitem" href=(base) { (shell::icon(ICON_BOARD)) "Open board" }
                    a role="menuitem" href={ (base) "/initiatives" } { (shell::icon(ICON_FLAG)) "Initiatives" }
                    a role="menuitem" href={ (base) "/documents" } { (shell::icon(ICON_DOC)) "Documents" }
                    hr role="separator";
                    button role="menuitem" type="button" data-action="copy-key" data-key=(project.key) {
                        (shell::icon(ICON_COPY)) "Copy key"
                    }
                }
            }
        }
    }
}

/// A card that opens the board; the name's link covers the whole card.
fn project_card(project: &Project, overview: &ProjectOverview) -> Markup {
    let total = overview.to_do + overview.in_progress + overview.done;
    html! {
        article.card.project data-filter=(project_filter_text(project)) {
            header {
                span.project-tile data-hue=(project_hue(&project.key)) aria-hidden="true" { (project.key) }
                div.project-name {
                    h2 { a href={ "/p/" (project.key) } { (project.name) } }
                    p.meta { (project_place(project)) }
                }
                (project_menu(project))
            }
            section.project-counts {
                span { b { (overview.to_do) } " to do" }
                span { b { (overview.in_progress) } " in progress" }
                span { b { (overview.done) } " done" }
            }
            section {
                p.bar-label { span { "Done" } span { (overview.done) " of " (total) } }
                (done_bar(overview))
            }
            footer {
                (working_line(overview))
                @if let Some(at) = overview.last_change {
                    span.meta { "Updated " (when_tag(at)) }
                }
            }
        }
    }
}

fn working_line(overview: &ProjectOverview) -> Markup {
    html! {
        @match overview.working.as_slice() {
            [] => { span.meta { "No agent working" } }
            [one] => { span.working { span.pulse aria-hidden="true" {} (one) " is working" } }
            many => { span.working { span.pulse aria-hidden="true" {} (many.len()) " agents working" } }
        }
    }
}

/// The same project as one row of the list view.
fn project_row(project: &Project, overview: &ProjectOverview) -> Markup {
    html! {
        article.item.project-row data-variant="outline" role="listitem" data-filter=(project_filter_text(project)) {
            figure { span.project-tile data-hue=(project_hue(&project.key)) aria-hidden="true" { (project.key) } }
            section {
                h3 { a href={ "/p/" (project.key) } { (project.name) } }
                p.meta {
                    (project_place(project))
                    @if let Some(at) = overview.last_change { span { "updated " (when_tag(at)) } }
                }
            }
            aside {
                @if !overview.working.is_empty() {
                    span.badge data-variant="secondary" {
                        span.pulse aria-hidden="true" {} (overview.working.len()) " working"
                    }
                }
                span.project-counts {
                    span { b { (overview.to_do) } " to do" }
                    span { b { (overview.done) } " done" }
                }
                (done_bar(overview))
            }
        }
    }
}

/// The library's dialog, opened by any "New project" button. The name comes
/// first; the script suggests a key from it until the key is typed into.
fn new_project_dialog() -> Markup {
    html! {
        dialog.dialog #new-project aria-labelledby="new-project-title" aria-describedby="new-project-about" {
            form data-form="new-project" {
                header {
                    h2 #new-project-title { "New project" }
                    p #new-project-about { (PROJECT_ABOUT) }
                }
                section {
                    div.field {
                        label for="project-name" { "Name" }
                        input.input #project-name name="name" required maxlength="100"
                            placeholder="Tracker" autocomplete="off";
                    }
                    div.field {
                        label for="project-key" { "Key" }
                        input.input.key-input #project-key name="key" required minlength="2" maxlength="10"
                            pattern="[A-Z][A-Z0-9]{1,9}" placeholder="TRK" autocomplete="off"
                            aria-describedby="project-key-hint"
                            title="2-10 characters: an uppercase letter, then uppercase letters or digits";
                        p #project-key-hint {
                            "Starts every issue number, as in TRK-12. 2–10 capital letters or digits, starting with a letter."
                        }
                    }
                    p.field-msg role="alert" {}
                }
                footer {
                    button.btn data-variant="outline" type="button" data-action="close-dialog" { "Cancel" }
                    button.btn data-variant="primary" type="submit" { "Create project" }
                }
                button type="button" data-action="close-dialog" aria-label="Close" {
                    (shell::icon(ICON_CLOSE))
                }
            }
        }
    }
}

// ---- lookups shared by the board and the issue page ----

struct Lookup<'a> {
    columns: HashMap<i64, &'a str>,
    types: HashMap<i64, &'a str>,
    labels: HashMap<i64, &'a Label>,
    users: HashMap<i64, &'a str>,
    /// The users that are not people.
    agents: Vec<i64>,
    initiatives: HashMap<i64, &'a str>,
}

impl<'a> Lookup<'a> {
    fn new(
        columns: &'a [Column],
        types: &'a [IssueType],
        labels: &'a [Label],
        users: &'a [User],
        initiatives: &'a [Initiative],
    ) -> Self {
        Lookup {
            columns: columns.iter().map(|c| (c.id, c.name.as_str())).collect(),
            types: types.iter().map(|t| (t.id, t.name.as_str())).collect(),
            labels: labels.iter().map(|l| (l.id, l)).collect(),
            users: users.iter().map(|u| (u.id, u.name.as_str())).collect(),
            agents: users
                .iter()
                .filter(|u| u.kind != "human")
                .map(|u| u.id)
                .collect(),
            initiatives: initiatives
                .iter()
                .map(|i| (i.id, i.name.as_str()))
                .collect(),
        }
    }

    fn initiative(&self, id: i64) -> String {
        self.initiatives
            .get(&id)
            .map_or_else(|| format!("initiative {id}"), |n| (*n).to_string())
    }

    fn column(&self, id: i64) -> String {
        self.columns
            .get(&id)
            .map_or_else(|| format!("column {id}"), |n| (*n).to_string())
    }

    fn type_name(&self, id: i64) -> String {
        self.types
            .get(&id)
            .map_or_else(|| format!("type {id}"), |n| (*n).to_string())
    }

    fn user(&self, id: i64) -> String {
        self.users
            .get(&id)
            .map_or_else(|| format!("user {id}"), |n| (*n).to_string())
    }

    fn label(&self, id: i64) -> String {
        self.labels
            .get(&id)
            .map_or_else(|| format!("label {id}"), |l| l.name.clone())
    }
}

// ---- board ----

/// The users an issue can be given to: people and agents, not extensions or
/// disabled accounts.
fn assignable(users: &[User]) -> impl Iterator<Item = &User> {
    users
        .iter()
        .filter(|user| !user.disabled && user.kind != "extension")
}

/// "6 issues · 1 in progress · claude is working", under the board's title.
fn board_summary(data: &BoardData) -> String {
    let started: Vec<i64> = data
        .columns
        .iter()
        .filter(|column| column.state_type == StateType::Started)
        .map(|column| column.id)
        .collect();
    let total = data.issues.len();
    let in_progress = data
        .issues
        .iter()
        .filter(|issue| started.contains(&issue.column_id))
        .count();
    let mut agents: Vec<&str> = data.running.iter().map(|run| run.agent.as_str()).collect();
    agents.sort_unstable();
    agents.dedup();
    let mut parts = vec![
        format!("{total} {}", if total == 1 { "issue" } else { "issues" }),
        format!("{in_progress} in progress"),
    ];
    match agents.as_slice() {
        [] => {}
        [one] => parts.push(format!("{one} is working")),
        many => parts.push(format!("{} agents working", many.len())),
    }
    parts.join(" · ")
}

/// A user in a menu: the card's avatar, small, then the name.
fn menu_user(user: &User) -> Markup {
    let agent = user.kind != "human";
    html! {
        span.avatar.avatar-sm.avatar-agent[agent] aria-hidden="true" { (avatar_face(agent, &user.name)) }
        (user.name)
        @if agent { span.sr-only { " (agent)" } }
    }
}

/// "No one": an empty dashed avatar.
fn menu_nobody(text: &str) -> Markup {
    html! {
        span.avatar.avatar-sm.avatar-none aria-hidden="true" {}
        (text)
    }
}

/// A field whose control is a [`picker`]: its label names the picker's menu.
pub(super) fn picker_field(
    id: &str,
    name: &str,
    label: &str,
    options: &[(String, Markup)],
) -> Markup {
    html! {
        div.field {
            label id={ (id) "-label" } { (label) }
            (picker(id, name, options))
        }
    }
}

/// A dropdown of the library that picks one value: radio items, each with its
/// icon, and a hidden input the form sends. The script keeps them in step.
pub(super) fn picker(id: &str, name: &str, options: &[(String, Markup)]) -> Markup {
    picker_at(
        id,
        name,
        options,
        options.first().map_or("", |o| o.0.as_str()),
    )
}

/// A picker that starts on the option whose value is `chosen` (the first when none is).
pub(super) fn picker_at(
    id: &str,
    name: &str,
    options: &[(String, Markup)],
    chosen: &str,
) -> Markup {
    let start = options
        .iter()
        .find(|o| o.0 == chosen)
        .or_else(|| options.first());
    let value = start.map_or("", |o| o.0.as_str());
    html! {
        div.dropdown-menu.picker #(id) data-default=(value) {
            button.btn data-variant="outline" type="button" id={ (id) "-trigger" } aria-haspopup="menu"
                aria-controls={ (id) "-menu" } aria-expanded="false"
                aria-labelledby={ (id) "-label " (id) "-trigger" } {
                span.chosen { @if let Some((_, body)) = start { (body) } }
                (shell::icon(ICON_CHEVRON))
            }
            div id={ (id) "-popover" } data-popover aria-hidden="true" data-align="start" {
                div role="menu" id={ (id) "-menu" } aria-labelledby={ (id) "-label" } {
                    @for (option, body) in options {
                        div role="menuitemradio" aria-checked=((option == value).to_string()) data-value=(option) {
                            (body)
                        }
                    }
                }
            }
            input type="hidden" name=(name) value=(value);
        }
    }
}

/// One tickable line of a menu. The script flips `aria-checked`.
fn check_item(rule: &str, value: &str, body: Markup) -> Markup {
    html! {
        div role="menuitemcheckbox" aria-checked="false" data-rule=(rule) data-value=(value) {
            (body)
        }
    }
}

/// Labels, assignee and initiative. Ticks in one group widen the match, ticks
/// in different groups narrow it; the script does the matching.
fn filter_menu(data: &BoardData) -> Markup {
    html! {
        div.dropdown-menu.board-filter {
            button.btn data-variant="outline" type="button" #board-filter-trigger aria-haspopup="menu"
                aria-controls="board-filter-menu" aria-expanded="false" {
                (shell::icon(ICON_FILTER))
                "Filter"
                span.badge.filter-count data-variant="secondary" hidden { "0" }
            }
            div #board-filter-popover data-popover aria-hidden="true" data-align="end" {
                div role="menu" #board-filter-menu aria-labelledby="board-filter-trigger" {
                    @if !data.labels.is_empty() {
                        div role="group" aria-labelledby="filter-labels" {
                            div role="heading" #filter-labels { "Labels" }
                            @for label in &data.labels {
                                (check_item("label", &label.id.to_string(), html! {
                                    span.dot data-color=(label.color) {} (label.name)
                                }))
                            }
                        }
                        hr role="separator";
                    }
                    div role="group" aria-labelledby="filter-assignee" {
                        div role="heading" #filter-assignee { "Assignee" }
                        @for user in assignable(&data.users) {
                            (check_item("assignee", &user.id.to_string(), menu_user(user)))
                        }
                        (check_item("assignee", "", menu_nobody("No one")))
                    }
                    hr role="separator";
                    @if !data.contexts.is_empty() {
                        div role="group" aria-labelledby="filter-context" {
                            div role="heading" #filter-context { "Context" }
                            @for context in &data.contexts {
                                (check_item("context", &context.id.to_string(), html! { (context.name) }))
                            }
                            (check_item("context", "", html! { "No context" }))
                        }
                        hr role="separator";
                    }
                    div role="group" aria-labelledby="filter-initiative" {
                        div role="heading" #filter-initiative { "Initiative" }
                        @for initiative in &data.initiatives {
                            (check_item("initiative", &initiative.id.to_string(), html! {
                                (shell::icon(ICON_FLAG)) (initiative.name)
                            }))
                        }
                        (check_item("initiative", "", html! { (shell::icon(ICON_FLAG_OFF)) "No initiative" }))
                    }
                    hr role="separator";
                    div role="menuitem" data-action="clear-board-filter" { (shell::icon(ICON_CLOSE)) "Clear filters" }
                }
            }
        }
    }
}

/// The library's dialog behind every column's "+": each field an issue can be
/// created with. Status starts at the column whose "+" opened it.
fn context_options(
    contexts: &[aurora_store::project_contexts::ProjectContext],
    selected: Option<i64>,
) -> Markup {
    html! {
        option value="" selected[selected.is_none()] { "No context" }
        @for context in contexts.iter().filter(|context| !context.archived || Some(context.id) == selected) {
            option value=(context.id) selected[Some(context.id) == selected]
                data-context-name=(context.name)
                data-linked=(context.agents.iter().filter(|agent| agent.available).map(|agent| agent.user_id.to_string()).collect::<Vec<_>>().join(" "))
                data-archived[context.archived] {
                (context.name) @if context.archived { " (archived)" }
            }
        }
    }
}

fn new_issue_dialog(data: &BoardData) -> Markup {
    let project = &data.project;
    let status: Vec<(String, Markup)> = data
        .columns
        .iter()
        .map(|c| {
            (
                c.id.to_string(),
                html! { (state_icon(c.state_type)) (c.name) },
            )
        })
        .collect();
    let types: Vec<(String, Markup)> = data
        .types
        .iter()
        .map(|t| {
            (
                t.id.to_string(),
                html! { (shell::icon(ICON_TYPE)) (t.name) },
            )
        })
        .collect();
    let mut priorities = vec![(
        String::new(),
        html! { span.prio-icon { (priority_svg(None)) } "No priority" },
    )];
    for priority in [
        Priority::Urgent,
        Priority::High,
        Priority::Medium,
        Priority::Low,
    ] {
        priorities.push((
            priority.as_str().to_string(),
            html! {
                span.prio-icon data-priority=(priority.as_str()) { (priority_svg(Some(priority))) }
                (capitalized(priority.as_str()))
            },
        ));
    }
    let mut initiatives = vec![(String::new(), html! { (shell::icon(ICON_FLAG_OFF)) "None" })];
    initiatives.extend(data.initiatives.iter().map(|i| {
        (
            i.id.to_string(),
            html! { (shell::icon(ICON_FLAG)) (i.name) },
        )
    }));
    html! {
        dialog.dialog #new-issue aria-labelledby="new-issue-title" aria-describedby="new-issue-about" {
            form data-form="add-issue" {
                header {
                    h2 #new-issue-title { "New issue" }
                    p #new-issue-about { (project.name) " · " (project.key) }
                }
                section {
                    div.field {
                        label for="ni-title" { "Title" }
                        input.input #ni-title name="title" required maxlength="300"
                            placeholder="What needs doing" autocomplete="off";
                    }
                    div.field {
                        label for="ni-description" { "Description " span.optional { "(optional)" } }
                        textarea.textarea #ni-description name="description" rows="4" maxlength="50000"
                            placeholder="Details, steps, what done looks like. Markdown works." {}
                    }
                    div.issue-props {
                        (picker_field("ni-column", "column_id", "Status", &status))
                        (picker_field("ni-type", "type_id", "Type", &types))
                        (picker_field("ni-priority", "priority", "Priority", &priorities))
                        div.field {
                            label for="ni-context" { "Context" }
                            select.select #ni-context name="context_id" data-context-picker { (context_options(&data.contexts, None)) }
                        }
                        div.field {
                            label for="ni-assignee" { "Assignee" }
                            select.select #ni-assignee name="assignee_id" {
                                option value="" { "Unassigned" }
                                @for user in assignable(&data.users) {
                                    option value=(user.id) data-agent[user.role == Role::Agent] { (user.name) }
                                }
                            }
                        }
                        div.field {
                            label #ni-labels-label { "Labels" }
                            @if data.labels.is_empty() {
                                p.hint { "None yet: add them in Project settings." }
                            } @else {
                                div.dropdown-menu.label-picker {
                                    button.btn data-variant="outline" type="button" #ni-labels-trigger
                                        aria-haspopup="menu" aria-controls="ni-labels-menu" aria-expanded="false"
                                        aria-labelledby="ni-labels-label ni-labels-trigger" {
                                        span.chosen { "None" }
                                        (shell::icon(ICON_CHEVRON))
                                    }
                                    div #ni-labels-popover data-popover aria-hidden="true" data-align="start" {
                                        div role="menu" #ni-labels-menu aria-labelledby="ni-labels-trigger" {
                                            @for label in &data.labels {
                                                (check_item("label", &label.id.to_string(), html! {
                                                    span.dot data-color=(label.color) {} (label.name)
                                                }))
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        (picker_field("ni-initiative", "initiative", "Initiative", &initiatives))
                        div.field {
                            label for="ni-parent" { "Parent issue" }
                            input.input #ni-parent name="parent" type="number" min="1" inputmode="numeric"
                                placeholder="Number, such as 4";
                        }
                    }
                    p.field-msg role="alert" {}
                }
                footer {
                    label.again {
                        input.input type="checkbox" role="switch" name="again";
                        "Create another"
                    }
                    button.btn data-variant="outline" type="button" data-action="close-dialog" { "Cancel" }
                    button.btn data-variant="primary" type="submit" { "Create issue" }
                }
                button type="button" data-action="close-dialog" aria-label="Close" {
                    (shell::icon(ICON_CLOSE))
                }
            }
        }
    }
}

fn capitalized(word: &str) -> String {
    let mut chars = word.chars();
    chars
        .next()
        .map(|first| first.to_uppercase().chain(chars).collect())
        .unwrap_or_default()
}

fn blocker_names(blockers: &[Blocker]) -> String {
    blockers
        .iter()
        .map(|b| b.identifier.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// The chip of a card in a list that a workflow limit stopped. The card's page
/// has the Dismiss button.
fn waiting_chip(stops: Option<&Vec<String>>) -> Markup {
    html! {
        @if let Some(stops) = stops {
            @let why = stops.join("; ");
            span.chip.chip-blocked title=(why) {
                "Waiting for a person"
                span.sr-only { ": " (why) }
            }
        }
    }
}

fn triage_chip(status: Option<TriageStatus>) -> Markup {
    html! {
        @if let Some(status) = status {
            span.chip.chip-triage.chip-blocked[status == TriageStatus::NeedsAnswer]
                data-triage=(status.name()) {
                (status.label())
            }
        }
    }
}

/// The text a person first wrote beside the card's text of today.
fn original_section(data: &IssueData) -> Markup {
    let issue = &data.detail.issue;
    let Some(original) = &data.detail.original else {
        return html! {};
    };
    let changed = original.title != issue.title || original.description != issue.description;
    if !changed && data.detail.readiness.is_none() {
        return html! {};
    }
    let lines = line_changes(&original.description, &issue.description);
    let added = lines
        .iter()
        .filter(|(c, _)| *c == LineChange::Added)
        .count();
    let removed = lines
        .iter()
        .filter(|(c, _)| *c == LineChange::Removed)
        .count();
    let mut summary: Vec<String> = Vec::new();
    if original.title != issue.title {
        summary.push("title changed".to_string());
    }
    for (count, word) in [(added, "added"), (removed, "removed")] {
        if count > 0 {
            let noun = if count == 1 { "line" } else { "lines" };
            summary.push(format!("{count} {noun} {word}"));
        }
    }
    // Folded by default: the card's text above is already the refined one.
    html! {
        section.accordion.original #original-text aria-labelledby="original-heading" {
            details {
                summary {
                    span.original-label {
                        (shell::icon(ICON_REFINED))
                        h2 #original-heading { "Original and refined text" }
                        span.badge data-variant="secondary" {
                            @if changed { (summary.join(", ")) } @else { "unchanged" }
                        }
                    }
                    (shell::icon(ICON_CHEVRON))
                }
                div.original-body {
                    h3 { "As first written" }
                    p { strong { (original.title) } }
                    @if !original.description.trim().is_empty() {
                        pre { (original.description) }
                    }
                    @if changed {
                        h3 { "What changed" }
                        @if original.title != issue.title {
                            p { "Title: " del { (original.title) } " " ins { (issue.title) } }
                        }
                        @if original.description != issue.description {
                            pre.text-changes {
                                @for (change, line) in &lines {
                                    @match change {
                                        LineChange::Same => { span { "  " (line) "\n" } }
                                        LineChange::Removed => { del { "- " (line) "\n" } }
                                        LineChange::Added => { ins { "+ " (line) "\n" } }
                                    }
                                }
                            }
                        }
                        h3 { "Refined text" }
                        p.hint { "The title and description above." }
                    } @else {
                        p.empty { "The text has not been changed since." }
                    }
                }
            }
        }
    }
}

/// The icon of a column, drawn from its state type alone.
fn state_icon(state: StateType) -> Markup {
    html! {
        svg.state-icon data-state=(state.as_str()) viewBox="0 0 16 16" aria-hidden="true"
            focusable="false" {
            circle.ring cx="8" cy="8" r="6" {}
            @match state {
                StateType::Backlog | StateType::Unstarted => {}
                StateType::Started => { path.fill d="M8 4.5a3.5 3.5 0 0 1 0 7z" {} }
                StateType::Completed => { path.cut d="M5 8.2l2.1 2.1L11 6.2" {} }
                StateType::Canceled => { path.cut d="M5.6 5.6l4.8 4.8M10.4 5.6l-4.8 4.8" {} }
            }
        }
    }
}

/// Bars that rise with the priority; urgent has a shape of its own.
fn priority_marker(priority: Priority) -> Markup {
    let name = priority.as_str();
    html! {
        span.prio data-priority=(name) title={ "Priority: " (name) } {
            (priority_svg(Some(priority)))
            span.sr-only { "Priority: " (name) }
        }
    }
}

/// The bars alone, hidden from screen readers; no priority is three faint bars.
fn priority_svg(priority: Option<Priority>) -> Markup {
    let bars = match priority {
        None => 0,
        Some(Priority::Low) => 1,
        Some(Priority::Medium) => 2,
        Some(Priority::High | Priority::Urgent) => 3,
    };
    html! {
        svg viewBox="0 0 16 16" aria-hidden="true" focusable="false" {
            @if priority == Some(Priority::Urgent) {
                path d="M2 2h12v12H2zM7 4.5v4.5h2V4.5zM7 10.5v2h2v-2z" fill-rule="evenodd" {}
            } @else {
                @for (n, (x, y)) in [(2, 10), (6, 6), (10, 2)].into_iter().enumerate() {
                    rect.off[n >= bars] x=(x) y=(y) width="3" height=(14 - y) rx="1" {}
                }
            }
        }
    }
}

fn initials(name: &str) -> String {
    let mut words = name.split_whitespace();
    let first = words.next().and_then(|word| word.chars().next());
    let last = words.next_back().and_then(|word| word.chars().next());
    first
        .into_iter()
        .chain(last)
        .flat_map(char::to_uppercase)
        .collect()
}

/// A person's initials, or the agent mark for anything that is not a person.
fn avatar(user: Option<&User>, name: &str) -> Markup {
    let agent = user.is_some_and(|user| user.kind != "human");
    html! {
        span.avatar.avatar-agent[agent] title=(name) {
            (avatar_face(agent, name))
            span.sr-only { "Assignee: " (name) @if agent { " (agent)" } }
        }
    }
}

/// What the avatar shows; hidden from screen readers, which get the name.
fn avatar_face(agent: bool, name: &str) -> Markup {
    html! {
        @if agent {
            svg viewBox="0 0 16 16" aria-hidden="true" focusable="false" {
                path d="M8 2v3M3 5h10v8H3zM6 8v2M10 8v2" {}
            }
        } @else {
            span aria-hidden="true" { (initials(name)) }
        }
    }
}

/// Who is working on the card and for how long.
fn work_block(run: &Run, key: &str, now: i64) -> Markup {
    html! {
        div.card-work {
            span.work-dot aria-hidden="true" {}
            strong { (run.agent) " is working" }
            span.work-spin aria-hidden="true" {}
            span.work-time {
                a href={ "/p/" (key) "/runs/" (run.id) } draggable="false" { "Run #" (run.id) }
                " · " (elapsed(now, run.started.unwrap_or(run.created)))
            }
        }
    }
}

fn card(issue: &Issue, key: &str, data: &BoardData, lookup: &Lookup<'_>) -> Markup {
    let blockers = data
        .blockers
        .get(&issue.id)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let running: Vec<&Run> = data
        .running
        .iter()
        .filter(|run| run.issue_number == issue.number)
        .collect();
    html! {
        li.card.blocked[issue.blocked].running[!running.is_empty()] draggable="true"
            data-number=(issue.number) data-column-id=(issue.column_id)
            // What the board's filter matches on.
            data-text=(format!("{} {}", issue.identifier, issue.title).to_lowercase())
            data-labels=(issue.labels.iter().map(i64::to_string).collect::<Vec<_>>().join(" "))
            data-assignee=(issue.assignee_id.map(|id| id.to_string()).unwrap_or_default())
            data-context=(issue.context_id.map(|id| id.to_string()).unwrap_or_default())
            data-initiative=(issue.initiative_id.map(|id| id.to_string()).unwrap_or_default()) {
            a.card-link href={ "/p/" (key) "/" (issue.number) } draggable="false" {
                span.ident { (issue.identifier) }
                " "
                span.card-title { (issue.title) }
            }
            @if let Some(priority) = issue.priority {
                (priority_marker(priority))
            }
            div.card-meta {
                @if issue.blocked {
                    span.chip.chip-blocked title={ "Blocked by " (blocker_names(blockers)) } {
                        "Blocked"
                        span.sr-only { " by " (blocker_names(blockers)) }
                    }
                }
                (waiting_chip(data.limit_stops.get(&issue.number)))
                (triage_chip(data.triage.get(&issue.number).copied()))
                @if data.removals.contains(&issue.id) {
                    span.chip.chip-blocked { "Removal requested" }
                }
                @if data.types.len() > 1 {
                    span.chip.chip-type { (lookup.type_name(issue.type_id)) }
                }
                @for id in &issue.labels {
                    @if let Some(label) = lookup.labels.get(id) {
                        span.chip.chip-label data-color=(label.color) { (label.name) }
                    }
                }
                @if let Some(context) = data.contexts.iter().find(|context| Some(context.id) == issue.context_id) {
                    span.chip.chip-type title="Task context" { (context.name) }
                }
                @if let Some(initiative) = issue.initiative_id {
                    span.chip.chip-initiative {
                        span.sr-only { "Initiative: " }
                        (lookup.initiative(initiative))
                    }
                }
            }
            @for run in &running {
                (work_block(run, key, data.now))
            }
            // Cards move by dragging, or from the Column field of the card's panel.
            @if let Some(assignee) = issue.assignee_id {
                div.card-foot {
                    (avatar(
                        data.users.iter().find(|user| user.id == assignee),
                        &lookup.user(assignee),
                    ))
                }
            }
        }
    }
}

/// The board itself; also what `GET /p/{key}/board` returns for live refreshes.
pub fn board_fragment(data: &BoardData) -> Markup {
    let lookup = Lookup::new(
        &data.columns,
        &data.types,
        &data.labels,
        &data.users,
        &data.initiatives,
    );
    let key = data.project.key.as_str();
    html! {
        div #board.board data-project=(key) data-now=(data.now) {
            @for column in &data.columns {
                @let cards: Vec<&Issue> =
                    data.issues.iter().filter(|i| i.column_id == column.id).collect();
                section.column.surface-canvas data-column-id=(column.id) data-state=(column.state_type.as_str())
                    aria-labelledby={ "column-" (column.id) } {
                    header.column-head {
                        (state_icon(column.state_type))
                        h2 id={ "column-" (column.id) } { (column.name) }
                        span.sr-only { "State: " (column.state_type.as_str()) }
                        span.count.badge data-variant="secondary" { (cards.len()) }
                        @if !data.types.is_empty() {
                            button.btn.column-add data-variant="ghost" data-size="icon-sm" type="button"
                                data-action="new-issue" data-column-id=(column.id) aria-controls="new-issue"
                                title={ "Add an issue to " (column.name) } {
                                (shell::icon(ICON_PLUS))
                                span.sr-only { "Add an issue to " (column.name) }
                            }
                        }
                    }
                    ol.cards data-column-id=(column.id) {
                        @for issue in &cards {
                            (card(issue, key, data, &lookup))
                        }
                    }
                    @if cards.is_empty() {
                        p.empty.column-empty { "No issues in " (column.name) "." }
                    }
                }
            }
        }
    }
}

/// The repository runs take their working copies from. Owner only: the caller
/// does not build it for anyone else.
fn repository_form(project: &Project) -> Markup {
    html! {
        form.settings-form data-form="repo-settings" {
            p.hint {
                "Each run of an agent without a fixed working folder gets its own git worktree of this repository. "
                "Leave it empty to give runs an empty folder instead."
            }
            div.field {
                label.label for="repo-path" { "Repository folder" }
                input.input #repo-path name="repo_path" maxlength="1000" autocomplete="off"
                    value=(project.repo_path.as_deref().unwrap_or(""))
                    placeholder="The folder of an existing git repository";
            }
            div.field {
                label.label for="base-branch" { "Base branch" }
                input.input #base-branch name="base_branch" maxlength="200" autocomplete="off"
                    value=(project.base_branch.as_deref().unwrap_or(""))
                    placeholder="Empty: the repository's default branch";
            }
            button.btn data-variant="outline" type="submit" { "Save repository" }
            p.field-msg role="alert" {}
        }
    }
}

/// "Allow integration". Owner only: the caller does not build it for anyone
/// else.
fn integration_form(allowed: bool) -> Markup {
    html! {
        form.settings-form data-form="integration-settings" {
            h3 { "Integration" }
            p.hint {
                "When this is on, a person or a coordinator agent can integrate a task's change: "
                "Aurora joins its newest revision into the base branch of the repository on this server. "
                "It never happens by itself, and a change with conflicting files is left as it is. "
                "Off by default."
            }
            div.field {
                label.label.switch-line {
                    input.input type="checkbox" role="switch" name="allowed" checked[allowed];
                    "Allow integration"
                }
            }
            button.btn data-variant="outline" type="submit" { "Save integration" }
            p.field-msg role="alert" {}
        }
    }
}

fn review_requirement_form(required: bool) -> Markup {
    html! {
        form.settings-form data-form="review-requirement-settings" {
            h3 { "Review before integration" }
            p.hint {
                "When this is on, a change is integrated only after its newest revision "
                "is approved. The owner can override it for one revision, with a reason."
            }
            div.field {
                label.label.switch-line {
                    input.input type="checkbox" role="switch" name="required" checked[required];
                    "Require review before integration"
                }
            }
            button.btn data-variant="outline" type="submit" { "Save review requirement" }
            p.field-msg role="alert" {}
        }
    }
}

fn validation_requirement_form(required: bool) -> Markup {
    html! {
        form.settings-form data-form="validation-requirement-settings" {
            h3 { "Validation before integration" }
            p.hint {
                "When this is on, a change is integrated only after the checks the validation "
                "policy requires for its newest revision have passed. The owner can override it "
                "for one revision, with a reason. Off by default."
            }
            div.field {
                label.label.switch-line {
                    input.input type="checkbox" role="switch" name="required" checked[required];
                    "Validation required before integration"
                }
            }
            button.btn data-variant="outline" type="submit" { "Save validation requirement" }
            p.field-msg role="alert" {}
        }
    }
}

/// The task's validation, apart from its column.
fn validation_field(validation: &aurora_store::validation_gate::Validation) -> Markup {
    use aurora_store::validation_gate::Status;
    let word = |state: Status| match state {
        Status::NotRequired => "not required",
        other => other.as_str(),
    };
    let short = |revision: &str| revision.chars().take(10).collect::<String>();
    html! {
        div.field.task-validation data-state=(validation.state.as_str()) {
            span.label { "Validation" }
            p { (word(validation.state)) }
            @if let Some(revision) = &validation.revision
                && validation.state != Status::NotRequired
            {
                p.meta { "Revision " code title=(revision) { (short(revision)) } }
            }
            @if !validation.failed.is_empty() {
                p.meta { "Failed: " (validation.failed.join(", ")) }
            }
            @if let Some(earlier) = &validation.stale_pass {
                p.meta {
                    "The pass of revision " code title=(earlier) { (short(earlier)) } " is stale."
                }
            }
        }
    }
}

fn agent_approvals_form(counts: bool) -> Markup {
    html! {
        form.settings-form data-form="agent-approvals-settings" {
            h3 { "Agent approvals" }
            p.hint {
                "An agent's approval of a change is always recorded and shown as an agent's. "
                "When this is on, it also counts towards the revision being approved. "
                "Off by default: only a person's approval counts."
            }
            div.field {
                label.label.switch-line {
                    input.input type="checkbox" role="switch" name="counts" checked[counts];
                    "Agent approvals count"
                }
            }
            button.btn data-variant="outline" type="submit" { "Save agent approvals" }
            p.field-msg role="alert" {}
        }
    }
}

/// One line, the library's Alert, while a document is pinned. Pinning and
/// unpinning are in the settings sheet.
fn coordinator_notes_line(data: &BoardData) -> Markup {
    let key = &data.project.key;
    html! {
        @if let Some(pinned) = &data.notes.pinned {
            div.alert.board-notes role="note" aria-labelledby="notes-heading" {
                (shell::icon(ICON_PIN))
                h2 #notes-heading { "Coordinator notes: " span.notes-title { (pinned.title) } }
                section {
                    p {
                        "Pinned for the agents · " (pinned.chars) " characters · changed "
                        (when_tag(pinned.updated)) " · "
                        a href={ "/p/" (key) "/documents/" (pinned.document_id) } { "Open" }
                    }
                }
            }
        }
    }
}

/// The Notes tab of the settings sheet. Owner only: the caller does not build
/// it for anyone else.
fn pin_notes_form(data: &BoardData) -> Markup {
    html! {
        p.hint { "A pinned document is given to every agent that works in this project." }
        @if data.documents.is_empty() {
            p.hint {
                a href={ "/p/" (data.project.key) "/documents" } { "Create a document" }
                " first; it can then be pinned here."
            }
        } @else {
            form.settings-form data-form="pin-notes" {
                div.field {
                    label.label for="notes-document" { "Document to pin" }
                    select.select #notes-document name="document" {
                        @for doc in &data.documents {
                            option value=(doc.id)
                                selected[data.notes.pinned.as_ref().is_some_and(|p| p.document_id == doc.id)] {
                                (doc.title)
                            }
                        }
                    }
                }
                button.btn data-variant="outline" type="submit" { "Pin as coordinator notes" }
                p.field-msg role="alert" {}
            }
        }
        @if data.notes.pinned.is_some() {
            form.settings-form data-form="unpin-notes" {
                button.btn data-variant="ghost" type="submit" { "Unpin" }
                p.field-msg role="alert" {}
            }
        }
    }
}

/// A tab of the settings sheet and its panel; the library switches them.
fn settings_tab(id: &str, name: &str, first: bool) -> Markup {
    html! {
        button type="button" role="tab" id={ "settings-tab-" (id) } aria-controls={ "settings-" (id) }
            aria-selected=(first.to_string()) tabindex=(if first { "0" } else { "-1" }) { (name) }
    }
}

fn settings_panel(id: &str, first: bool, body: Markup) -> Markup {
    html! {
        div role="tabpanel" id={ "settings-" (id) } aria-labelledby={ "settings-tab-" (id) } tabindex="-1"
            hidden[!first] { (body) }
    }
}

/// The project's settings: the library's Sheet from the right, with Tabs.
/// Notes and the repository are for an owner only.
fn settings_sheet(data: &BoardData) -> Markup {
    let owner = data.user.role == Role::Owner;
    let used = |pick: &dyn Fn(&Issue) -> bool| data.issues.iter().filter(|i| pick(i)).count();
    let issues = |count: usize| format!("{count} {}", if count == 1 { "issue" } else { "issues" });
    html! {
        dialog.sheet #board-settings data-side="right" aria-labelledby="settings-title"
            aria-describedby="settings-about" {
            div {
                header {
                    h2 #settings-title { "Project settings" }
                    p #settings-about { (data.project.name) " · " (data.project.key) }
                }
                section {
                    div.tabs #settings-tabs {
                        nav role="tablist" aria-label="Project settings" aria-orientation="horizontal" {
                            (settings_tab("types", "Issue types", true))
                            (settings_tab("labels", "Labels", false))
                            @if owner {
                                (settings_tab("notes", "Notes", false))
                                (settings_tab("repository", "Repository", false))
                            }
                        }
                        (settings_panel("types", true, html! {
                            @if data.types.is_empty() {
                                p.hint { "No issue types yet. Issues need one, such as Task or Bug." }
                            } @else {
                                ul.set-list {
                                    @for kind in &data.types {
                                        li { span { (kind.name) } span.meta { (issues(used(&|i| i.type_id == kind.id))) } }
                                    }
                                }
                            }
                            form.settings-form data-form="new-type" {
                                div.add-row {
                                    label.sr-only for="type-name" { "Name of the new type" }
                                    input.input #type-name name="name" required maxlength="100"
                                        placeholder="New type, such as Task" autocomplete="off";
                                    button.btn data-variant="outline" type="submit" { "Add type" }
                                }
                                p.field-msg role="alert" {}
                            }
                        }))
                        (settings_panel("labels", false, html! {
                            @if data.labels.is_empty() {
                                p.hint { "No labels yet." }
                            } @else {
                                ul.set-list {
                                    @for label in &data.labels {
                                        li {
                                            span { span.dot data-color=(label.color) {} (label.name) }
                                            span.meta { (issues(used(&|i| i.labels.contains(&label.id)))) }
                                        }
                                    }
                                }
                            }
                            form.settings-form data-form="new-label" {
                                div.add-row {
                                    label.swatch title="Colour" {
                                        span.sr-only { "Colour of the new label" }
                                        input #label-color name="color" type="color" value="#808080";
                                    }
                                    label.sr-only for="label-name" { "Name of the new label" }
                                    input.input #label-name name="name" required maxlength="100"
                                        placeholder="New label, such as bug" autocomplete="off";
                                    button.btn data-variant="outline" type="submit" { "Add label" }
                                }
                                p.field-msg role="alert" {}
                            }
                        }))
                        @if owner {
                            (settings_panel("notes", false, pin_notes_form(data)))
                            (settings_panel("repository", false, html! {
                                (repository_form(&data.project))
                                (integration_form(data.integration_allowed))
                                (review_requirement_form(data.review_required))
                                (validation_requirement_form(data.validation_required))
                                (agent_approvals_form(data.agent_approvals_count))
                            }))
                        }
                    }
                }
                button type="button" data-action="close-dialog" aria-label="Close" {
                    (shell::icon(ICON_CLOSE))
                }
            }
        }
    }
}

/// The empty side panel. The script fills it with the content of a card's own
/// page. It stays outside `#board`, which live updates replace as a whole.
fn card_panel() -> Markup {
    html! {
        dialog #card-panel.card-panel.surface-card aria-label="Card" {
            div.panel-head {
                a.btn #card-panel-full data-variant="ghost" data-size="sm" {
                    (shell::icon(ICON_EXTERNAL))
                    "Open full page"
                }
                button.btn data-variant="ghost" data-size="icon-sm" type="button" data-action="close-panel"
                    title="Close" {
                    (shell::icon(ICON_CLOSE))
                    span.sr-only { "Close" }
                }
            }
            div #card-panel-body.panel-body tabindex="-1" {}
        }
    }
}

pub fn board_page(data: &BoardData) -> Markup {
    let mut frame = Frame::new(&data.project.name, "board");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    frame.last_event = Some(data.last_event);
    layout(
        &frame,
        html! {
            section.board-page {
                div.board-head {
                    div.board-title {
                        h1 {
                            span.project-tile data-hue=(project_hue(&data.project.key)) aria-hidden="true" {
                                (data.project.key)
                            }
                            (data.project.name)
                        }
                        p.meta { (board_summary(data)) }
                    }
                    div.board-tools {
                        label.board-status-picker hidden {
                            span { "Status" }
                            select.select #board-status aria-controls="board" {}
                        }
                        div.input-group {
                            span data-align="inline-start" { (shell::icon(ICON_SEARCH)) }
                            input #board-filter type="search" placeholder="Filter cards"
                                aria-label="Filter cards by title or number" autocomplete="off";
                        }
                        (filter_menu(data))
                        button.btn data-variant="outline" data-size="icon" type="button" data-action="open-settings"
                            aria-controls="board-settings" title="Project settings" {
                            (shell::icon(ICON_GEAR))
                            span.sr-only { "Project settings" }
                        }
                    }
                }
                (coordinator_notes_line(data))
                @if data.types.is_empty() {
                    p.notice {
                        "This project has no issue types yet. Add one in Project settings, the gear above the board."
                    }
                }
                (board_fragment(data))
                (card_panel())
                @if !data.types.is_empty() {
                    (new_issue_dialog(data))
                }
                (settings_sheet(data))
            }
        },
    )
}

// ---- initiatives ----

fn health_key(health: Health) -> &'static str {
    match health {
        Health::OnTrack => "on_track",
        Health::AtRisk => "at_risk",
        Health::OffTrack => "off_track",
        Health::None => "none",
    }
}

/// Words, so health never relies on colour alone.
fn health_text(health: Health) -> &'static str {
    match health {
        Health::OnTrack => "On track",
        Health::AtRisk => "At risk",
        Health::OffTrack => "Off track",
        Health::None => "No health signal",
    }
}

fn progress_bar(name: &str, progress: &Progress, health: Health) -> Markup {
    html! {
        div.progress-row {
            progress.progress-bar max=(progress.total.max(1)) value=(progress.done)
                aria-label={ "Progress of " (name) } {
                (progress.percent) "%"
            }
            span.progress-text {
                (progress.done) " of " (progress.total) " done (" (progress.percent) "%)"
            }
            span.chip.chip-health data-health=(health_key(health)) {
                "Health: " (health_text(health))
            }
        }
    }
}

const INITIATIVE_ABOUT: &str = "A sketch of an idea, or a goal that groups issues.";

/// The status as the board draws a column's state, with a shape of its own for paused.
fn status_icon(status: InitiativeStatus) -> Markup {
    let state = match status {
        InitiativeStatus::Proposed | InitiativeStatus::Planned => "backlog",
        InitiativeStatus::Active => "started",
        InitiativeStatus::Paused => "paused",
        InitiativeStatus::Completed => "completed",
        InitiativeStatus::Canceled => "canceled",
    };
    html! {
        svg.state-icon data-state=(state) viewBox="0 0 16 16" aria-hidden="true" focusable="false" {
            circle.ring cx="8" cy="8" r="6" {}
            @match status {
                InitiativeStatus::Proposed | InitiativeStatus::Planned => {}
                InitiativeStatus::Active => { path.fill d="M8 4.5a3.5 3.5 0 0 1 0 7z" {} }
                InitiativeStatus::Paused => { path.bars d="M6.5 5.5v5M9.5 5.5v5" {} }
                InitiativeStatus::Completed => { path.cut d="M5 8.2l2.1 2.1L11 6.2" {} }
                InitiativeStatus::Canceled => { path.cut d="M5.6 5.6l4.8 4.8M10.4 5.6l-4.8 4.8" {} }
            }
        }
    }
}

fn status_word(status: InitiativeStatus) -> Markup {
    html! { span.state { (status_icon(status)) (capitalized(status_name(status))) } }
}

/// The stage a status is called on the pages.
fn status_name(status: InitiativeStatus) -> &'static str {
    match status {
        InitiativeStatus::Proposed => "sketch",
        InitiativeStatus::Active => "in progress",
        InitiativeStatus::Completed => "done",
        other => other.as_str(),
    }
}

/// An idea's own stage, where it says more than the initiative's.
fn idea_stage(idea: Option<&Idea>) -> Markup {
    html! {
        @if let Some(idea) = idea {
            @if !matches!(idea.stage, Stage::InDelivery | Stage::Done | Stage::Dropped) {
                (stage_badge(idea.stage))
            }
            @if idea.planner_attention.is_some() {
                span.badge data-variant="destructive" { "Planner needs attention" }
            }
        }
    }
}

/// Health in words beside a dot, so it never relies on colour alone.
fn health_line(health: Health) -> Markup {
    html! {
        span.health data-health=(health_key(health)) {
            span.dot aria-hidden="true" {}
            (health_text(health))
        }
    }
}

/// A bar the script sizes: the pages allow no inline style.
fn percent_bar(label: &str, percent: i64) -> Markup {
    let percent = percent.clamp(0, 100);
    html! {
        div.progress role="progressbar" aria-label=(label) aria-valuemin="0" aria-valuemax="100"
            aria-valuenow=(percent) data-value=(percent) { span {} }
    }
}

fn initiative_when(initiative: &Initiative) -> Markup {
    html! {
        @if let Some(date) = &initiative.target_date {
            "Target " (date)
        } @else {
            "No target date"
        }
    }
}

/// Whether the reader may change the status or delete: an idea's stage moves on
/// its page only, and a sketch only for an approver.
fn may_change(initiative: &Initiative, is_idea: bool, may_approve: bool) -> bool {
    !is_idea && (may_approve || !initiative.sketch)
}

fn initiative_menu(initiative: &Initiative, key: &str, changeable: bool) -> Markup {
    let id = format!("initiative-menu-{}", initiative.id);
    html! {
        (listing::menu(&id, &initiative.name, html! {
            a role="menuitem" href={ "/p/" (key) "/initiatives/" (initiative.id) } {
                (shell::icon(listing::ICON_EDIT)) "Open and edit"
            }
            @if changeable {
                hr role="separator";
                @for status in STATUSES {
                    @if status != initiative.status {
                        button role="menuitem" type="button" data-action="set-initiative-status"
                            data-initiative-id=(initiative.id) data-status=(status.as_str()) {
                            (status_icon(status)) "Mark " (status_name(status))
                        }
                    }
                }
                hr role="separator";
                button.danger-item role="menuitem" type="button" data-action="delete-initiative-row"
                    data-initiative-id=(initiative.id) data-name=(initiative.name) {
                    (shell::icon(listing::ICON_TRASH)) "Delete"
                }
            }
        }))
    }
}

fn initiative_filter_text(initiative: &Initiative) -> String {
    format!("{} {}", initiative.name, initiative.description).to_lowercase()
}

/// A card that opens the initiative; the name's link covers the whole card.
fn initiative_card(data: &InitiativesData, view: &InitiativeView) -> Markup {
    let key = data.project.key.as_str();
    let initiative = &view.initiative;
    let idea = data.ideas.get(&initiative.id);
    let progress = &view.progress;
    html! {
        article.card.project.initiative data-filter=(initiative_filter_text(initiative))
            data-status=(initiative.status.as_str()) data-health=(health_key(view.health)) {
            header {
                (listing::tile(listing::hue(initiative.id), listing::ICON_FLAG))
                div.project-name {
                    h2 { a href={ "/p/" (key) "/initiatives/" (initiative.id) } { (initiative.name) } }
                    p.meta {
                        (status_word(initiative.status))
                        (idea_stage(idea))
                        span { (initiative_when(initiative)) }
                    }
                }
                (initiative_menu(initiative, key, may_change(initiative, idea.is_some(), data.may_approve)))
            }
            section {
                @if initiative.description.trim().is_empty() {
                    p.blurb.meta { "No description." }
                } @else {
                    p.blurb { (initiative.description) }
                }
            }
            section {
                p.bar-label {
                    span { "Done" }
                    span { (progress.done) " of " (listing::count(usize::try_from(progress.total).unwrap_or(0), "issue", "issues")) }
                }
                (percent_bar(&format!("Progress of {}", initiative.name), progress.percent))
            }
            footer {
                (health_line(view.health))
                span.meta { "Updated " (when_tag(initiative.updated)) }
            }
        }
    }
}

fn initiative_row(data: &InitiativesData, view: &InitiativeView) -> Markup {
    let key = data.project.key.as_str();
    let initiative = &view.initiative;
    let progress = &view.progress;
    html! {
        article.item.project-row data-variant="outline" role="listitem"
            data-filter=(initiative_filter_text(initiative))
            data-status=(initiative.status.as_str()) data-health=(health_key(view.health)) {
            figure { (listing::tile(listing::hue(initiative.id), listing::ICON_FLAG)) }
            section {
                h2 { a href={ "/p/" (key) "/initiatives/" (initiative.id) } { (initiative.name) } }
                p.meta {
                    (status_word(initiative.status))
                    (idea_stage(data.ideas.get(&initiative.id)))
                    span { (initiative_when(initiative)) }
                    (health_line(view.health))
                }
            }
            aside {
                span.meta { (progress.done) " of " (progress.total) }
                (percent_bar(&format!("Progress of {}", initiative.name), progress.percent))
            }
        }
    }
}

fn initiative_list(data: &InitiativesData) -> Markup {
    html! {
        section #initiative-list aria-label="Initiatives" {
            div.project-grid {
                @for view in &data.initiatives { (initiative_card(data, view)) }
                (listing::new_card("new-initiative", "New initiative", INITIATIVE_ABOUT))
            }
            div.item-group.project-rows role="list" {
                @for view in &data.initiatives { (initiative_row(data, view)) }
                (listing::new_row("new-initiative", "New initiative", INITIATIVE_ABOUT))
            }
        }
    }
}

/// The list alone; also what `GET /p/{key}/initiatives/list` returns for live refreshes.
pub fn initiatives_fragment(data: &InitiativesData) -> Markup {
    initiative_list(data)
}

fn initiatives_summary(data: &InitiativesData) -> Option<Markup> {
    let all = &data.initiatives;
    if all.is_empty() {
        return Some(html! { "No initiatives yet." });
    }
    let active = all
        .iter()
        .filter(|v| v.initiative.status == InitiativeStatus::Active)
        .count();
    let risk = all
        .iter()
        .filter(|v| matches!(v.health, Health::AtRisk | Health::OffTrack))
        .count();
    Some(html! {
        (listing::count(all.len(), "initiative", "initiatives"))
        @if active > 0 { " · " (active) " in progress" }
        @if risk > 0 { " · " (risk) " at risk or off track" }
    })
}

fn initiatives_filter_menu() -> Markup {
    let statuses = STATUSES
        .iter()
        .map(|s| ("status", s.as_str().to_string(), status_word(*s)))
        .collect();
    let health = [
        Health::OnTrack,
        Health::AtRisk,
        Health::OffTrack,
        Health::None,
    ]
    .iter()
    .map(|h| ("health", health_key(*h).to_string(), health_line(*h)))
    .collect();
    listing::rules_menu(
        "initiative-filter",
        "Stage",
        &[("Stage", statuses), ("Health", health)],
    )
}

fn new_initiative_dialog() -> Markup {
    // The first is preselected.
    let statuses: Vec<(String, Markup)> = [
        InitiativeStatus::Proposed,
        InitiativeStatus::Planned,
        InitiativeStatus::Active,
        InitiativeStatus::Paused,
    ]
    .iter()
    .map(|s| (s.as_str().to_string(), status_word(*s)))
    .collect();
    listing::dialog(
        "new-initiative",
        false,
        html! {
            form data-form="new-initiative" {
                (listing::dialog_parts("new-initiative", "New initiative",
                    "A title and a few lines are enough for a sketch; it is planned once approved.",
                    html! {
                    section {
                        div.field {
                            label for="initiative-name" { "Title" }
                            input.input #initiative-name name="name" required maxlength="200"
                                placeholder="Offline mode" autocomplete="off";
                        }
                        div.field {
                            label for="initiative-description" { "A few lines " span.meta { "(optional)" } }
                            textarea.textarea #initiative-description name="description" rows="3"
                                placeholder="What and why. Markdown works." {}
                        }
                        div.issue-props {
                            (picker_field("initiative-status", "status", "Stage", &statuses))
                            div.field {
                                label for="initiative-target" { "Target date " span.meta { "(optional)" } }
                                input.input #initiative-target name="target_date" type="date";
                            }
                        }
                        p.field-msg role="alert" {}
                    }
                    footer {
                        (listing::cancel())
                        button.btn data-variant="primary" type="submit" { "Create initiative" }
                    }
                }))
            }
        },
    )
}

pub fn initiatives_page(data: &InitiativesData) -> Markup {
    let mut frame = Frame::new("Initiatives", "initiatives");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    frame.last_event = Some(data.last_event);
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page #list-page data-view="cards" {
                (listing::head("Initiatives", initiatives_summary(data), html! {
                    (listing::filter("Filter initiatives", "Filter initiatives by name"))
                    (initiatives_filter_menu())
                    div.button-group role="group" aria-label="View" {
                        (view_button("cards", "Cards", ICON_GRID, true))
                        (view_button("list", "List", ICON_LIST, false))
                    }
                }))
                (initiative_list(data))
                (listing::none_found("initiative", "Filter by name or description, or clear the status and health ticks."))
                (new_initiative_dialog())
            }
        },
    )
}

/// Progress and the issue list of one initiative; also what
/// `GET /p/{key}/initiatives/{id}/progress` returns for live refreshes.
pub fn initiative_progress_fragment(data: &InitiativeData) -> Markup {
    let key = data.project.key.as_str();
    let view = &data.detail.view;
    let progress = &view.progress;
    let columns: HashMap<i64, &str> = data
        .columns
        .iter()
        .map(|c| (c.id, c.name.as_str()))
        .collect();
    let shown = i64::try_from(data.detail.issues.len()).unwrap_or(i64::MAX);
    html! {
        section.surface-card #initiative-progress aria-labelledby="progress-heading" {
            h2 #progress-heading { "Progress" }
            (progress_bar(&view.initiative.name, progress, view.health))
            p.meta {
                "Completed " (progress.completed)
                ", canceled " (progress.canceled)
                ", in progress " (progress.started)
                ", not started " (progress.open)
                ". Archived issues are not counted."
            }
            h2 #issues-heading { "Issues" }
            @if data.detail.issues.is_empty() {
                (forms::empty_box(html! { "No issues yet. Pick this initiative on an issue's page to add it." }))
            } @else {
                ul.links-list {
                    @for issue in &data.detail.issues {
                        li {
                            a href={ "/p/" (key) "/" (issue.number) } {
                                span.ident { (issue.identifier) }
                                " "
                                (issue.title)
                            }
                            " "
                            span.badge data-variant="secondary" data-state=(issue.state_type.as_str()) {
                                (columns.get(&issue.column_id).copied().unwrap_or("column"))
                            }
                            " "
                            (waiting_chip(data.limit_stops.get(&issue.number)))
                        }
                    }
                }
            }
            @if data.detail.total > shown {
                p.hint { "Showing the first " (shown) " of " (data.detail.total) " issues." }
            }
        }
    }
}

pub fn initiative_page(data: &InitiativeData) -> Markup {
    let initiative = &data.detail.view.initiative;
    let key = data.project.key.as_str();
    let mut frame = Frame::new(&initiative.name, "initiative");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    frame.last_event = Some(data.last_event);
    frame.initiative_id = Some(initiative.id);
    let idea = data.idea.as_ref();
    let changeable = may_change(initiative, idea.is_some(), data.may_approve);
    let open: Vec<_> = data
        .detail
        .requirements
        .iter()
        .filter(|r| r.kind == RequirementKind::Question && r.status == RequirementStatus::Open)
        .collect();
    layout(
        &frame,
        html! {
            article.issue.initiative-page {
                nav.breadcrumb.crumbs aria-label="Breadcrumb" {
                    ol {
                        li { a href={ "/p/" (key) } { (data.project.name) } }
                        li aria-hidden="true" { "\u{a0}/\u{a0}" }
                        li { a href={ "/p/" (key) "/initiatives" } { "Initiatives" } }
                        li aria-hidden="true" { "\u{a0}/\u{a0}" }
                        li { span aria-current="page" { (initiative.name) } }
                    }
                }
                div.issue-head {
                    h1 #initiative-title { (initiative.name) }
                    @if changeable {
                        button.btn.danger data-variant="outline" type="button" data-action="delete-initiative" { "Delete" }
                    }
                }
                p.field-msg #page-msg role="alert" {}
                @if let Some(idea) = idea {
                    (forms::flash(idea.notice, idea.error.as_deref()))
                } @else {
                    (sketch_notice(data))
                }
                div.issue-grid {
                    div.issue-main {
                        @if let Some(idea) = idea {
                            (ideas_view::sections(idea))
                        } @else {
                            div.initiative-details.surface-card {
                                div.field {
                                    label.label for="f-name" { "Name" }
                                    input.input #f-name data-field="name" value=(initiative.name) maxlength="200";
                                    p.field-msg role="alert" {}
                                }
                                div.field {
                                    label.label for="f-description" { "Description" }
                                    textarea.textarea #f-description data-field="description" rows="8" {
                                        "\n" (initiative.description)
                                    }
                                    div.row {
                                        button.btn data-variant="outline" type="button" data-action="save-description" { "Save description" }
                                    }
                                    p.field-msg role="alert" {}
                                }
                            }
                            @if !open.is_empty() {
                                section.surface-card #open-questions aria-labelledby="questions-heading" {
                                    h2 #questions-heading { "Open questions (" (open.len()) ")" }
                                    ul.links-list {
                                        @for question in &open { li.requirement-text { (question.text) } }
                                    }
                                    p.hint { "Mark them answered under Requirements." }
                                }
                            }
                            (requirements_section(data))
                        }
                        (initiative_content::links_section(data))
                        (initiative_progress_fragment(data))
                        (documents_section(&data.detail.documents, key))
                    }
                    aside.issue-side.surface-card aria-label="Fields" {
                        @if changeable {
                            div.field {
                                label.label for="f-status" { "Stage" }
                                select.select #f-status data-field="status" {
                                    @for status in STATUSES {
                                        option value=(status.as_str())
                                            selected[status == initiative.status] {
                                            (status_name(status))
                                        }
                                    }
                                }
                                p.field-msg role="alert" {}
                            }
                        } @else {
                            p { "Stage: " (status_word(initiative.status)) }
                            p.hint {
                                @if idea.is_some() {
                                    "The stage follows planning and the decisions on this page. "
                                    "It cannot be deleted; drop it instead."
                                } @else {
                                    "Only the owner or an approver of this project can change the stage of a sketch or delete it."
                                }
                            }
                        }
                        div.field {
                            label.label for="f-target" { "Target date" }
                            input.input #f-target data-field="target_date" type="date"
                                value=[initiative.target_date.as_deref()];
                            p.field-msg role="alert" {}
                        }
                        p.meta {
                            "Created "
                            (when_tag(initiative.created))
                            "."
                        }
                    }
                }
            }
        },
    )
}

// ---- documents ----

/// The documents linked to an issue or an initiative.
fn documents_section(documents: &[LinkedDocument], key: &str) -> Markup {
    html! {
        section #documents.surface-card.empty-section[documents.is_empty()] aria-labelledby="documents-heading" {
            h2 #documents-heading { "Documents" }
            @if documents.is_empty() {
                p.empty { "No linked documents. Link one from the document's page." }
            } @else {
                ul.links-list {
                    @for doc in documents {
                        li {
                            a href={ "/p/" (key) "/documents/" (doc.id) } { (doc.title) }
                            " "
                            button.btn.danger data-variant="outline" type="button" data-action="remove-doc-link"
                                data-document-id=(doc.id) data-link-id=(doc.link_id) {
                                "Unlink"
                                span.sr-only { " " (doc.title) }
                            }
                        }
                    }
                }
            }
        }
    }
}

const DOCUMENT_ABOUT: &str =
    "Notes, plans and specs, kept with the project and given to agents when linked.";

fn document_menu(data: &DocumentsData, doc: &DocumentSummary) -> Markup {
    let owner = data.user.role == Role::Owner;
    let id = format!("document-menu-{}", doc.id);
    html! {
        (listing::menu(&id, &doc.title, html! {
            button role="menuitem" type="button" data-action="open-dialog" data-dialog="new-document"
                data-fill-parent=(doc.id) {
                (shell::icon(ICON_PLUS)) "New page inside"
            }
            @if owner {
                @if data.pinned == Some(doc.id) {
                    button role="menuitem" type="button" data-action="unpin-notes-row" {
                        (shell::icon(ICON_PIN)) "Unpin from the agents"
                    }
                } @else {
                    button role="menuitem" type="button" data-action="pin-notes-row" data-document-id=(doc.id) {
                        (shell::icon(ICON_PIN)) "Pin for the agents"
                    }
                }
            }
            hr role="separator";
            button role="menuitem" type="button" data-action="archive-document-row" data-document-id=(doc.id)
                data-title=(doc.title) {
                (shell::icon(ICON_ARCHIVE)) "Archive"
            }
        }))
    }
}

fn document_row(data: &DocumentsData, depth: usize, doc: &DocumentSummary) -> Markup {
    let key = data.project.key.as_str();
    let inside = data
        .documents
        .iter()
        .filter(|(_, d)| d.parent == Some(doc.id))
        .count();
    let icon = if inside > 0 {
        listing::ICON_DOCS
    } else {
        listing::ICON_DOC
    };
    html! {
        article.item.doc-row data-variant="outline" data-depth=(depth.min(4))
            data-filter=(doc.title.to_lowercase()) {
            // A page inside another gets a grey tile, so the top level stands out.
            figure { (listing::tile(if depth == 0 { listing::hue(doc.id) } else { 6 }, icon)) }
            section {
                h2 {
                    a href={ "/p/" (key) "/documents/" (doc.id) } { (doc.title) }
                    @if data.pinned == Some(doc.id) {
                        span.badge data-variant="secondary" title="The coordinator reads it before each turn" {
                            (shell::icon(ICON_PIN)) "Pinned for agents"
                        }
                    }
                }
                p.meta {
                    @if inside > 0 {
                        span { (listing::count(inside, "page inside", "pages inside")) }
                    }
                    span { "Revision " (doc.revision) }
                    span { "changed " (when_tag(doc.updated)) }
                }
            }
            aside { (document_menu(data, doc)) }
        }
    }
}

fn document_tree(data: &DocumentsData) -> Markup {
    html! {
        section #doc-tree aria-label="Documents" {
            div.item-group.doc-list role="list" {
                @for (depth, doc) in &data.documents { (document_row(data, *depth, doc)) }
                (listing::new_row("new-document", "New document", DOCUMENT_ABOUT))
            }
        }
    }
}

/// The tree alone; also what `GET /p/{key}/documents/list` returns for live refreshes.
pub fn documents_fragment(data: &DocumentsData) -> Markup {
    document_tree(data)
}

/// Where a document can go: the top level, then the tree. `moving` leaves out
/// that document and the pages inside it, where it cannot be moved.
fn document_places(
    documents: &[(usize, DocumentSummary)],
    moving: Option<i64>,
) -> Vec<(String, Markup)> {
    let mut places: Vec<(String, Markup)> = vec![(
        String::new(),
        html! { (shell::icon(listing::ICON_FOLDERS)) "Top level" },
    )];
    let mut skip_below: Option<usize> = None;
    for (depth, doc) in documents {
        if skip_below.is_some_and(|d| *depth > d) {
            continue;
        }
        skip_below = None;
        if moving == Some(doc.id) {
            skip_below = Some(*depth);
            continue;
        }
        places.push((
            doc.id.to_string(),
            html! {
                (shell::icon(if *depth == 0 { listing::ICON_DOCS } else { listing::ICON_DOC }))
                span { (" \u{b7} ".repeat(*depth)) (doc.title) }
            },
        ));
    }
    places
}

fn new_document_dialog(documents: &[(usize, DocumentSummary)]) -> Markup {
    let places = document_places(documents, None);
    listing::dialog(
        "new-document",
        false,
        html! {
            form data-form="new-document" {
                (listing::dialog_parts("new-document", "New document", "It opens once it is created.", html! {
                    section {
                        div.field {
                            label for="document-title" { "Title" }
                            input.input #document-title name="title" required maxlength="200"
                                placeholder="Design notes" autocomplete="off";
                        }
                        div.issue-props.one {
                            (picker_field("document-parent", "parent", "Inside", &places))
                        }
                        p.field-msg role="alert" {}
                    }
                    footer {
                        (listing::cancel())
                        button.btn data-variant="primary" type="submit" { "Create document" }
                    }
                }))
            }
        },
    )
}

pub fn documents_page(data: &DocumentsData) -> Markup {
    let mut frame = Frame::new("Documents", "documents");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    frame.last_event = Some(data.last_event);
    let count = data.documents.len();
    let summary = Some(html! {
        @if count == 0 {
            "No documents yet."
        } @else {
            (listing::count(count, "document", "documents"))
            @if data.pinned.is_some() { " · 1 pinned for the agents" }
        }
    });
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page #list-page data-parent=[data.parent] {
                (listing::head("Documents", summary, html! {
                    @if count > 0 {
                        (listing::filter("Filter documents", "Filter documents by title"))
                    }
                }))
                (document_tree(data))
                (listing::none_found("document", "Filter by a document's title."))
                (new_document_dialog(&data.documents))
            }
        },
    )
}

/// One line of the side card's lists: a small tile, a name, and an unlink button.
fn doc_side_line(
    hue: usize,
    icon: &str,
    href: &str,
    name: Markup,
    unlink: Option<(i64, &str)>,
) -> Markup {
    html! {
        div.doc-line {
            (listing::tile(hue, icon))
            a.name href=(href) { (name) }
            @if let Some((link_id, label)) = unlink {
                button.btn data-variant="ghost" data-size="icon-sm" type="button" data-action="remove-doc-link"
                    data-link-id=(link_id) title={ "Unlink " (label) } {
                    (shell::icon(ICON_CLOSE))
                    span.sr-only { "Unlink " (label) }
                }
            }
        }
    }
}

fn doc_side(data: &DocumentData) -> Markup {
    let key = data.project.key.as_str();
    let detail = &data.detail;
    let doc = &detail.document;
    let owner = data.user.role == Role::Owner;
    let pinned = data.pinned == Some(doc.id);
    let links = &detail.links;
    let link_count = links.issues.len() + links.initiatives.len();
    let created_by = data.revisions.last().and_then(|r| r.author.as_deref());
    let places = document_places(&data.documents, Some(doc.id));
    let parent = doc.parent.map(|p| p.to_string()).unwrap_or_default();
    html! {
        aside.card.doc-side aria-label="About this document" {
            section {
                dl.doc-facts {
                    dt #doc-parent-label { "Inside" }
                    dd {
                        @if doc.archived {
                            @if let Some(up) = detail.ancestors.last() {
                                a href={ "/p/" (key) "/documents/" (up.id) } { (up.title) }
                            } @else { "Top level" }
                        } @else {
                            (picker_at("doc-parent", "parent", &places, &parent))
                        }
                    }
                    dt { "Created" }
                    dd {
                        (when_tag(doc.created))
                        @if let Some(name) = created_by { " by " (name) }
                    }
                    dt { "Revisions" }
                    dd { (doc.revision) }
                }
                @if owner && !doc.archived {
                    label.label.switch-line.doc-pin {
                        span {
                            "Pinned for the agents"
                            span.hint { "Coordinators start with it" }
                        }
                        input.input #doc-pin type="checkbox" role="switch" checked[pinned];
                    }
                } @else if pinned {
                    p.hint { (shell::icon(ICON_PIN)) " Pinned for the agents" }
                }
            }
            section {
                h2 { "Pages inside" @if !detail.children.is_empty() { span.count { (detail.children.len()) } } }
                @if detail.children.is_empty() {
                    p.none { "No pages inside." }
                } @else {
                    div.doc-lines {
                        @for child in &detail.children {
                            (doc_side_line(6, listing::ICON_DOC, &format!("/p/{key}/documents/{}", child.id),
                                html! { (child.title) }, None))
                        }
                    }
                }
                @if !doc.archived {
                    button.btn.side-add data-variant="ghost" data-size="sm" type="button" data-action="open-dialog"
                        data-dialog="new-document" data-fill-parent=(doc.id) {
                        (shell::icon(ICON_PLUS)) "New page inside"
                    }
                }
            }
            section {
                h2 { "Linked to" @if link_count > 0 { span.count { (link_count) } } }
                @if link_count == 0 {
                    p.none { "Not linked. The agent on a linked card gets this document." }
                } @else {
                    div.doc-lines {
                        @for issue in &links.issues {
                            (doc_side_line(0, ICON_ISSUE, &format!("/p/{key}/{}", issue.number),
                                html! { span.ident { (issue.identifier) } " " (issue.title) },
                                (!doc.archived).then_some((issue.link_id, issue.identifier.as_str()))))
                        }
                        @for initiative in &links.initiatives {
                            (doc_side_line(4, ICON_FLAG, &format!("/p/{key}/initiatives/{}", initiative.id),
                                html! { (initiative.name) },
                                (!doc.archived).then_some((initiative.link_id, initiative.name.as_str()))))
                        }
                    }
                }
                @if !doc.archived {
                    button.btn.side-add data-variant="ghost" data-size="sm" type="button" data-action="open-dialog"
                        data-dialog="doc-link" {
                        (shell::icon(ICON_LINK)) "Link an issue or initiative"
                    }
                }
            }
        }
    }
}

/// The link window: the project's issues and initiatives, already linked ones
/// shown but not choosable.
fn doc_link_dialog(data: &DocumentData) -> Markup {
    let links = &data.detail.links;
    let tabs = [
        ("issue", "Issue", ICON_ISSUE),
        ("initiative", "Initiative", ICON_FLAG),
    ];
    listing::dialog(
        "doc-link",
        false,
        html! {
            form data-form="add-doc-link" {
                (listing::dialog_parts("doc-link", "Link this document",
                    "The agent working on a linked card gets this document.", html! {
                    section {
                        div.tabs #doc-link-tabs {
                            nav role="tablist" aria-orientation="horizontal" {
                                @for (n, (id, label, icon)) in tabs.iter().enumerate() {
                                    button type="button" role="tab" id={ "doc-link-tab-" (id) }
                                        aria-controls={ "doc-link-panel-" (id) } aria-selected=((n == 0).to_string())
                                        tabindex=(if n == 0 { "0" } else { "-1" }) {
                                        (shell::icon(icon)) (label)
                                    }
                                }
                            }
                            div role="tabpanel" #doc-link-panel-issue aria-labelledby="doc-link-tab-issue" {
                                label.input-group {
                                    (shell::icon(ICON_SEARCH))
                                    input.input #doc-link-filter type="search" autocomplete="off"
                                        placeholder="Filter by number or title" aria-label="Filter issues";
                                }
                                div.pick-list role="radiogroup" aria-label="Issues" {
                                    @for issue in &data.issues {
                                        @let linked = links.issues.iter().any(|l| l.number == issue.number);
                                        label data-filter=(format!("{} {}", issue.identifier, issue.title).to_lowercase()) {
                                            input type="radio" name="target" value={ "issue:" (issue.number) } disabled[linked];
                                            span.ident { (issue.identifier) }
                                            span.name { (issue.title) }
                                            @if linked { span.linked { "linked" } }
                                        }
                                    }
                                }
                                p.hint { "Not in the list? Type the issue's number and press Link." }
                            }
                            div role="tabpanel" #doc-link-panel-initiative aria-labelledby="doc-link-tab-initiative" hidden {
                                @if data.initiatives.is_empty() {
                                    p.none { "This project has no initiatives." }
                                } @else {
                                    div.pick-list role="radiogroup" aria-label="Initiatives" {
                                        @for initiative in &data.initiatives {
                                            @let linked = links.initiatives.iter().any(|l| l.id == initiative.id);
                                            label {
                                                input type="radio" name="target" value={ "initiative:" (initiative.id) } disabled[linked];
                                                (shell::icon(ICON_FLAG))
                                                span.name { (initiative.name) }
                                                @if linked { span.linked { "linked" } }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        p.field-msg role="alert" {}
                    }
                    footer {
                        (listing::cancel())
                        button.btn data-variant="primary" type="submit" { "Link" }
                    }
                }))
            }
        },
    )
}

fn doc_history_sheet(data: &DocumentData) -> Markup {
    let key = data.project.key.as_str();
    let doc = &data.detail.document;
    listing::sheet(
        "doc-history",
        &format!("History of \u{201c}{}\u{201d}", doc.title),
        "Every save is a revision. Restoring one makes it a new revision; nothing is lost.",
        false,
        html! {
            section.doc-revisions {
                @for revision in &data.revisions {
                    @let current = revision.number == doc.revision;
                    div.doc-revision data-current[current] {
                        span.num { "#" (revision.number) }
                        div {
                            strong { (revision.title) }
                            p {
                                (revision.author.as_deref().unwrap_or("unknown")) " \u{b7} "
                                (when_tag(revision.created)) " \u{b7} "
                                (listing::count(usize::try_from(revision.chars).unwrap_or(0), "character", "characters"))
                                @if let Some(note) = &revision.note { " \u{b7} " (note) }
                            }
                        }
                        @if current {
                            span.badge data-variant="secondary" { "current" }
                        } @else {
                            span.doc-revision-tools {
                                a.btn data-variant="ghost" data-size="sm"
                                    href={ "/p/" (key) "/documents/" (doc.id) "/history/" (revision.number) } { "View" }
                                @if !doc.archived {
                                    button.btn data-variant="outline" data-size="sm" type="button" data-action="restore-revision"
                                        data-revision=(revision.number) data-base-revision=(doc.revision) {
                                        (shell::icon(listing::ICON_ROTATE)) "Restore"
                                    }
                                }
                            }
                        }
                    }
                }
            }
            footer {
                button.btn data-variant="outline" type="button" data-action="close-dialog" { "Close" }
            }
        },
    )
}

/// A document with pages inside cannot be archived; the window says so instead.
fn doc_archive_dialog(doc: &Document, children: usize) -> Markup {
    let about = if children == 0 {
        "It leaves the list and is no longer pinned for the agents. You can restore it later."
            .to_string()
    } else {
        format!(
            "It has {} inside. Move or archive them first.",
            listing::count(children, "page", "pages")
        )
    };
    html! {
        dialog.dialog.confirm-dialog #doc-archive aria-labelledby="doc-archive-title" aria-describedby="doc-archive-about" {
            div {
                (listing::dialog_parts("doc-archive", &format!("Archive \u{201c}{}\u{201d}?", doc.title), &about, html! {
                    p.field-msg role="alert" {}
                    footer {
                        (listing::cancel())
                        button.btn data-variant="destructive" type="button" data-action="archive-document"
                            disabled[children > 0] { "Archive" }
                    }
                }))
            }
        }
    }
}

fn doc_menu(doc: &Document) -> Markup {
    html! {
        div.dropdown-menu {
            button.btn data-variant="outline" data-size="icon" type="button" #doc-menu-trigger
                aria-haspopup="menu" aria-controls="doc-menu" aria-expanded="false" {
                (shell::icon(ICON_MORE))
                span.sr-only { "More for this document" }
            }
            div #doc-menu-popover data-popover aria-hidden="true" data-align="end" {
                div #doc-menu role="menu" aria-labelledby="doc-menu-trigger" {
                    @if !doc.archived {
                        button role="menuitem" type="button" data-action="open-dialog" data-dialog="new-document"
                            data-fill-parent=(doc.id) {
                            (shell::icon(ICON_PLUS)) "New page inside"
                        }
                    }
                    button role="menuitem" type="button" data-action="copy-page-link" {
                        (shell::icon(ICON_LINK)) "Copy link"
                    }
                    @if !doc.archived {
                        hr role="separator";
                        button.danger-item role="menuitem" type="button" data-action="open-dialog" data-dialog="doc-archive" {
                            (shell::icon(ICON_ARCHIVE)) "Archive"
                        }
                    }
                }
            }
        }
    }
}

/// The editor in place of the text: title, Write and Preview tabs, a toolbar
/// that puts Markdown around the selection.
fn doc_editor(doc: &Document) -> Markup {
    let tools: [(&str, &str, &str); 8] = [
        ("heading", "Heading", ICON_HEADING),
        ("bold", "Bold (Ctrl B)", ICON_BOLD),
        ("italic", "Italic (Ctrl I)", ICON_ITALIC),
        ("bullets", "Bulleted list", ICON_LIST),
        ("numbers", "Numbered list", ICON_NUMBERED),
        ("quote", "Quote", ICON_QUOTE),
        ("code", "Code", ICON_CODE),
        ("link", "Link", ICON_LINK),
    ];
    html! {
        form #doc-editor data-form="save-document" hidden {
            div.alert #doc-conflict data-variant="destructive" role="alert" hidden {
                (shell::icon(listing::ICON_WARN))
                h2 { "Someone saved a newer revision while you were editing" }
                section {
                    p { "Your text is still here and nothing was saved. Copy what you need, then load the latest revision." }
                    button.btn data-variant="outline" data-size="sm" type="button" data-action="reload-page" {
                        (shell::icon(listing::ICON_ROTATE)) "Load the latest revision"
                    }
                }
            }
            div.card.doc-editor {
                input.input.title-input #doc-edit-title name="title" value=(doc.title) required maxlength="200"
                    aria-label="Title" autocomplete="off";
                div.editor-bar {
                    div.tabs #doc-write-tabs {
                        nav role="tablist" aria-label="Document editor" aria-orientation="horizontal" data-variant="line" {
                            button type="button" role="tab" #doc-tab-write aria-controls="doc-write-panel"
                                aria-selected="true" tabindex="0" { "Write" }
                            button type="button" role="tab" #doc-tab-preview aria-controls="doc-preview-panel"
                                aria-selected="false" tabindex="-1" { "Preview" }
                        }
                    }
                    div.format role="toolbar" aria-label="Formatting" aria-controls="doc-edit-body" {
                        @for (n, (mark, label, icon)) in tools.iter().enumerate() {
                            @if n == 3 || n == 6 { span.sep aria-hidden="true" {} }
                            button.btn data-variant="ghost" data-size="icon-sm" type="button" data-md=(mark)
                                title=(label) aria-label=(label) {
                                (shell::icon(icon))
                            }
                        }
                    }
                }
                div role="tabpanel" #doc-write-panel aria-labelledby="doc-tab-write" {
                    textarea.textarea #doc-edit-body name="body" maxlength="200000" aria-label="Text, in Markdown" {
                        "\n" (doc.body)
                    }
                }
                div role="tabpanel" #doc-preview-panel aria-labelledby="doc-tab-preview" hidden {
                    div.markdown.prose #doc-preview aria-label="Preview" {}
                }
                footer {
                    span.hint {
                        "Markdown " span aria-hidden="true" { "\u{b7}" } " "
                        kbd.kbd { "Ctrl S" } " saves " span aria-hidden="true" { "\u{b7}" } " "
                        kbd.kbd { "Esc" } " cancels"
                    }
                    p.field-msg role="alert" {}
                    button.btn data-variant="outline" type="button" data-action="cancel-edit" { "Cancel" }
                    button.btn data-variant="primary" type="submit" { "Save" }
                }
            }
        }
    }
}

/// The whole document, editor included; also what `GET /p/{key}/documents/{id}/content`
/// returns for live refreshes. `data-revision` is the revision a save is based on.
pub fn document_fragment(data: &DocumentData) -> Markup {
    let doc = &data.detail.document;
    let empty = doc.body.trim().is_empty();
    let edited_by = data.revisions.first().and_then(|r| r.author.as_deref());
    let words = doc.body.split_whitespace().count();
    let icon = if doc.parent.is_none() {
        listing::ICON_DOCS
    } else {
        listing::ICON_DOC
    };
    html! {
        div #doc data-revision=(doc.revision) data-archived=(doc.archived) {
            // Inside the refreshed part: a move changes the crumbs.
            (document_crumbs(&data.project, &data.detail))
            @if doc.archived {
                div.alert.doc-archived role="note" {
                    (shell::icon(ICON_ARCHIVE))
                    h2 { "This document is archived" }
                    section {
                        p { "It is hidden from the list and from the agents. Restore it to edit it again." }
                        button.btn data-variant="outline" data-size="sm" type="button" data-action="unarchive-document" {
                            "Restore"
                        }
                    }
                }
            }
            div.doc-head {
                (listing::tile(if doc.parent.is_none() { listing::hue(doc.id) } else { 6 }, icon))
                div.title {
                    h1 {
                        span #doc-title { (doc.title) }
                        @if data.pinned == Some(doc.id) {
                            span.badge data-variant="secondary" { (shell::icon(ICON_PIN)) "Pinned for the agents" }
                        }
                        @if doc.archived { span.badge data-variant="destructive" { "Archived" } }
                    }
                    p.meta {
                        "Revision " (doc.revision) " \u{b7} edited " (when_tag(doc.updated))
                        @if let Some(name) = edited_by { " by " (name) }
                        @if !empty { " \u{b7} " (listing::count(words, "word", "words")) }
                    }
                }
                div.tools {
                    @if !doc.archived {
                        button.btn.doc-edit-button data-variant="primary" type="button" data-action="edit-document" {
                            (shell::icon(ICON_PENCIL)) "Edit"
                        }
                    }
                    button.btn data-variant="outline" type="button" data-action="open-dialog" data-dialog="doc-history" {
                        (shell::icon(listing::ICON_CLOCK)) "History"
                    }
                    (doc_menu(doc))
                }
            }
            p.field-msg #page-msg role="alert" {}
            div.doc-layout {
                div.doc-main {
                    @if empty {
                        div.empty.doc-empty #doc-body {
                            header {
                                figure { (shell::icon(listing::ICON_DOC)) }
                                h2 { "Nothing written yet" }
                                p { "Notes, plans and specs, in Markdown. The agent on a linked card gets it." }
                            }
                            @if !doc.archived {
                                section {
                                    button.btn data-variant="primary" type="button" data-action="edit-document" {
                                        (shell::icon(ICON_PENCIL)) "Start writing"
                                    }
                                }
                            }
                        }
                    } @else {
                        article.markdown.prose #doc-body aria-label="Document" {
                            (markdown::render(&doc.body))
                        }
                    }
                    @if !doc.archived { (doc_editor(doc)) }
                }
                (doc_side(data))
            }
            (doc_history_sheet(data))
            @if !doc.archived {
                (doc_link_dialog(data))
                (new_document_dialog(&data.documents))
                (doc_archive_dialog(doc, data.detail.children.len()))
            }
        }
    }
}

fn document_crumbs(project: &Project, detail: &DocumentDetail) -> Markup {
    let key = project.key.as_str();
    html! {
        nav.breadcrumb.crumbs aria-label="Breadcrumb" {
            ol {
                li { a href={ "/p/" (key) } { (project.name) } }
                li aria-hidden="true" { "\u{a0}/\u{a0}" }
                li { a href={ "/p/" (key) "/documents" } { "Documents" } }
                @for ancestor in &detail.ancestors {
                    li aria-hidden="true" { "\u{a0}/\u{a0}" }
                    li { a href={ "/p/" (key) "/documents/" (ancestor.id) } { (ancestor.title) } }
                }
                li aria-hidden="true" { "\u{a0}/\u{a0}" }
                li { a href={ "/p/" (key) "/documents/" (detail.document.id) } aria-current="page" { (detail.document.title) } }
            }
        }
    }
}

pub fn document_page(data: &DocumentData) -> Markup {
    let doc = &data.detail.document;
    let mut frame = Frame::new(&doc.title, "document");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    frame.last_event = Some(data.last_event);
    frame.document_id = Some(doc.id);
    layout(
        &frame,
        html! {
            section.page.doc-page #doc-page {
                (document_fragment(data))
            }
        },
    )
}

// ---- agents ----

/// The fields of the create and edit forms. `agent` is `None` on the create form.
fn agent_fields(
    id: &str,
    agent: Option<&Agent>,
    projects: &[Project],
    default_context: Option<&str>,
) -> Markup {
    let claude = agent
        .and_then(|a| a.private.as_ref())
        .is_some_and(|p| crate::runner::is_claude(&p.command));
    let private = agent.and_then(|a| a.private.as_ref());
    let args = private.map(|p| p.args.join("\n")).unwrap_or_default();
    let max_concurrent = agent.map_or(1, |a| a.max_concurrent);
    let timeout = agent.map_or(3600, |a| a.timeout_seconds);
    let on_assign = agent.is_none_or(|a| a.on_assign);
    let on_mention = agent.is_none_or(|a| a.on_mention);
    let optional = html! { " " span.meta { "(optional)" } };
    html! {
        (agent_step(id, 0, "About", html! {
            div class=[agent.is_none().then_some("two")] {
                @if agent.is_none() {
                    div.field {
                        label.label for="a-name" { "Name" }
                        input.input.mono #a-name name="name" required maxlength="100" autocomplete="off"
                            placeholder="claude-code";
                    }
                }
                div.field {
                    label.label for="a-role" { "Role" }
                    select.select #a-role name="role" aria-describedby="a-role-hint" {
                        option value="worker" selected[agent.is_none_or(|a| a.role != "coordinator")] {
                            "Worker: does the cards it is given"
                        }
                        option value="coordinator" selected[agent.is_some_and(|a| a.role == "coordinator")] {
                            "Coordinator: starts with the project's notes, handoffs and board state"
                        }
                    }
                }
            }
            p.hint #a-role-hint { "The role grants nothing extra; it only decides what the first message contains." }
            div.field {
                label.label for="a-description" { "Description" (optional) }
                input.input #a-description name="description" maxlength="1000" autocomplete="off"
                    placeholder="What it is for" value=[agent.map(|a| a.description.as_str())];
            }
            div.field {
                label.label for="a-instructions" { "Instructions" (optional) }
                textarea.textarea #a-instructions name="instructions" rows="5" maxlength="20000"
                    data-prompt-field {
                    "\n" (private.map_or("", |p| p.instructions.as_str()))
                }
            }
        }))
        (agent_step(id, 1, "Program", html! {
            div.two {
                div.field {
                    label.label for="a-command" { "Command" }
                    input.input.mono #a-command name="command" required maxlength="500" autocomplete="off"
                        placeholder="claude" value=(private.map_or("claude", |p| p.command.as_str()));
                }
                div.field {
                    label.label for="a-model" { "Model" (optional) }
                    input.input.mono #a-model name="model" maxlength="200" autocomplete="off"
                        value=[private.and_then(|p| p.model.as_deref())];
                }
            }
            div.field {
                label.label for="a-work-dir" { "Working directory" " " span.meta { "(optional, absolute path)" } }
                input.input.mono #a-work-dir name="work_dir" maxlength="1000" autocomplete="off"
                    value=[private.and_then(|p| p.work_dir.as_deref())];
            }
            div.field data-plain hidden[claude] {
                label.label for="a-args" { "Arguments, one per line" }
                textarea.textarea.mono #a-args name="args" rows="3" spellcheck="false" { "\n" (args) }
            }
            (claude_form::fields(agent, default_context))
        }))
        (agent_step(id, 2, "When it starts", html! {
            p.hint { "A run can always be started by hand or by a schedule. Also start one:" }
            label.label.switch-line {
                input.input type="checkbox" role="switch" name="on_assign" checked[on_assign];
                "When an issue is assigned to it"
            }
            label.label.switch-line {
                input.input type="checkbox" role="switch" name="on_mention" checked[on_mention];
                "When it is mentioned in a comment"
            }
        }))
        (agent_step(id, 3, "Limits", html! {
            div.two {
                div.field {
                    label.label for="a-max" { "Runs at once" " " span.meta { "(1-16)" } }
                    input.input #a-max name="max_concurrent" type="number" min="1" max="16" value=(max_concurrent);
                }
                div.field {
                    label.label for="a-timeout" { "Timeout in seconds" " " span.meta { "(60-86400)" } }
                    input.input #a-timeout name="timeout_seconds" type="number" min="60" max="86400"
                        value=(timeout);
                }
                div.field {
                    label.label for="a-max-run" { "Stop a run after, in seconds" (optional) }
                    input.input #a-max-run name="max_run_seconds" type="number" min="1" max="86400"
                        value=[agent.and_then(|a| a.max_run_seconds)];
                }
                div.field {
                    label.label for="a-max-cost" { "Stop a run above, in US dollars" (optional) }
                    input.input #a-max-cost name="max_cost_usd" type="number" min="0.000001" step="any"
                        value=[agent.and_then(|a| a.max_cost_micros).map(|m| format!("{}", m as f64 / 1e6))];
                }
            }
            p.hint {
                "A cost limit needs an agent that reports its running cost; otherwise only the time limits act."
            }
        }))
        (agent_step(id, 4, "Projects", html! {
            p.hint {
                "An agent with no project ticked can access no project at all."
            }
            @if projects.is_empty() {
                (empty_box(html! { "There are no projects yet." }))
            }
            div.chips {
                @for project in projects {
                    label {
                        input type="checkbox" name="project" value=(project.key)
                            checked[agent.is_some_and(|a| a.projects.contains(&project.key))];
                        span.key { (project.key) }
                        (project.name)
                    }
                }
            }
            @if agent.is_none() {
                label.label.switch-line.key-switch {
                    input.input type="checkbox" role="switch" name="create_key" checked;
                    "Create a key for it, shown once after creating"
                }
            }
        }))
    }
}

fn agent_step(id: &str, index: usize, title: &str, body: Markup) -> Markup {
    html! {
        div role="tabpanel" id={ (id) "-step-" (index) } data-step=(index)
            aria-labelledby={ (id) "-tab-" (index) } {
            fieldset.fieldset.agent-section {
                legend { (title) }
                (body)
            }
        }
    }
}

fn starts_when(agent: &Agent) -> &'static str {
    match (agent.on_assign, agent.on_mention) {
        (true, true) => "Starts when assigned or mentioned",
        (true, false) => "Starts when assigned",
        (false, true) => "Starts when mentioned",
        (false, false) => "Starts only by hand or a schedule",
    }
}

/// "2 at once · 60 min · $5".
fn limits_line(agent: &Agent) -> String {
    let t = agent.timeout_seconds;
    let time = if t % 3600 == 0 {
        format!("{} h", t / 3600)
    } else if t % 60 == 0 {
        format!("{} min", t / 60)
    } else {
        format!("{t} s")
    };
    let mut text = format!("{} at once \u{b7} {time}", agent.max_concurrent);
    if let Some(micros) = agent.max_cost_micros {
        text.push_str(&format!(" \u{b7} ${}", micros as f64 / 1e6));
    }
    text
}

/// Runs going, else waiting, else whether the agent is on.
fn activity_state(agent: &Agent, (running, queued): (i64, usize)) -> Markup {
    let (kind, word) = if running > 0 {
        ("run", format!("{running} running"))
    } else if queued > 0 {
        ("wait", format!("{queued} waiting"))
    } else if agent.enabled {
        ("on", "Idle".to_string())
    } else {
        ("off", "Off".to_string())
    };
    super::settings_parts::state(kind, &word)
}

fn agent_menu(owner: bool, agent: &Agent, id: &str) -> Markup {
    listing::menu(
        id,
        &agent.name,
        html! {
            a role="menuitem" href={ "/agents/" (agent.id) } {
                (shell::icon(listing::ICON_EDIT)) @if owner { "Open and edit" } @else { "Open" }
            }
            @if owner {
                button role="menuitem" type="button" data-agent-id=(agent.id)
                    data-action=(if agent.enabled { "disable-agent-row" } else { "enable-agent-row" }) {
                    (shell::icon(listing::ICON_POWER)) (if agent.enabled { "Turn off" } else { "Turn on" })
                }
                hr role="separator";
                button.danger role="menuitem" type="button" data-action="delete-agent-row"
                    data-agent-id=(agent.id) data-name=(agent.name) {
                    (shell::icon(listing::ICON_TRASH)) "Delete"
                }
            }
        },
    )
}

fn agent_filter_words(agent: &Agent) -> String {
    format!(
        "{} {} {}",
        agent.name,
        agent.description,
        agent.projects.join(" ")
    )
    .to_lowercase()
}

/// Most projects named on an agent's row; the rest are a number.
const ROW_PROJECTS: usize = 3;

fn agent_row(owner: bool, agent: &Agent, activity: (i64, usize)) -> Markup {
    let hue = if agent.enabled {
        listing::hue(agent.id)
    } else {
        6
    };
    let role = if agent.role == "coordinator" {
        "Coordinator"
    } else {
        "Worker"
    };
    html! {
        li data-on=(agent.enabled) data-off[!agent.enabled] data-role=(agent.role)
            data-filter=(agent_filter_words(agent)) {
            (listing::tile(hue, listing::ICON_BOT))
            div.val-what {
                a.val-open href={ "/agents/" (agent.id) } { (agent.name) }
                span.val-meta {
                    (role) " \u{b7} "
                    (if agent.description.is_empty() { "no description" } else { agent.description.as_str() })
                }
            }
            span.val-fact.mono.val-wide.set-program {
                @if let Some(p) = &agent.private {
                    (p.command)
                    @if let Some(model) = &p.model { " \u{b7} " (model) }
                }
            }
            div.val-chips.val-wide {
                @if agent.projects.is_empty() {
                    span.val-chip data-bad { (shell::icon(listing::ICON_WARN)) "no projects" }
                }
                @for key in agent.projects.iter().take(ROW_PROJECTS) { span.val-chip.mono { (key) } }
                @if agent.projects.len() > ROW_PROJECTS {
                    span.val-chip title=(agent.projects.join(", ")) { "+" (agent.projects.len() - ROW_PROJECTS) }
                }
            }
            span.val-fact.val-wide title=(starts_when(agent)) { (limits_line(agent)) }
            (activity_state(agent, activity))
            (agent_menu(owner, agent, &format!("agent-menu-{}", agent.id)))
        }
    }
}

fn agents_filter() -> Markup {
    listing::rules_menu(
        "agent-filter",
        "Filter",
        &[
            (
                "State",
                vec![
                    ("on", "true".into(), html! { span.dot data-hue="1" {} "On" }),
                    (
                        "on",
                        "false".into(),
                        html! { span.dot data-hue="6" {} "Off" },
                    ),
                ],
            ),
            (
                "Role",
                vec![
                    (
                        "role",
                        "worker".into(),
                        html! { (shell::icon(listing::ICON_WRENCH)) "Worker" },
                    ),
                    (
                        "role",
                        "coordinator".into(),
                        html! { (shell::icon(listing::ICON_GRAPH)) "Coordinator" },
                    ),
                ],
            ),
        ],
    )
}

/// One step per section of [`agent_fields`].
const AGENT_STEPS: [&str; 5] = ["About", "Program", "Starts", "Limits", "Projects"];

/// A small window that shows one section of the form at a time; the script
/// moves between them. Without the script every section shows at once.
fn agent_window(
    agent: Option<&Agent>,
    projects: &[Project],
    default_context: Option<&str>,
) -> Markup {
    let (id, title, about, save) = if agent.is_some() {
        (
            "edit-agent",
            "Edit agent",
            "Update the settings Aurora uses when it starts this agent.",
            "Save changes",
        )
    } else {
        (
            "new-agent",
            "New agent",
            "A program Aurora starts for a card. Everything here can be changed later on the agent's page.",
            "Create agent",
        )
    };
    html! {
        dialog.dialog.wizard #(id) aria-labelledby={ (id) "-title" }
            aria-describedby={ (id) "-about" } {
            form.agent-form data-form=(id) {
                (listing::dialog_parts(id, title, about, html! {
                    // The wizard validates a step before changing the Basecoat tab.
                    div.tabs data-tabs-initialized="true" {
                        nav role="tablist" aria-orientation="horizontal" aria-label="Steps" {
                            @for (n, name) in AGENT_STEPS.iter().enumerate() {
                                button type="button" role="tab" id={ (id) "-tab-" (n) }
                                    aria-controls={ (id) "-step-" (n) } data-step-tab=(n)
                                    aria-selected=((n == 0).to_string()) {
                                    (name)
                                }
                            }
                        }
                        (agent_fields(id, agent, projects, default_context))
                    }
                    footer {
                        span.meta.step-count aria-live="polite" {}
                        p.field-msg role="alert" {}
                        button.btn data-variant="outline" type="button" data-step-back hidden { "Back" }
                        (listing::cancel())
                        button.btn type="button" data-step-next { "Next" }
                        button.btn type="submit" data-step-last { (save) }
                    }
                }))
            }
        }
    }
}

pub fn agents_page(data: &AgentsData) -> Markup {
    let empty = data.agents.is_empty();
    let new = || super::settings_parts::open_button("new-agent", "New agent");
    let tools = html! {
        @if !empty {
            (listing::filter("Filter agents", "Filter agents by name, description or project"))
            (agents_filter())
            @if data.owner { (new()) }
        }
    };
    super::settings_view::tab(
        "agents",
        &data.user,
        "agents",
        html! {
            div #list-page {
                (super::settings_parts::card("agents-heading", "Agents",
                    (!empty).then_some(data.agents.len()), "Programs Aurora starts for a card", tools, html! {
                    section #agent-list {
                        @if empty {
                            (super::settings_parts::quiet(listing::ICON_BOT, html! {
                                strong { "No agents yet" }
                                @if data.owner {
                                    "An agent is a program, such as Claude Code, that Aurora starts for a card "
                                    "with its own key and projects."
                                } @else { "Only the owner can create agents." }
                            }, html! { @if data.owner { (new()) } }))
                        } @else {
                            ul.val-rows.set-agents {
                                @for (n, agent) in data.agents.iter().enumerate() {
                                    (agent_row(data.owner, agent, data.activity.get(n).copied().unwrap_or((0, 0))))
                                }
                            }
                            (listing::none_found("agent", "Try other words, or clear the filter."))
                        }
                    }
                }))
            }
            @if let Some(report) = &data.housekeeping { (housekeeping_card(report)) }
            @if data.owner {
                (agent_window(None, &data.projects, None))
                (super::keys_view::key_dialog(&super::keys::Fresh {
                    name: String::new(),
                    secret: super::keys_view::KEY_PLACEHOLDER.to_string(),
                    address: super::keys_view::ADDRESS_PLACEHOLDER.to_string(),
                }, false))
            }
        },
    )
}

fn housekeeping_row(hue: usize, icon: &str, name: Markup, command: &str, note: Markup) -> Markup {
    html! {
        li {
            (listing::tile(hue, icon))
            div.val-what {
                span.val-name { (name) }
                @if !command.is_empty() { span.val-command title=(command) { (command) } }
            }
            span.val-fact { (note) }
        }
    }
}

/// What start-up reconciliation leaves for the owner to decide; nothing when
/// it found nothing. Text only: Aurora never removes a working copy, and the
/// commands are for a person to run.
fn housekeeping_card(report: &crate::housekeeping::Report) -> Markup {
    let copies = report.unknown_working_copies.len() + report.kept_working_copies.len();
    let found = copies + report.leftover_processes.len();
    if found == 0 {
        return html! {};
    }
    super::settings_parts::card(
        "housekeeping",
        "Housekeeping",
        Some(found),
        "Left behind by a crash; Aurora never deletes these by itself",
        html! {},
        html! {
            section {
                ul.val-rows.set-notes {
                    @for copy in &report.kept_working_copies {
                        (housekeeping_row(2, listing::ICON_BROOM,
                            html! { "Working copy of run " (copy.run) },
                            copy.branch.as_deref().unwrap_or("no branch"),
                            html! {
                                (copy.state.as_str())
                                @if !copy.folder_exists { ", folder missing" }
                            }))
                    }
                    @for copy in &report.unknown_working_copies {
                        (housekeeping_row(6, listing::ICON_FOLDERS,
                            html! { "A " (copy.kind) " Aurora does not know" }, &copy.name,
                            html! { "look inside before removing it" }))
                    }
                    @for left in &report.leftover_processes {
                        (housekeeping_row(6, listing::ICON_TERMINAL,
                            html! { "Process of run " (left.run) }, "", html! { (left.note) }))
                    }
                }
                @if copies > 0 {
                    details.val-more.set-more {
                        summary { "Remove a working copy by hand" }
                        pre.val-output {
                            "git -C <repository> worktree remove <worktree folder>      # add --force for a dirty one\n"
                            "git -C <repository> branch -D aurora/<KEY>-<n>-run<id>\n"
                            "git -C <repository> worktree prune                          # if the folder was deleted by hand"
                        }
                    }
                }
            }
        },
    )
}

fn source_label(source: TemplateSource) -> &'static str {
    match source {
        TemplateSource::Builtin => "the built-in default",
        TemplateSource::Agent => "the instructions of this agent",
        TemplateSource::Project => "an override for the project",
        TemplateSource::ProjectType => "an override for the project and issue type",
        TemplateSource::Inline => "the text you typed",
    }
}

/// What a click on a variable inserts: the variable, or for a list a loop.
fn variable_snippet(variable: &VariableInfo) -> String {
    match (variable.kind, variable.item) {
        ("list", Some("text")) => {
            format!("{{{{#each {}}}}}{{{{this}}}} {{{{/each}}}}", variable.name)
        }
        ("list", _) => format!("{{{{#each {}}}}}\n\n{{{{/each}}}}", variable.name),
        _ => format!("{{{{{}}}}}", variable.name),
    }
}

/// The "Prompt" section of the agent page. Owner only: the caller does not
/// build it for anyone else, because template text is as private as the
/// agent's instructions.
fn prompt_section(projects: &[Project], prompt: &PromptData) -> Markup {
    html! {
        section.prompt #prompt {
            h2 { "Prompt" }
            p {
                "The first message of a run is written from "
                strong { (source_label(prompt.default_source)) }
                " unless an override below applies."
            }
            p.hint {
                "The most specific text wins: an override for a project and issue type, then "
                "one for the project, then the Instructions field above (when it is not empty), "
                "then the built-in default. Use the variables below to put the issue, the "
                "comments and the trigger into the message."
            }

            h3 { "Overrides" }
            @if prompt.templates.is_empty() {
                (empty_box(html! { "No overrides." }))
            } @else {
                ul.template-list.surface-list {
                    @for template in &prompt.templates {
                        li {
                            span.template-scope {
                                (template.project)
                                @if let Some(name) = &template.issue_type {
                                    ", " (name)
                                } @else {
                                    ", any issue type"
                                }
                            }
                            " "
                            span.meta { (template.body.chars().count()) " characters" }
                            " "
                            button.btn data-variant="outline" type="button" data-action="edit-template"
                                data-project=(template.project)
                                data-type-id=(template.issue_type_id.map(|id| id.to_string()).unwrap_or_default())
                                data-body=(template.body) { "Edit" }
                            button.btn.danger data-variant="outline" type="button" data-action="delete-template"
                                data-template-id=(template.id) { "Delete" }
                        }
                    }
                }
            }
            form.prompt-form data-form="save-template" {
                div.field {
                    label.label for="t-project" { "Project" }
                    select.select #t-project name="project" required {
                        @for project in projects {
                            option value=(project.key) { (project.key) " \u{2013} " (project.name) }
                        }
                    }
                }
                div.field {
                    label.label for="t-type" { "Issue type" }
                    select.select #t-type name="issue_type_id" {
                        option value="" { "Any issue type" }
                        @for (key, types) in &prompt.issue_types {
                            @for kind in types {
                                option value=(kind.id) data-project=(key) { (key) ": " (kind.name) }
                            }
                        }
                    }
                }
                div.field {
                    label.label for="t-body" { "Override text" }
                    textarea.textarea #t-body name="body" rows="10" maxlength="20000" required
                        spellcheck="false" data-prompt-field { "\n" }
                }
                div.row {
                    button.btn data-variant="primary" type="submit" { "Save override" }
                    button.btn data-variant="outline" type="button" data-action="preview-prompt" data-source="#t-body" {
                        "Preview this text"
                    }
                    button.btn data-variant="outline" type="button" data-action="clear-template-form" { "Clear" }
                }
                p.field-msg role="alert" {}
            }

            h3 { "Preview" }
            p.hint {
                "Shows the exact message a run would start with, for one issue. Nothing is "
                "started or saved. The working copy and the run id are empty in a preview."
            }
            div.prompt-preview {
                div.field {
                    label.label for="pv-project" { "Project" }
                    select.select #pv-project {
                        @for project in projects {
                            option value=(project.key) { (project.key) }
                        }
                    }
                }
                div.field {
                    label.label for="pv-number" { "Issue number" }
                    input.input #pv-number type="number" min="1" value="1" inputmode="numeric";
                }
                div.field {
                    label.label for="pv-trigger" { "Started because" }
                    select.select #pv-trigger {
                        option value="manual" { "a person started it" }
                        option value="assigned" { "the issue was assigned" }
                        option value="mentioned" { "the agent was mentioned" }
                        option value="schedule" { "a schedule" }
                    }
                }
                div.row {
                    button.btn data-variant="outline" type="button" data-action="preview-prompt" data-source="stored" {
                        "Preview as saved"
                    }
                    button.btn data-variant="outline" type="button" data-action="preview-prompt" data-source="#a-instructions" {
                        "Preview the Instructions text"
                    }
                }
                p.field-msg #pv-msg role="alert" {}
                p.meta #pv-meta {}
                pre.prompt-text #pv-text hidden {}
            }

            h3 { "Variables" }
            p.hint {
                "Click a variable to insert it at the cursor of the text field you used last. "
                "Write {{#if name}}...{{else}}...{{/if}} for a condition and "
                "{{#each list}}...{{/each}} for a list; a value is never read as template text."
            }
            ul.var-list {
                @for variable in &prompt.variables {
                    li {
                        button.var type="button" data-action="insert-variable"
                            data-text=(variable_snippet(variable)) title=(variable.description) {
                            code { (variable.name) }
                        }
                        " "
                        span.meta { (variable.kind) ": " (variable.description) }
                        @if variable.kind != "list" {
                            " "
                            button.var type="button" data-action="insert-variable"
                                data-text=(format!("{{{{#if {}}}}}\n\n{{{{/if}}}}", variable.name)) {
                                "if"
                            }
                        }
                        @for field in &variable.fields {
                            " "
                            button.var type="button" data-action="insert-variable"
                                data-text=(format!("{{{{this.{}}}}}", field.name))
                                title=(field.description) {
                                code { "this." (field.name) }
                            }
                        }
                    }
                }
            }
        }
    }
}

pub fn agent_page(data: &AgentData, saved: bool) -> Markup {
    let agent = &data.agent;
    super::settings_view::tab_page(
        &agent.name,
        "agent",
        &data.user,
        "agents",
        html! {
            article.list-page data-agent-id=(agent.id) {
                nav.breadcrumb.crumbs aria-label="Breadcrumb" {
                    ol {
                        li { a href="/settings/agents" { "Agents" } }
                        li aria-hidden="true" { "\u{a0}/\u{a0}" }
                        li { span aria-current="page" { (agent.name) } }
                    }
                }
                div.issue-head {
                    h2 #settings-tab-heading { (agent.name) }
                    @if !agent.enabled { span.badge data-variant="outline" { "disabled" } }
                    div.row.head-actions {
                        a.btn data-variant="outline" href={ "/agents/" (agent.id) "/contexts" } {
                            (shell::icon(listing::ICON_BRAIN)) "Legacy contexts"
                        }
                        @if data.owner {
                            button.btn type="button" data-action="open-dialog" data-dialog="edit-agent"
                                aria-controls="edit-agent" {
                                (shell::icon(listing::ICON_EDIT)) "Edit agent"
                            }
                            @if agent.enabled {
                                button.btn data-variant="outline" type="button" data-action="disable-agent" { "Disable" }
                            } @else {
                                button.btn data-variant="outline" type="button" data-action="enable-agent" { "Enable" }
                            }
                            button.btn.danger data-variant="outline" type="button" data-action="delete-agent" { "Delete" }
                        }
                    }
                }
                @if !data.linked_contexts.is_empty() {
                    p.meta {
                        "Project contexts "
                        @for (project, id, name) in &data.linked_contexts {
                            a.badge data-variant="secondary" href={ "/p/" (project) "/settings/contexts#context-" (id) } { (project) " · " (name) }
                            " "
                        }
                    }
                }
                p.field-msg #page-msg role="alert" {}
                (super::forms::flash(saved.then_some("Agent settings saved."), None))
                @if data.owner {
                    (agent_window(Some(agent), &data.projects, data.default_context.as_deref()))
                    @if let Some(prompt) = &data.prompt {
                        (prompt_section(&data.projects, prompt))
                    }
                    (run_now_section(agent))
                    (queue_panel(data))
                    h2 { "Keys" }
                    @if data.keys.is_empty() {
                        (empty_box(html! { "This agent has no keys." }))
                    } @else {
                        ul.key-list.surface-list {
                            @for key in &data.keys {
                                li {
                                    span { (key.name) }
                                    " "
                                    code { (key.prefix) "\u{2026}" }
                                    @if key.revoked.is_some() {
                                        " " span.badge data-variant="destructive" { "revoked" }
                                    } @else {
                                        " "
                                        button.btn.danger data-variant="outline" type="button" data-action="revoke-key"
                                            data-key-id=(key.id) { "Revoke" }
                                    }
                                }
                            }
                        }
                    }
                    div #key-box.key-box hidden role="status" {
                        p { strong { "Copy this key now. It is shown once and cannot be shown again." } }
                        p { code #key-value {} }
                        p.hint { "Add it to Claude Code with:" }
                        p { code #key-command {} }
                        button.btn data-variant="outline" type="button" data-action="copy-key" { "Copy key" }
                    }
                    button.btn data-variant="outline" type="button" data-action="new-key"
                        data-user-id=(agent.user_id) { "Create a new key" }
                } @else {
                    dl.facts {
                        dt { "Description" } dd { (agent.description) }
                        dt { "Runs when" }
                        dd {
                            @if agent.on_assign { "assigned " }
                            @if agent.on_mention { "mentioned" }
                            @if !agent.on_assign && !agent.on_mention { "never" }
                        }
                        dt { "Role" } dd { (agent.role) }
                        dt { "Max concurrent runs" } dd { (agent.max_concurrent) }
                        dt { "Timeout" } dd { (agent.timeout_seconds) " seconds" }
                        dt { "Budget per run" }
                        dd {
                            @match (agent.max_run_seconds, agent.max_cost_micros) {
                                (None, None) => { "no limit" }
                                (seconds, cost) => {
                                    @if let Some(seconds) = seconds { (seconds) " seconds" }
                                    @if seconds.is_some() && cost.is_some() { ", " }
                                    @if let Some(cost) = cost { (cost_text(cost)) }
                                }
                            }
                        }
                        dt { "Allowed projects" }
                        dd {
                            @if agent.projects.is_empty() { "none" } @else { (agent.projects.join(", ")) }
                        }
                    }
                    (queue_panel(data))
                    p.hint { "Only the owner can edit agents." }
                }
            }
        },
    )
}

/// Running against the limits, and the runs waiting for a slot, oldest first.
/// Static: it shows the state when the page was loaded.
fn queue_panel(data: &AgentData) -> Markup {
    let agent = &data.agent;
    html! {
        section.queue-panel.surface-card aria-labelledby="queue-heading" {
            h2 #queue-heading { "Queue" }
            p.queue-summary {
                (data.queue.running) " running of " (agent.max_concurrent)
                " allowed for this agent"
                @if let Some(limit) = data.max_runs {
                    ", overall limit " (limit) " runs at once"
                }
                "."
            }
            @if data.queue.queued.is_empty() {
                (empty_box(html! { "No run is waiting." }))
            } @else {
                ol.run-list {
                    @for entry in &data.queue.queued {
                        li {
                            span.badge data-variant=(run_variant("queued")) data-status="queued" {
                                "Queued (position " (entry.position) ")"
                            }
                            " "
                            a.run-link href={ "/p/" (entry.project) "/runs/" (entry.run_id) } {
                                "Run " (entry.run_id)
                            }
                            " "
                            a href={ "/p/" (entry.project) "/" (entry.issue.rsplit('-').next().unwrap_or("")) } {
                                (entry.issue)
                            }
                            " "
                            span.meta {
                                @if entry.waiting_on == "context" {
                                    (aurora_store::runs::CONTEXT_BUSY)
                                } @else if entry.waiting_on == "area" {
                                    (entry.reason)
                                } @else if entry.waiting_on == "agent" {
                                    "waiting for this agent's limit"
                                } @else {
                                    "waiting for a free slot overall"
                                }
                            }
                            " "
                            (run_time("queued", Some(entry.queued_at)))
                            " "
                            @if entry.waiting_on == "area" {
                                button.btn data-variant="outline" type="button" data-action="override-hold" data-run-id=(entry.run_id) {
                                    "Run anyway"
                                }
                                " "
                            }
                            button.btn data-variant="outline" type="button" data-action="cancel-run" data-run-id=(entry.run_id) {
                                "Cancel"
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Owner only, like the rest of the agent controls; members start runs
/// through the API.
fn run_now_section(agent: &Agent) -> Markup {
    html! {
        section.run-now.surface-card aria-labelledby="run-now-heading" {
            h2 #run-now-heading { "Run on an issue now" }
            @if !agent.enabled {
                p.hint { "The agent is disabled. Enable it to start a run." }
            } @else if agent.projects.is_empty() {
                p.hint { "The agent has no allowed project. Allow one to start a run." }
            } @else {
                form.agent-form data-form="start-run" {
                    div.field {
                        label.label for="rn-project" { "Project" }
                        select.select #rn-project name="project" {
                            @for key in &agent.projects { option value=(key) { (key) } }
                        }
                    }
                    div.field {
                        label.label for="rn-number" { "Issue number" }
                        input.input #rn-number name="number" type="number" min="1"
                            inputmode="numeric" required;
                    }
                    div.field {
                        label.label for="rn-message" { "First message (optional)" }
                        textarea.textarea #rn-message name="message" rows="8" {}
                    }
                    div.field {
                        label.checkbox-label {
                            input type="checkbox" name="fresh";
                            " Start fresh from the base branch"
                        }
                        p.hint {
                            "Without this, a card whose last run was stopped continues from the "
                            "work that run left."
                        }
                    }
                    p.hint {
                        "Preview fills the box with exactly what the agent would get. "
                        "Edit it if you like. Left empty or unchanged, the stored template is used."
                    }
                    div.row {
                        button.btn data-variant="outline" type="button" data-action="preview-run" { "Preview" }
                        button.btn data-variant="primary" type="submit" { "Start run" }
                    }
                    p.field-msg role="alert" {}
                }
            }
        }
    }
}

pub fn history_page(data: &HistoryData) -> Markup {
    let key = data.project.key.as_str();
    let doc = &data.detail.document;
    let title = format!("History of {}", doc.title);
    let mut frame = Frame::new(&title, "history");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    frame.document_id = Some(doc.id);
    layout(
        &frame,
        html! {
            section.page {
                (document_crumbs(&data.project, &data.detail))
                h1 { "History" }
                ol.revisions reversed {
                    @for revision in &data.revisions {
                        li {
                            a href={ "/p/" (key) "/documents/" (doc.id) "/history/" (revision.number) } {
                                "Revision " (revision.number)
                            }
                            " "
                            @if revision.number == doc.revision {
                                span.badge data-variant="secondary" { "current" }
                                " "
                            }
                            span.meta {
                                (revision.title) ", " (revision.chars) " characters, by "
                                (revision.author.as_deref().unwrap_or("unknown")) " "
                                (when_tag(revision.created))
                                @if let Some(note) = &revision.note { " \u{2013} " (note) }
                            }
                        }
                    }
                }
            }
        },
    )
}

pub fn revision_page(data: &RevisionData) -> Markup {
    let key = data.project.key.as_str();
    let doc = &data.detail.document;
    let revision = &data.revision;
    let title = format!("{} revision {}", doc.title, revision.number);
    let mut frame = Frame::new(&title, "revision");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    frame.document_id = Some(doc.id);
    layout(
        &frame,
        html! {
            section.page {
                (document_crumbs(&data.project, &data.detail))
                nav.breadcrumb.crumbs aria-label="History" {
                    ol {
                        li { a href={ "/p/" (key) "/documents/" (doc.id) "#history" } { "History" } }
                        li aria-hidden="true" { "\u{a0}/\u{a0}" }
                        li { span aria-current="page" { "Revision " (revision.number) } }
                    }
                }
                div.issue-head {
                    h1 { (revision.title) }
                    @if revision.number == doc.revision {
                        span.badge data-variant="secondary" { "current" }
                    } @else if !doc.archived {
                        button.btn data-variant="outline" type="button" data-action="restore-revision"
                            data-revision=(revision.number) data-base-revision=(doc.revision) {
                            "Restore this revision"
                        }
                    }
                }
                p.meta {
                    "Revision " (revision.number) " by "
                    (revision.author.as_deref().unwrap_or("unknown")) " "
                    (when_tag(revision.created))
                    @if let Some(note) = &revision.note { " \u{2013} " (note) }
                }
                p.field-msg #page-msg role="alert" {}
                section.markdown aria-label="Document" {
                    (markdown::render(&revision.body))
                }
            }
        },
    )
}

// ---- issue ----

fn json_label(field: &str, value: &Value, lookup: &Lookup<'_>) -> String {
    let none = || "none".to_string();
    match (field, value) {
        (_, Value::Null) => none(),
        ("type_id", v) => v.as_i64().map_or_else(none, |id| lookup.type_name(id)),
        ("assignee_id", v) => v.as_i64().map_or_else(none, |id| lookup.user(id)),
        ("parent", v) => v.as_i64().map_or_else(none, |n| format!("#{n}")),
        ("initiative", v) => v.as_i64().map_or_else(none, |id| lookup.initiative(id)),
        ("labels", Value::Array(ids)) => {
            let names: Vec<String> = ids
                .iter()
                .filter_map(Value::as_i64)
                .map(|id| lookup.label(id))
                .collect();
            if names.is_empty() {
                none()
            } else {
                names.join(", ")
            }
        }
        (_, Value::String(text)) => text.clone(),
        (_, other) => other.to_string(),
    }
}

fn field_name(field: &str) -> &str {
    match field {
        "type_id" => "type",
        "assignee_id" => "assignee",
        other => other,
    }
}

/// A sentence for what happened and one line for each changed field.
fn describe(event: &Event, lookup: &Lookup<'_>) -> (String, Vec<String>) {
    let payload = &event.payload;
    match event.kind.as_str() {
        "issue.created" => ("created the issue".to_string(), Vec::new()),
        "issue.moved" => {
            let column = |side: &str| {
                payload[side]["column_id"]
                    .as_i64()
                    .map_or_else(|| "?".to_string(), |id| lookup.column(id))
            };
            let from = column("from");
            let to = column("to");
            if from == to {
                ("reordered the issue".to_string(), Vec::new())
            } else {
                (format!("moved the issue from {from} to {to}"), Vec::new())
            }
        }
        "link.added" | "link.removed" => {
            let verb = if event.kind == "link.added" {
                "added"
            } else {
                "removed"
            };
            let ident = |side: &str| payload[side]["identifier"].as_str().unwrap_or("?");
            let relation = match payload["kind"].as_str() {
                Some("blocks") => "blocks",
                Some("duplicates") => "duplicates",
                _ => "relates to",
            };
            (
                format!(
                    "{verb} the link {} {relation} {}",
                    ident("from"),
                    ident("to")
                ),
                Vec::new(),
            )
        }
        "comment.created" => {
            let text = if payload["parent"].is_null() {
                "commented"
            } else {
                "replied to a comment"
            };
            (text.to_string(), Vec::new())
        }
        "comment.edited" => ("edited a comment".to_string(), Vec::new()),
        "comment.deleted" => ("deleted a comment".to_string(), Vec::new()),
        "issue.archived" => ("archived the issue".to_string(), Vec::new()),
        "issue.unarchived" => ("restored the issue".to_string(), Vec::new()),
        "issue.updated" => {
            let lines = payload["changes"]
                .as_object()
                .map(|changes| {
                    changes
                        .iter()
                        .map(|(field, change)| {
                            if field == "description" {
                                "description edited".to_string()
                            } else {
                                format!(
                                    "{}: {} \u{2192} {}",
                                    field_name(field),
                                    json_label(field, &change["from"], lookup),
                                    json_label(field, &change["to"], lookup)
                                )
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            ("updated the issue".to_string(), lines)
        }
        "review.decision_recorded" => {
            let what = match payload["decision"].as_str() {
                Some("approve") => "approved",
                Some("request_changes") => "asked for changes to",
                Some("reject") => "rejected",
                _ => "decided on",
            };
            (format!("{what} the change in review"), Vec::new())
        }
        "review.opened" => ("opened a review of the change".to_string(), Vec::new()),
        "review.reviewer_requested" => {
            let who = payload["user_id"]
                .as_i64()
                .map_or_else(|| "someone".to_string(), |id| lookup.user(id));
            (format!("asked {who} to review the change"), Vec::new())
        }
        "gate.overridden" => {
            let gate = payload["gate"].as_str().unwrap_or("a").replace('_', " ");
            let reason = payload["reason"].as_str().unwrap_or_default();
            (
                format!("lifted the {gate} gate"),
                vec![format!("Reason: {reason}")],
            )
        }
        other => (event_words(other), Vec::new()),
    }
}

/// An event without its own sentence above, said in words rather than as
/// its stored name.
fn event_words(kind: &str) -> String {
    let words = match kind {
        "issue.readiness_marked" => "marked the issue ready",
        "issue.readiness_passed" => "found the issue ready",
        "issue.readiness_refused" => "found the issue not ready",
        "issue.readiness_skipped" => "skipped the readiness check",
        "issue.triaged" => "triaged the issue",
        "issue.triage_stuck" => "could not triage the issue",
        "issue.sent_back" => "sent the issue back",
        "issue.ready_for_confirmation" => "asked for the result to be confirmed",
        "issue.confirmation_required" => "asked for a confirmation",
        "issue.confirmed" => "confirmed the result",
        "issue.completion_refused" => "was refused completion",
        "issue.comments_moved" => "moved comments",
        "issue.areas_changed" => "changed the declared areas",
        "issue.removal_requested" => "asked to remove the issue",
        "issue.removal_withdrawn" => "withdrew the removal request",
        "issue.removal_decided" => "decided on the removal",
        "issue.removal_restored" => "restored the issue",
        "document.link_added" => "linked a document",
        "document.link_removed" => "unlinked a document",
        // Any other: its name without the prefix, as words.
        other => {
            let name = other.split_once('.').map_or(other, |(_, rest)| rest);
            return name.replace('_', " ");
        }
    };
    words.to_string()
}

/// The events the activity list shows, newest first. A mention is for the
/// runner and the mentioned user; the comment line says enough.
fn shown_events(events: &[Event]) -> Vec<&Event> {
    events
        .iter()
        .rev()
        .filter(|e| e.kind != "mention.created")
        .collect()
}

fn activity_list(events: &[Event], lookup: &Lookup<'_>) -> Markup {
    let shown = shown_events(events);
    html! {
        section #activity.activity aria-labelledby="activity-heading" data-count=(shown.len()) {
            h2.sr-only #activity-heading { "Activity" }
            @if shown.is_empty() {
                p.empty { "Nothing yet." }
            } @else {
                ol.activity-list {
                    @for event in shown {
                        @let (headline, lines) = describe(event, lookup);
                        li data-kind=(event.kind) {
                            p {
                                strong { (event.actor.map_or_else(|| "someone".to_string(), |id| lookup.user(id))) }
                                " "
                                @if event.actor.is_some_and(|id| lookup.agents.contains(&id)) {
                                    span.badge data-variant="outline" { "agent" }
                                    " "
                                }
                                (headline)
                                " "
                                (when_tag(event.created))
                            }
                            @if !lines.is_empty() {
                                ul.changes {
                                    @for line in &lines { li { (line) } }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn link_group(title: &str, items: &[LinkedIssue], key: &str, lookup: &Lookup<'_>) -> Markup {
    html! {
        @if !items.is_empty() {
            h3 { (title) }
            ul.links-list {
                @for item in items {
                    li {
                        a href={ "/p/" (key) "/" (item.number) } {
                            span.ident { (item.identifier) }
                            " "
                            (item.title)
                        }
                        " "
                        span.badge data-variant="secondary" data-state=(item.state_type.as_str()) { (lookup.column(item.column_id)) }
                        @if item.archived { " " span.badge data-variant="destructive" { "archived" } }
                        " "
                        button.btn.danger data-variant="outline" type="button" data-action="remove-link" data-link-id=(item.link_id) {
                            "Remove"
                            span.sr-only { " link to " (item.identifier) }
                        }
                    }
                }
            }
        }
    }
}

/// The folders of the changed files, at most two levels deep, as areas to
/// offer. A file at the top of the repository stands for itself.
fn suggested_areas(files: &[String]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for file in files {
        let parts: Vec<&str> = file.split('/').collect();
        let area = if parts.len() <= 1 {
            file.clone()
        } else {
            parts[..parts.len().min(3) - 1].join("/")
        };
        if !found.contains(&area) {
            found.push(area);
        }
    }
    found.truncate(10);
    found
}

/// What a person does with a kept working copy. Shown, never run. A run of a
/// worker kept its branch in the worker's own clone, on that machine.
fn merge_hint(
    run: i64,
    branch: &str,
    base: Option<&str>,
    remote: Option<&aurora_store::remote_runs::RemoteCopy>,
    changes_tab: Option<&str>,
) -> Markup {
    let base = base.unwrap_or("<the branch the run started from>");
    // A worker's commits may be on that computer only, so its commands stay.
    if let (None, Some(href)) = (remote, changes_tab) {
        return html! {
            div.merge-hint #merge-hint {
                h3 { "Next step for a person" }
                p.hint {
                    "Run " (run) " kept its work on the branch " code { (branch) }
                    ". Integration is on for this project: review it and integrate it on the "
                    a href=(href) { "Changes tab" } "."
                }
            }
        };
    }
    html! {
        div.merge-hint #merge-hint {
            h3 { "Next step for a person" }
            @if let Some(remote) = remote {
                p.hint #merge-hint-worker {
                    "Run " (run) " ran on the worker " strong { (remote.worker) }
                    " and kept its work there, on the branch " code { (branch) }
                    @if let Some(folder) = &remote.folder {
                        " in the folder " code.path { (folder) }
                    }
                    " on that computer. Aurora does not push or merge it. To bring it into "
                    code { (base) } ", run these on that computer, in your own copy of the repository:"
                }
            } @else {
                p.hint {
                    "Run " (run) " kept its work on the branch " code { (branch) }
                    ". Aurora does not merge it. To bring it into " code { (base) } ", run these in the repository yourself:"
                }
            }
            pre {
                @if let Some(folder) = remote.and_then(|r| r.folder.as_deref()) {
                    "git fetch \"" (folder) "\" " (branch) ":" (branch) "\n"
                }
                "git switch " (base) "\n"
                "git merge --no-ff " (branch)
            }
        }
    }
}

/// The code the issue says it touches, and whether the latest run that kept
/// changes stayed inside it. Shown as text so the result never depends on colour.
fn areas_section(
    check: &aurora_store::areas::IssueAreaCheck,
    remote: Option<&aurora_store::remote_runs::RemoteCopy>,
    changes_tab: Option<&str>,
) -> Markup {
    use aurora_store::areas::CheckState;
    // With nothing declared and no run to report on, only the form is left.
    let empty = check.effective.is_empty() && check.run_id.is_none();
    let form = areas_form(&check.areas);
    html! {
        section #areas.empty-section[empty] aria-labelledby="areas-heading" {
            h2 #areas-heading { "Areas" }
            @match check.state {
                CheckState::Mismatch => {
                    p.blocked-note #areas-mismatch role="status" {
                        strong { "Mismatch." }
                        " Run " (check.run_id.unwrap_or_default())
                        " changed " (check.outside.len()) " file(s) outside the declared areas:"
                    }
                    ul.areas-outside {
                        @for file in check.outside.iter().take(20) { li { code { (file) } } }
                    }
                    @if check.outside.len() > 20 {
                        p.hint { "and " (check.outside.len() - 20) " more." }
                    }
                }
                CheckState::Match => {
                    p.meta #areas-match {
                        "Run " (check.run_id.unwrap_or_default()) " stayed inside the declared areas ("
                        (check.changed_files.len()) " file(s))."
                    }
                }
                CheckState::Unchecked => {
                    @if check.effective.is_empty() && check.run_id.is_some() {
                        p.blocked-note #areas-suggest role="status" {
                            "No areas are declared, so nothing is held back for this task. Run "
                            (check.run_id.unwrap_or_default()) " changed these files; declare the folders they are in:"
                        }
                        ul.areas-outside {
                            @for folder in suggested_areas(&check.changed_files) { li { code { (folder) } } }
                        }
                    } @else if check.run_id.is_some() {
                        p.meta { "The changed files cannot be checked against these areas." }
                    }
                }
            }
            @if let (Some(run), Some(branch)) = (check.run_id, &check.branch) {
                (merge_hint(run, branch, check.base_ref.as_deref(), remote, changes_tab))
            }
            @if !check.context_paths.is_empty() {
                p.meta #areas-context {
                    "From the context: " (check.context_paths.join(", ")) ". Add more for this task below."
                }
            }
            @if empty {
                (folded("Declare areas", None, form))
            } @else {
                (form)
            }
        }
    }
}

/// Whether a blocker still counts, as for [`Issue::blocked`].
fn holds_up(blocker: &LinkedIssue) -> bool {
    !blocker.archived
        && !matches!(
            blocker.state_type,
            StateType::Completed | StateType::Canceled
        )
}

fn links_section(links: &IssueLinks, blocked: bool, key: &str, lookup: &Lookup<'_>) -> Markup {
    let none = *links == IssueLinks::default();
    html! {
        section #links.empty-section[none && !blocked] aria-labelledby="links-heading" {
            h2 #links-heading { "Links" }
            @if blocked {
                p.blocked-note {
                    strong { "Blocked" } " until its blockers are done. Waiting on "
                    (links.blocked_by.iter().filter(|b| holds_up(b))
                        .map(|b| b.identifier.as_str()).collect::<Vec<_>>().join(", "))
                    "; it can be started again after that."
                }
            } @else if !links.blocked_by.is_empty() {
                p.meta #unblocked-note { "Nothing blocks this any more; it can be started." }
            }
            @if none {
                p.empty { "No links." }
            }
            (link_group("Blocks", &links.blocks, key, lookup))
            (link_group("Blocked by", &links.blocked_by, key, lookup))
            (link_group("Related", &links.related, key, lookup))
            (link_group("Duplicate of", &links.duplicates, key, lookup))
            (link_group("Duplicated by", &links.duplicated_by, key, lookup))
            (add_link_form())
            p.field-msg #links-msg role="alert" {}
        }
    }
}

/// A folded form behind a quiet button: the button is the `summary`, so the
/// form opens without the script.
fn folded(label: &str, id: Option<&str>, form: Markup) -> Markup {
    html! {
        details.collapsed id=[id] {
            summary.btn data-variant="ghost" data-size="sm" {
                (shell::icon(ICON_PLUS))
                (label)
            }
            (form)
        }
    }
}

fn add_link_form() -> Markup {
    folded(
        "Add a link",
        None,
        html! {
            form.inline-form.surface-list data-form="add-link" {
                div.field {
                    label for="link-kind" { "Link type" }
                    select.select #link-kind name="kind" {
                        option value="blocks" { "Blocks" }
                        option value="blocked_by" { "Is blocked by" }
                        option value="relates" { "Relates to" }
                    }
                }
                div.field {
                    label for="link-to" { "Issue number" }
                    input.input #link-to name="to" type="number" min="1" inputmode="numeric" required;
                }
                button.btn data-variant="outline" type="submit" { "Add link" }
                p.field-msg role="alert" {}
            }
        },
    )
}

fn areas_form(areas: &[String]) -> Markup {
    html! {
        p.hint {
            "The folders and files this task touches, or a context's name (such as @store). "
            "Runs that touch the same code do not start at the same time."
        }
        label for="f-areas" { "One area per line" }
        textarea.textarea #f-areas rows="3" { "\n" (areas.join("\n")) }
        div.row {
            button.btn data-variant="outline" type="button" data-action="save-areas" { "Save areas" }
        }
        p.field-msg #areas-msg role="alert" {}
    }
}

/// True when the card has no parent, children, links, requirements, areas or
/// documents: then they are said in one line instead of five empty sections.
fn nothing_related(data: &IssueData) -> bool {
    let issue = &data.detail.issue;
    issue.parent.is_none()
        && !issue.blocked
        && data.detail.children.is_empty()
        && data.detail.links == IssueLinks::default()
        && data.detail.serves.is_empty()
        && data.areas.effective.is_empty()
        && data.areas.run_id.is_none()
        && data.detail.documents.is_empty()
}

/// Everything the card is tied to. With nothing at all, one quiet line and
/// the two forms that start something; otherwise each part in its own section.
fn relations(data: &IssueData, key: &str, lookup: &Lookup<'_>) -> Markup {
    let issue = &data.detail.issue;
    if nothing_related(data) {
        return html! {
            section.related.relations #relations aria-labelledby="relations-heading" {
                div.section-head {
                    h2 #relations-heading { "Related" }
                    (add_link_form())
                    // `#areas` is where the Touches line in the properties points.
                    (folded("Declare areas", Some("areas"), areas_form(&data.areas.areas)))
                }
                p.empty {
                    "No parent or child issues, links, areas or documents. "
                    "Link a document from the document's page."
                }
            }
        };
    }
    html! {
        section.related.empty-section[issue.parent.is_none() && data.detail.children.is_empty()]
            aria-labelledby="family-heading" {
            h2 #family-heading { "Parent and children" }
            @if let (Some(parent), Some(title)) = (issue.parent, &data.parent_title) {
                p {
                    "Parent: "
                    a href={ "/p/" (key) "/" (parent) } {
                        (key) "-" (parent) " " (title)
                    }
                }
            }
            @if data.detail.children.is_empty() {
                p.empty { "No child issues." }
            } @else {
                ul.children {
                    @for child in &data.detail.children {
                        li {
                            a href={ "/p/" (key) "/" (child.number) } {
                                (key) "-" (child.number) " " (child.title)
                            }
                            " "
                            span.badge data-variant="secondary" { (lookup.column(child.column_id)) }
                            @if child.archived { " " span.badge data-variant="destructive" { "archived" } }
                        }
                    }
                }
            }
        }
        (links_section(&data.detail.links, issue.blocked, key, lookup))
        (served_section(&data.detail.serves, key))
        @let changes_tab = data
            .integrates_here
            .then(|| format!("/p/{key}/{}/changes", issue.number));
        (areas_section(&data.areas, data.areas_copy.as_ref(), changes_tab.as_deref()))
        (documents_section(&data.detail.documents, key))
    }
}

/// The body split at the mentions it resolved to: `(is_mention, text)`.
pub(super) fn body_pieces(comment: &Comment) -> Vec<(bool, &str)> {
    let names: Vec<&str> = comment.mentions.iter().map(|m| m.name.as_str()).collect();
    let mut pieces = Vec::new();
    let mut at = 0;
    for range in mention_ranges(&comment.body, &names) {
        if range.start > at {
            pieces.push((false, &comment.body[at..range.start]));
        }
        pieces.push((true, &comment.body[range.start..range.end]));
        at = range.end;
    }
    if at < comment.body.len() {
        pieces.push((false, &comment.body[at..]));
    }
    pieces
}

fn comment_form(
    kind: &'static str,
    label: &str,
    initial: &str,
    parent: Option<i64>,
    comment: Option<i64>,
    submit: &str,
) -> Markup {
    let id = match (comment, parent) {
        (Some(id), _) => format!("edit-{id}"),
        (None, Some(id)) => format!("reply-{id}"),
        (None, None) => "new-comment".to_string(),
    };
    let class = match kind {
        "edit-comment" => "comment-edit",
        "add-reply" => "reply-form",
        _ => "comment-form",
    };
    let new = kind == "add-comment";
    html! {
        form class=(class) data-form=(kind) data-parent-id=[parent] data-comment-id=[comment]
            hidden[!new] {
            div.field {
                // The new-comment box says what it is by its placeholder; the
                // label stays for screen readers.
                label.sr-only[new] for=(id) { (label) }
                textarea.textarea id=(id) name="body" rows=(if new { "3" } else { "4" }) required
                    maxlength="20000" data-mention placeholder=[new.then_some("Add a comment…")] {
                    "\n" (initial)
                }
            }
            div.row {
                button.btn data-variant="primary" type="submit" { (submit) }
                @if kind != "add-comment" {
                    button.btn data-variant="outline" type="button" data-action="hide-comment-form" { "Cancel" }
                }
            }
            p.field-msg role="alert" {}
        }
    }
}

fn comment_item(comment: &Comment, viewer: &User) -> Markup {
    let may_change = comment.author.id == viewer.id || viewer.role == Role::Owner;
    let top_level = comment.parent.is_none();
    let deleted = comment.deleted.is_some();
    let agent = comment.author.kind != "human";
    html! {
        li.comment.reply[!top_level] id={ "comment-" (comment.id) } data-comment-id=(comment.id) {
            div.comment-head {
                span.avatar.avatar-agent[agent] aria-hidden="true" {
                    (avatar_face(agent, &comment.author.name))
                }
                strong { (comment.author.name) }
                @if agent { span.badge data-variant="outline" { "agent" } }
                (when_tag(comment.created))
                @if let (Some(edited), false) = (comment.edited, deleted) {
                    span.comment-edited title=(utc_text(edited)) { "edited" }
                }
            }
            @if deleted {
                p.comment-deleted { "This comment was deleted." }
            } @else {
                p.comment-text {
                    @for (is_mention, piece) in body_pieces(comment) {
                        @if is_mention { span.mention { (piece) } } @else { (piece) }
                    }
                }
                div.comment-actions {
                    @if top_level {
                        button.btn data-variant="ghost" data-size="xs" type="button" data-action="show-reply" {
                            "Reply"
                            span.sr-only { " to " (comment.author.name) }
                        }
                    }
                    @if may_change {
                        button.btn data-variant="ghost" data-size="xs" type="button" data-action="show-edit" {
                            "Edit"
                            span.sr-only { " comment by " (comment.author.name) }
                        }
                        button.btn.danger data-variant="ghost" data-size="xs" type="button" data-action="delete-comment" {
                            "Delete"
                            span.sr-only { " comment by " (comment.author.name) }
                        }
                    }
                }
                @if may_change {
                    (comment_form("edit-comment", "Edit your comment", &comment.body, None, Some(comment.id), "Save"))
                }
            }
            @if top_level {
                @if !comment.replies.is_empty() {
                    ol.reply-list {
                        @for reply in &comment.replies { (comment_item(reply, viewer)) }
                    }
                }
                @if !deleted {
                    (comment_form("add-reply", "Reply", "", Some(comment.id), None, "Reply"))
                }
            }
        }
    }
}

fn comments_list(comments: &[Comment], viewer: &User) -> Markup {
    html! {
        section #comments.comments aria-labelledby="comments-heading"
            data-count=(comment_count(comments)) {
            // The tab above names the section; the heading stays for screen readers.
            h2.sr-only #comments-heading { "Comments" }
            @if comments.is_empty() {
                p.empty { "No comments yet." }
            } @else {
                ol.comment-list {
                    @for comment in comments { (comment_item(comment, viewer)) }
                }
            }
            (comment_form("add-comment", "Add a comment", "", None, None, "Comment"))
        }
    }
}

fn comment_count(comments: &[Comment]) -> usize {
    comments.iter().map(|c| 1 + c.replies.len()).sum()
}

/// Comments and activity as two tabs of the library, comments first. The
/// sections inside keep their ids, so the refreshed fragments replace them
/// without touching which tab is open; the script copies a refreshed
/// section's count into its tab.
fn conversation(data: &IssueData, lookup: &Lookup<'_>) -> Markup {
    let tab = |id: &str, name: &str, count: usize, open: bool| {
        html! {
            button type="button" role="tab" id={ "tab-" (id) } aria-controls={ "panel-" (id) }
                aria-selected=(open.to_string()) tabindex=(if open { "0" } else { "-1" }) {
                (name)
                span.tab-count data-count-of=(id) { (count) }
            }
        }
    };
    html! {
        div.tabs.conversation #conversation {
            nav role="tablist" aria-orientation="horizontal" data-variant="line" aria-label="Comments and activity" {
                (tab("comments", "Comments", comment_count(&data.comments), true))
                (tab("activity", "Activity", shown_events(&data.activity).len(), false))
            }
            div role="tabpanel" #panel-comments aria-labelledby="tab-comments" tabindex="-1" {
                (comments_list(&data.comments, &data.user))
            }
            div role="tabpanel" #panel-activity aria-labelledby="tab-activity" tabindex="-1" hidden {
                (activity_list(&data.activity, lookup))
            }
        }
    }
}

pub fn comments_fragment(data: &CommentsData) -> Markup {
    comments_list(&data.comments, &data.viewer)
}

pub fn activity_fragment(data: &ActivityData) -> Markup {
    let lookup = Lookup::new(
        &data.columns,
        &data.types,
        &data.labels,
        &data.users,
        &data.initiatives,
    );
    activity_list(&data.activity, &lookup)
}

// ---- runs ----

/// The badge variant for a run's status or outcome word: what is going on is
/// the primary colour, a failure is red, a run that is waiting or was
/// stopped is outlined. The word itself always says which.
pub(super) fn run_variant(word: &str) -> &'static str {
    match word {
        "running" | "starting" => "primary",
        "failed" | "interrupted" => "destructive",
        "queued" | "canceled" | "stopped_by_budget" | "needs_person" | "limit_reached" => "outline",
        _ => "secondary",
    }
}

/// The mark before a run's name: how it ended, or that it is still going.
/// Decoration only; the badge beside it says the same in words.
fn run_mark(run: &Run) -> Markup {
    if run.status.is_active() && run.status != RunStatus::Queued {
        return html! { span.run-mark.work-spin aria-hidden="true" {} };
    }
    let word = run.outcome.map_or(run.status.as_str(), |o| o.as_str());
    let (tone, path) = match (run.status, run_variant(word)) {
        (RunStatus::Queued, _) => ("waiting", ICON_RUN_WAITING),
        (_, "destructive") => ("bad", ICON_RUN_FAILED),
        (_, "outline") => ("stopped", ICON_RUN_STOPPED),
        _ => ("good", ICON_RUN_OK),
    };
    html! {
        span.run-mark data-tone=(tone) { (shell::icon(path)) }
    }
}

fn run_chip(run: &Run) -> Markup {
    html! {
        span.badge data-variant=(run_variant(run.status.as_str())) data-status=(run.status.as_str()) {
            @if let (RunStatus::Queued, Some(position)) = (run.status, run.queue_position) {
                "Queued (position " (position) ")"
            } @else {
                (run.status.as_str())
            }
        }
    }
}

/// A run that ended well but left work outside a commit.
fn left_uncommitted(run: &Run) -> bool {
    run.outcome_detail
        .as_ref()
        .is_some_and(|d| d["uncommitted"] == true)
}

/// How a finished run ended, in words.
fn outcome_chip(run: &Run) -> Markup {
    html! {
        @if let Some(outcome) = run.outcome {
            span.badge data-variant=(run_variant(outcome.as_str()))
                data-outcome=(outcome.as_str()) { (outcome.label()) }
            @if left_uncommitted(run) {
                " "
                span.badge data-variant="outline" data-outcome="uncommitted" {
                    "Finished with uncommitted changes"
                }
            }
        }
    }
}

/// What a finished run left behind.
fn outcome_evidence(run: &Run) -> Markup {
    let Some(outcome) = run.outcome else {
        return html! {};
    };
    let none = serde_json::Value::Null;
    let detail = run.outcome_detail.as_ref().unwrap_or(&none);
    let repo = &detail["repo"];
    let after = &repo["after"];
    let sha = |value: &serde_json::Value| value.as_str().map(|s| short_sha(s).to_string());
    let paths = after["uncommitted"].as_array();
    let count = after["uncommitted_count"].as_i64().unwrap_or(0);
    html! {
        section #run-outcome.run-outcome.surface-card aria-labelledby="run-outcome-h" {
            h2 #run-outcome-h { "Outcome" }
            p { (outcome_chip(run)) " " (run.outcome_reason.as_deref().unwrap_or_default()) }
            @if let Some(question) = detail["question"].as_str() {
                p.outcome-question { "The agent asks: " strong { (question) } }
            }
            @if let Some(refused) = detail["refused"].as_array() {
                h3 { "Refused actions" }
                ul.areas-outside {
                    @for action in refused {
                        li {
                            code { (action["tool"].as_str().unwrap_or_default()) }
                            " " (action["target"].as_str().unwrap_or_default())
                        }
                    }
                }
            }
            @if outcome == RunOutcome::NeedsPerson {
                p.hint { "Next step: answer on the card and start the run again." }
            }
            @if outcome == RunOutcome::LimitReached {
                p.hint {
                    "Next step: start the run again after the limit resets"
                    @if let Some(reset) = run.limit_reset_at { " " (run_time("", Some(reset))) }
                    "."
                }
            }
            @if repo.is_object() {
                h3 { "Repository" }
                dl.facts {
                    dt { "Before" }
                    dd {
                        code { (sha(&repo["before"]["head"]).unwrap_or_default()) }
                        @if let Some(branch) = repo["before"]["branch"].as_str() { " on " code { (branch) } }
                    }
                    dt { "After" }
                    dd {
                        code { (sha(&after["head"]).unwrap_or_default()) }
                        @if after["head_moved"] == true { " (the head moved)" }
                        @else { " (the head did not move)" }
                    }
                    @if let Some(commit) = sha(&after["last_commit"]) {
                        dt { "Commits made" }
                        dd {
                            (after["commit_count"].as_i64().unwrap_or(0)) ", the last "
                            code { (commit) }
                            @if let Some(subject) = after["last_subject"].as_str() { " " (subject) }
                        }
                    }
                    dt { "Not committed" }
                    dd {
                        @if count == 0 { "nothing" }
                        @else {
                            (count) " changed paths, "
                            (after["untracked_count"].as_i64().unwrap_or(0)) " of them untracked"
                        }
                    }
                }
                @if let Some(paths) = paths.filter(|p| !p.is_empty()) {
                    ul.areas-outside {
                        @for path in paths { li { code { (path.as_str().unwrap_or_default()) } } }
                    }
                    @if after["uncommitted_cut"] == true { p.hint { "The list was cut." } }
                }
            }
        }
    }
}

/// What became of the run's working copy, in words (never colour alone).
fn worktree_text(run: &Run) -> &'static str {
    match run.worktree_state {
        WorktreeState::None => "no working copy of its own",
        WorktreeState::Created if run.status.is_active() => "worktree in use",
        WorktreeState::Created => "worktree not settled yet",
        WorktreeState::Removed => "worktree removed \u{2014} no changes",
        WorktreeState::Kept if run.has_changes => "worktree kept \u{2014} has changes",
        WorktreeState::Kept => "worktree kept \u{2014} not inspected",
    }
}

fn short_sha(sha: &str) -> &str {
    sha.get(..8).unwrap_or(sha)
}

/// A kept copy with nothing changed in it is the one worth a second look.
fn worktree_variant(run: &Run) -> &'static str {
    if run.worktree_state == WorktreeState::Kept && !run.has_changes {
        "destructive"
    } else {
        "secondary"
    }
}

fn worktree_chip(run: &Run) -> Markup {
    html! {
        @if run.worktree_state != WorktreeState::None {
            span.badge data-variant=(worktree_variant(run)) data-state=(run.worktree_state.as_str())
                data-changes=(run.has_changes) {
                (worktree_text(run))
            }
        }
    }
}

fn run_time(label: &str, at: Option<i64>) -> Markup {
    html! {
        @if let Some(at) = at {
            span.meta {
                (label) " "
                (when_tag(at))
            }
        }
    }
}

/// `45 s`, `3 min 05 s`, `2 h 03 min`.
pub(super) fn duration_text(ms: i64) -> String {
    let secs = (ms.max(0) + 500) / 1000;
    match secs {
        0..=59 => format!("{secs} s"),
        60..=3599 => format!("{} min {:02} s", secs / 60, secs % 60),
        _ => format!("{} h {:02} min", secs / 3600, secs % 3600 / 60),
    }
}

/// US dollars from millionths, to four places.
pub(super) fn cost_text(micros: i64) -> String {
    let tenths_of_cent = (micros.max(0) + 50) / 100;
    format!(
        "${}.{:04}",
        tenths_of_cent / 10_000,
        tenths_of_cent % 10_000
    )
}

/// `12,345` with thousands separators.
pub(super) fn count_text(n: i64) -> String {
    let digits = n.max(0).to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

pub(super) fn tokens_text(input: Option<i64>, output: Option<i64>) -> Option<String> {
    match (input, output) {
        (None, None) => None,
        (input, output) => Some(format!(
            "{} in / {} out tokens",
            input.map_or("?".to_string(), count_text),
            output.map_or("?".to_string(), count_text)
        )),
    }
}

fn usage_total(usage: &UsageTotals) -> Markup {
    let tokens = (usage.runs_with_tokens > 0).then(|| {
        format!(
            "{} in / {} out tokens",
            count_text(usage.input_tokens),
            count_text(usage.output_tokens)
        )
    });
    // Beside the heading, so it reads as the section's summary.
    html! {
        span.meta.usage-total {
            span.sr-only { "Total for this issue: " }
            (usage.runs) @if usage.runs == 1 { " run" } @else { " runs" }
            " · " (duration_text(usage.duration_ms)) " · "
            @if let Some(tokens) = &tokens { (tokens) " · " } @else { "tokens not reported · " }
            @if usage.runs_with_cost > 0 {
                "cost " (cost_text(usage.cost_micros))
                @if usage.runs_with_cost < usage.runs {
                    " (" (usage.runs_with_cost) " of " (usage.runs) " runs reported a cost)"
                }
            } @else {
                "cost not reported"
            }
        }
    }
}

/// What a run took and left, as a line of facts separated by dots. Usage an
/// agent did not report says so instead of showing 0.
fn run_facts(run: &Run) -> Markup {
    let tokens = tokens_text(run.input_tokens, run.output_tokens);
    let mut facts: Vec<Markup> = Vec::new();
    if let Some(duration) = run.duration_ms.filter(|_| run.finished.is_some()) {
        facts.push(html! { "took " (duration_text(duration)) });
        facts.push(html! { @if let Some(t) = &tokens { (t) } @else { "tokens not reported" } });
        facts.push(html! {
            @if let Some(cost) = run.cost_micros { "cost " (cost_text(cost)) } @else { "cost not reported" }
        });
    }
    if let Some(code) = run.exit_code {
        facts.push(html! { "exit " (code) });
    }
    if run.budget_stop.is_some() {
        facts.push(html! { "stopped by budget limit" });
    }
    if run.limit_hit {
        facts.push(html! { "usage limit reached" });
    }
    if let Some(name) = &run.context_name {
        facts.push(html! {
            span.run-context {
                "context " (name)
                @if let Some(reason) = &run.context_reason { " (" (reason) ")" }
            }
        });
    }
    if run.has_changes {
        facts.push(html! { (run.files_changed()) " changed files" });
    }
    html! {
        @if !facts.is_empty() {
            p.meta.run-facts {
                @for (index, fact) in facts.into_iter().enumerate() {
                    @if index > 0 { " · " }
                    (fact)
                }
            }
        }
    }
}

fn runs_list(key: &str, runs: &[Run], usage: &UsageTotals) -> Markup {
    // The newest active run is the one whose output the issue page follows.
    let live = runs
        .iter()
        .find(|run| run.status.is_active())
        .map(|run| run.id);
    html! {
        section #runs.runs.empty-section[runs.is_empty()] aria-labelledby="runs-heading"
            data-live-run=[live] {
            div.section-head {
                h2 #runs-heading { "Runs" }
                // With one run its own row already says all of it.
                @if runs.len() > 1 { (usage_total(usage)) }
            }
            @if runs.is_empty() {
                p.empty { "No runs yet." }
            } @else {
                ul.run-list.surface-list {
                    @for run in runs {
                        li.run-row {
                            div.run-line {
                                (run_mark(run))
                                a.run-link href={ "/p/" (key) "/runs/" (run.id) } { "Run " (run.id) }
                                span.meta.run-who {
                                    (run.agent) ", " (run.reason.as_str()) " · "
                                    @if run.finished.is_some() {
                                        (run_time("finished", run.finished))
                                    } @else if run.status == RunStatus::Queued {
                                        (run_time("queued", run.queued_at.or(Some(run.created))))
                                    } @else {
                                        (run_time("started", run.started.or(Some(run.created))))
                                    }
                                }
                                span.run-badges {
                                    // A finished run's outcome says more than its status, so
                                    // only one of them is shown.
                                    @if run.outcome.is_some() { (outcome_chip(run)) } @else { (run_chip(run)) }
                                    @if run.worktree_state != WorktreeState::None { " " (worktree_chip(run)) }
                                    @if let (RunStatus::Queued, Some(until)) = (run.status, run.not_before) {
                                        " "
                                        span.meta.run-waiting { "waiting until " (when_tag(until)) }
                                        " "
                                        button.btn data-variant="outline" data-size="xs" type="button"
                                            data-action="start-run-now" data-run-id=(run.id) {
                                            "Start now"
                                        }
                                    }
                                    @if run.status.is_active() {
                                        " "
                                        button.btn data-variant="outline" data-size="xs" type="button"
                                            data-action="cancel-run" data-run-id=(run.id) {
                                            "Cancel"
                                        }
                                    }
                                }
                            }
                            @if let Some(reason) = run.outcome_reason.as_ref().filter(|_| {
                                run.outcome != Some(RunOutcome::Success)
                            }) {
                                p.meta.outcome-reason { (reason) }
                            }
                            (run_facts(run))
                            @if let Some(branch) = run.branch.as_ref().filter(|_| run.worktree_state != WorktreeState::None) {
                                p.meta { "branch " code.branch { (branch) } }
                            }
                        }
                    }
                }
            }
        }
    }
}

pub fn runs_fragment(data: &RunsData) -> Markup {
    runs_list(&data.project, &data.runs, &data.usage)
}

/// A time that has been going on since `since`; the script keeps it ticking.
pub(super) fn elapsed(now: i64, since: i64) -> Markup {
    html! { span.elapsed data-since=(since) { (duration_text(now - since)) } }
}

/// What changes while a run goes on: facts, the stop button, the first
/// message and the output. Everything is element text, never markup.
/// How a run stands, as the colour and icon of its tile.
fn run_tile(run: &Run) -> Markup {
    let (hue, icon) = match run.status {
        RunStatus::Queued => (6, listing::ICON_CLOCK),
        RunStatus::Starting | RunStatus::Running => (0, listing::ICON_PLAY),
        RunStatus::Succeeded => (1, super::runs_view::ICON_CHECK),
        RunStatus::Failed => (3, super::runs_view::ICON_X),
        RunStatus::Interrupted => (2, listing::ICON_PAUSE),
        RunStatus::Canceled => (6, listing::ICON_BAN),
    };
    listing::tile(hue, icon)
}

/// The head of a run's page: how it stands, what it is about, what to do.
fn run_head(data: &RunPageData) -> Markup {
    let run = &data.detail.run;
    let key = data.project.key.as_str();
    html! {
        div.page-head.run-head {
            (run_tile(run))
            div.page-title {
                h1 {
                    "Run " (run.id) " "
                    span.ident { (run.issue) }
                    @if !data.issue_title.is_empty() { " " span.run-issue { (data.issue_title) } }
                }
                p.meta {
                    @if run.outcome.is_some() { (outcome_chip(run)) } @else { (run_chip(run)) }
                    @if let Some(finished) = run.finished {
                        " finished " (when_tag(finished))
                        @if let Some(ms) = run.duration_ms { " after " (duration_text(ms)) }
                    } @else if let Some(started) = run.started {
                        " started " (when_tag(started))
                    } @else if let Some(queued) = run.queued_at {
                        " queued " (when_tag(queued))
                    }
                    " · " (run.agent)
                }
            }
            div.page-tools {
                a.btn data-variant="outline" href={ "/p/" (key) "/" (run.issue_number) } {
                    (shell::icon(listing::ICON_DOC)) "Open " (run.issue)
                }
                @if run.status.is_active() {
                    button.btn data-variant="destructive" type="button" data-action="cancel-run" data-run-id=(run.id) {
                        (shell::icon(listing::ICON_BAN)) "Cancel run"
                    }
                }
            }
        }
    }
}

/// What needs saying above the conversation: why it waits, that it was
/// interrupted, and how it ended with the evidence.
fn run_alerts(data: &RunPageData) -> Markup {
    let run = &data.detail.run;
    html! {
        div.run-alerts {
            @if let (RunStatus::Queued, Some(until)) = (run.status, run.not_before) {
                div.alert.queue-note #run-waiting role="status" {
                    (shell::icon(listing::ICON_CLOCK))
                    h2 { "Waiting until " (when_tag(until)) }
                    section {
                        p {
                            "The agent hit the model provider's usage limit. This run restarts it "
                            "by itself when the limit resets."
                        }
                        @if data.user.kind == "human" {
                            button.btn data-variant="outline" data-size="sm" type="button" data-action="start-run-now" data-run-id=(run.id) {
                                "Start now"
                            }
                        }
                    }
                }
            } @else if run.status == RunStatus::Queued {
                div.alert.queue-note role="status" {
                    (shell::icon(listing::ICON_CLOCK))
                    h2 { "Waiting for a free slot" }
                    section {
                        p {
                            "The agent's limit of concurrent runs or the overall limit of runs is "
                            "reached. It starts by itself, oldest first."
                        }
                    }
                }
            }
            @if let Some(hold) = &data.hold {
                div.alert #run-hold role="status" {
                    (shell::icon(listing::ICON_HAND))
                    h2 { "Held: " (hold) }
                    section {
                        p { "It starts when that run is done." }
                        @if data.user.kind == "human" {
                            button.btn data-variant="outline" data-size="sm" type="button" data-action="override-hold" data-run-id=(run.id) {
                                "Run anyway"
                            }
                        }
                    }
                }
            }
            @if run.status == RunStatus::Interrupted {
                div.alert data-variant="destructive" {
                    (shell::icon(listing::ICON_WARN))
                    h2 { "Interrupted" }
                    section {
                        p {
                            "The server stopped or crashed while this run was active, so it did "
                            "not finish. The process may have changed things before that."
                        }
                    }
                }
            }
            (super::blocks::section(&data.blocks, data.project.key.as_str()))
            (outcome_evidence(run))
        }
    }
}

/// One fact of the side card.
fn side_fact(label: &str, value: Markup) -> Markup {
    html! { dt { (label) } dd { (value) } }
}

/// The plan the agent kept, step by step.
fn plan_part(run: &Run) -> Markup {
    let progress = &run.progress;
    html! {
        @if let (Some(plan), Some((at, of))) = (progress.plan.as_ref(), progress.plan_place()) {
            section #run-plan aria-labelledby="run-plan-h" {
                h2 #run-plan-h {
                    "Plan "
                    span.side-count {
                        @if plan.iter().all(|s| s.done()) { (of) " of " (of) " done" }
                        @else { "step " (at) " of " (of) }
                    }
                }
                (super::runs_view::plan_bar(progress))
                ol.run-plan-list {
                    @for step in plan {
                        @let state = match step.status.as_str() {
                            "completed" => "done",
                            "in_progress" => "now",
                            _ => "todo",
                        };
                        li data-s=(state) {
                            @match state {
                                "done" => (shell::icon(super::runs_view::ICON_CHECK)),
                                "now" => span.work-dot aria-hidden="true" {},
                                _ => i aria-hidden="true" {},
                            }
                            span { (step.text) }
                            @if state == "done" { span.sr-only { " (done)" } }
                            @if state == "now" { span.sr-only { " (in progress)" } }
                        }
                    }
                }
            }
        }
    }
}

/// The side of a run's page: the facts, grouped.
fn run_side(data: &RunPageData) -> Markup {
    let run = &data.detail.run;
    let key = data.project.key.as_str();
    let progress = &run.progress;
    let edited = progress.lines_added > 0 || progress.lines_removed > 0;
    html! {
        aside.card.run-side aria-label="About this run" {
            section {
                dl.facts {
                    (side_fact("Agent", html! { a href={ "/agents/" (run.agent_id) } { (run.agent) } }))
                    (side_fact("Issue", html! { a href={ "/p/" (key) "/" (run.issue_number) } { (run.issue) } }))
                    (side_fact("Started because", html! {
                        (run.reason.as_str())
                        @if run.edited { " (message edited by a person)" }
                    }))
                    @if let Some(source) = &run.template_source {
                        (side_fact("Message from", html! { (source.replace('_', " ")) }))
                    }
                    @if run.context_reason.is_some() || run.context_name.is_some() {
                        (side_fact("Context", html! {
                            @if let Some(name) = &run.context_name {
                                strong { (name) }
                                @if let Some(revision) = run.project_context_revision { " · Revision " (revision) }
                                @if run.context_resumed { " · Continued a saved session" }
                            }
                            @if let Some(reason) = &run.context_reason { @if run.context_name.is_some() { " · " } (reason) }
                            @if let Some(note) = &run.context_note { " · " (note) }
                        }))
                    }
                    @if let Some(earlier) = run.continues_run {
                        (side_fact("Continues", html! {
                            "The work of run " (earlier)
                        }))
                    } @else if let Some(note) = &run.continue_note {
                        (side_fact("Earlier work", html! { (note) }))
                    }
                    @if let Some(model) = &run.context_model { (side_fact("Context model", html! { (model) })) }
                    @if let Some(effort) = &run.context_effort { (side_fact("Context effort", html! { (effort) })) }
                }
            }
            (plan_part(run))
            @if edited {
                section #run-edits aria-labelledby="run-edits-h" {
                    h2 #run-edits-h {
                        "Edits "
                        (super::runs_view::diffstat(progress.lines_added, progress.lines_removed))
                    }
                    p.meta {
                        (listing::count(usize::try_from(progress.files_edited).unwrap_or(0), "file", "files"))
                        " written or edited; each change is in the conversation."
                    }
                }
            }
            section {
                h2 { "Time" }
                dl.facts {
                    (side_fact("Created", run_time("", Some(run.created))))
                    @if let Some(at) = run.queued_at { (side_fact("Queued", run_time("", Some(at)))) }
                    @if run.started.is_some() { (side_fact("Started", run_time("", run.started))) }
                    @if run.finished.is_some() { (side_fact("Finished", run_time("", run.finished))) }
                    @if let Some(ms) = run.duration_ms { (side_fact("Duration", html! { (duration_text(ms)) })) }
                }
            }
            section {
                h2 { "Usage" }
                dl.facts {
                    (side_fact("Tokens", html! {
                        @if let Some(tokens) = tokens_text(run.input_tokens, run.output_tokens) { (tokens) }
                        @else if run.finished.is_some() { "not reported" }
                        @else { "reported at the end" }
                    }))
                    @if run.finished.is_some() {
                        (side_fact("Cost", html! {
                            @if let Some(cost) = run.cost_micros { (cost_text(cost)) } @else { "not reported" }
                        }))
                    }
                    @if let Some(code) = run.exit_code { (side_fact("Exit code", html! { (code) })) }
                    @if let Some(error) = &run.error { (side_fact("Error", html! { (error) })) }
                    @if let Some(limit) = run.budget_stop {
                        (side_fact("Stopped by", html! { "the agent's " (limit.as_str()) " budget limit" }))
                    }
                    @if run.limit_hit {
                        (side_fact("Usage limit", html! {
                            "the model provider's usage limit was reached"
                            @if let Some(reset) = run.limit_reset_at { "; it resets " (run_time("", Some(reset))) }
                        }))
                    }
                }
            }
            section {
                h2 { "Working copy" }
                dl.facts {
                    (side_fact("State", html! {
                        (worktree_chip(run))
                        @if run.worktree_state == WorktreeState::None { (worktree_text(run)) }
                    }))
                    @if let Some(branch) = &run.branch { (side_fact("Branch", html! { code.branch { (branch) } })) }
                    @if let Some(path) = &run.worktree_path { (side_fact("Folder", html! { code.path { (path) } })) }
                    @if let Some(base) = &run.base_ref {
                        (side_fact("Started from", html! {
                            code { (base) }
                            @if let Some(commit) = &run.base_commit { " at " code { (short_sha(commit)) } }
                        }))
                    }
                    @if run.has_changes {
                        (side_fact("Changes", html! {
                            (run.files_changed()) " changed files, " (run.ahead) " commits ahead"
                        }))
                    }
                    @if let Some(note) = &run.worktree_note { (side_fact("Note", html! { (note) })) }
                }
                @if let Some(files) = &run.changed_paths {
                    details #changed-files {
                        summary { "Changed files (" (files.len()) ")" }
                        ul.areas-outside {
                            @for file in files.iter().take(100) { li { code { (file) } } }
                        }
                        @if files.len() > 100 {
                            p.hint { "and " (files.len() - 100) " more." }
                        }
                        @if run.changed_paths_cut {
                            p.hint { "The list was cut at " (aurora_store::areas::MAX_CHANGED_PATHS) " files." }
                        }
                    }
                }
                @if let (true, Some(branch)) = (run.has_changes, &run.branch) {
                    @let changes_tab = data.integrates_here.then(|| {
                        format!("/p/{}/{}/changes", data.project.key, run.issue_number)
                    });
                    (merge_hint(run.id, branch, run.base_ref.as_deref(), data.remote_copy.as_ref(), changes_tab.as_deref()))
                }
            }
        }
    }
}

/// What changes as the run goes: its head, the notes above the conversation
/// and the side card. The element lays its parts out on the page's grid, so
/// the conversation, which is outside it, sits among them; the script
/// replaces it whole.
pub fn run_fragment(data: &RunPageData) -> Markup {
    let run = &data.detail.run;
    html! {
        div #run-live.run-live data-status=(run.status.as_str()) data-active[run.status.is_active()] {
            (run_head(data))
            (run_alerts(data))
            @if let Some(outside) = &data.outside_paths {
                (outside_paths_note(outside, 0))
            }
            (run_side(data))
        }
    }
}

/// The output of a run. The server renders the tail kept on the run row (the
/// whole page works without script); the script then replaces it by the
/// stored transcript, read as a session (the raw output is behind a switch),
/// and, while the run is active, polls for more
/// (`GET /api/v1/runs/{id}/transcript`). It lives outside the fragment that
/// is swapped as the run changes, so a refresh never resets it. `id` is the
/// panel's element id; `run` and `tail` are absent for the issue page's panel,
/// which the script points at the issue's active run.
fn output_panel(id: &str, run: Option<&Run>, tail: &str) -> Markup {
    let active = run.is_some_and(|r| r.status.is_active());
    let run_id = run.map(|r| r.id);
    html! {
        section.card.run-output id=(id) aria-labelledby={ (id) "-heading" }
            data-run-id=[run_id] data-active=(active) data-agent=[run.map(|r| r.agent.as_str())]
            hidden[run.is_none()] {
            div.output-head {
                h2 id={ (id) "-heading" } { "Conversation" }
                span.meta data-role="state" role="status" {}
                span.spacer {}
                label.output-follow data-role="follow-label" hidden {
                    input.input type="checkbox" role="switch" data-role="follow" checked;
                    " Follow"
                }
                label.output-follow data-role="system-label" hidden {
                    input.input type="checkbox" role="switch" data-role="system";
                    " System events"
                }
                label.output-follow data-role="raw-label" hidden {
                    input.input type="checkbox" role="switch" data-role="raw";
                    " Raw output"
                }
                a.btn.output-download data-variant="ghost" data-size="sm" data-role="download" href=[run_id.map(|n| format!("/api/v1/runs/{n}/transcript.txt?download=1"))] {
                    "Download"
                }
            }
            @if run.is_some_and(|r| r.output_truncated) {
                p.hint { "Only the last part of the output is shown until the full transcript loads." }
            }
            p.empty data-role="empty" hidden[!tail.is_empty()] {
                @if run.is_some_and(|r| r.status == RunStatus::Queued) {
                    "Nothing yet. The first message is written when the run starts, from the issue as it is then."
                } @else if active {
                    "Nothing yet."
                } @else {
                    "The process printed nothing."
                }
            }
            div.chat data-slot="message-scroller" data-role="chat" hidden {
                div.chat-viewport data-slot="message-scroller-viewport" data-role="viewport"
                    role="region" aria-labelledby={ (id) "-heading" } tabindex="0" {
                    ol.chat-content data-slot="message-scroller-content" data-role="session" {}
                }
                button.btn.chat-jump data-variant="secondary" type="button" data-role="jump"
                    data-slot="message-scroller-button" data-active="false" {
                    svg viewBox="0 0 20 20" aria-hidden="true" focusable="false" {
                        path d="M10 4v12M5 11l5 5 5-5" {}
                    }
                    span.sr-only { "Scroll to latest" }
                }
            }
            div.sr-only data-role="live" role="status" aria-live="polite" {}
            pre.run-text.transcript.surface-canvas data-role="view" tabindex="0" hidden[tail.is_empty()] { (tail) }
            button.btn data-variant="outline" type="button" data-action="more-output" data-role="more" hidden { "Load more" }
        }
    }
}

pub fn run_page(data: &RunPageData) -> Markup {
    let run = &data.detail.run;
    let key = data.project.key.as_str();
    let title = format!("Run {} of {}", run.id, run.issue);
    let mut frame = Frame::new(&title, "run");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    frame.last_event = Some(data.last_event);
    frame.run_id = Some(run.id);
    layout(
        &frame,
        html! {
            article.page.run-page {
                nav.crumbs aria-label="Breadcrumb" {
                    a href={ "/p/" (key) } { (data.project.name) }
                    " / "
                    a href={ "/p/" (key) "/" (run.issue_number) } { (run.issue) }
                    " / "
                    span { "Run " (run.id) }
                }
                p.field-msg #page-msg role="alert" {}
                @if let Some(step) = &run.workflow_step {
                    p.meta #started-by {
                        @if let Some(name) = &step.workflow {
                            "Started by workflow " (name)
                        } @else {
                            "Started by a deleted workflow"
                        }
                        // A run an action block set off has no node.
                        @if !step.node.is_empty() { ": node " (step.node) }
                        @if step.link.is_empty() {
                            " to check the plan"
                        } @else {
                            " via link " (step.link) " (round " (step.round) ")"
                        }
                        @if let Some(version) = &step.plan_version {
                            ", plan version " code title=(version) {
                                (version.chars().take(12).collect::<String>())
                            }
                        }
                    }
                }
                (run_fragment(data))
                (output_panel("run-output", Some(run), &data.detail.output_tail))
            }
        },
    )
}

/// Names the files a revision changes outside its context's paths.
pub(super) fn outside_paths_note(
    outside: &aurora_store::write_limit::Outside,
    revision: usize,
) -> Markup {
    html! {
        div.outside-paths {
            p {
                @if let Some(allowed) = &outside.allowed {
                    (allowed.by) " allowed these files outside the context's paths: " (allowed.reason)
                } @else {
                    strong { "Changes outside the context's paths." }
                    " The revision"
                    @if revision > 0 { " " (revision) }
                    " cannot be approved or integrated until the owner allows it."
                }
            }
            ul { @for file in &outside.files { li { code { (file) } } } }
            @if outside.cut {
                p.hint { "Too many files changed to check them all." }
            }
        }
    }
}

/// The workflow links waiting on this card. Only people get the section.
fn workflow_confirmations(data: &IssueData) -> Markup {
    let (notice, error) = match data.link_answer.as_deref() {
        Some("confirmed") => (
            Some("Confirmed. The link acts next, unless the card has changed meanwhile."),
            None,
        ),
        Some("rejected") => (Some("Rejected. The link will not act."), None),
        Some("gone") => (
            None,
            Some("That link was no longer waiting; nothing was changed."),
        ),
        _ => (None, None),
    };
    let person = data.user.role != Role::Agent;
    let waiting: &[_] = if person { &data.waiting_links } else { &[] };
    let base = format!(
        "/p/{}/{}/firings",
        data.project.key, data.detail.issue.number
    );
    html! {
        @if notice.is_some() || error.is_some() || !waiting.is_empty() {
            section.related #workflow-confirmations tabindex="-1"
                aria-labelledby="workflow-confirmations-heading" {
                h2 #workflow-confirmations-heading { "Workflow confirmations" }
                (forms::flash(notice, error))
                @if waiting.is_empty() {
                    p.empty { "No workflow link is waiting on this card." }
                }
                ul {
                    @for firing in waiting {
                        li {
                            p id={ "firing-" (firing.id) } {
                                "Workflow " strong { (firing.workflow) } ", link "
                                strong { (firing.link) } " wants to " (firing.action)
                            }
                            div.row {
                                @for (verb, label) in [("confirm", "Confirm"), ("reject", "Reject")] {
                                    form method="post" action={ (base) "/" (firing.id) "/" (verb) }
                                        data-busy="Saving\u{2026}" {
                                        input type="hidden" name="request_id"
                                            value=(fresh_request_id());
                                        button.btn data-variant="outline" type="submit"
                                            aria-label={ (label) " link " (firing.link)
                                                " of workflow " (firing.workflow) }
                                            aria-describedby={ "firing-" (firing.id) } {
                                            (label)
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The limit stops waiting on this card. Everyone sees them; only people get
/// the button.
fn workflow_limits(data: &IssueData) -> Markup {
    let (notice, error) = match data.link_answer.as_deref() {
        Some("dismissed") => (Some("Dismissed. The stopped link is not retried."), None),
        Some("unmarked") => (
            None,
            Some("That marker was already gone; nothing was changed."),
        ),
        _ => (None, None),
    };
    let person = data.user.role != Role::Agent;
    let base = format!(
        "/p/{}/{}/firings",
        data.project.key, data.detail.issue.number
    );
    html! {
        @if notice.is_some() || error.is_some() || !data.limit_markers.is_empty() {
            section.related #workflow-limits tabindex="-1"
                aria-labelledby="workflow-limits-heading" {
                h2 #workflow-limits-heading { "Workflow limits" }
                (forms::flash(notice, error))
                @if data.limit_markers.is_empty() {
                    p.empty { "No workflow limit is waiting on this card." }
                } @else {
                    p.hint {
                        "Raise the limit by editing the workflow, so that later events can act "
                        "again, or dismiss the marker."
                    }
                }
                ul {
                    @for firing in &data.limit_markers {
                        li {
                            p id={ "limit-" (firing.id) } {
                                strong { "Waiting for a person: " (firing.reason) }
                                " (workflow " (firing.workflow) ", link " (firing.link) ")"
                            }
                            @if person {
                                form method="post" action={ (base) "/" (firing.id) "/dismiss" }
                                    data-busy="Saving\u{2026}" {
                                    input type="hidden" name="request_id"
                                        value=(fresh_request_id());
                                    button.btn data-variant="outline" type="submit"
                                        aria-label={ "Dismiss the limit marker of link "
                                            (firing.link) " of workflow " (firing.workflow) }
                                        aria-describedby={ "limit-" (firing.id) } {
                                        "Dismiss"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// What the properties column says about a card but nobody picks there: the
/// workflow it belongs to and the code it touches.
fn side_facts(data: &IssueData, key: &str) -> Markup {
    html! {
        @if let Some((workflow, node)) = &data.created_by_workflow {
            p.meta #created-by {
                @if let Some(name) = workflow {
                    "Created by workflow " (name)
                } @else {
                    "Created by a deleted workflow"
                }
                @if !node.is_empty() { ", node " (node) }
            }
        }
        @for at in &data.detail.workflow_steps {
            p.meta.workflow-node {
                @if let Some(name) = &at.step.workflow {
                    "Workflow " (name)
                } @else {
                    "A deleted workflow"
                }
                ": at node " (at.step.node)
                ", started by link " (at.step.link) " ("
                a href={ "/p/" (key) "/runs/" (at.run_id) } { "run " (at.run_id) }
                ")"
            }
        }
        p.meta #touches {
            strong { "Touches: " }
            @if data.areas.effective.is_empty() {
                a href="#areas" { "not declared" }
            } @else {
                @for (index, area) in data.areas.effective.iter().enumerate() {
                    @if index > 0 { ", " }
                    @if let Some(entry) = data.areas.names.iter().find(|n| n.name == *area) {
                        code title=(entry.prefixes.join(", ")) { (area) }
                    } @else {
                        code { (area) }
                    }
                    @if !data.areas.context_paths.is_empty() {
                        @if data.areas.context_paths.contains(area) { " (context)" } @else { " (added)" }
                    }
                }
            }
        }
        @if !data.areas.unknown.is_empty() {
            p.blocked-note #touches-unknown role="status" {
                strong { "Warning: " }
                (data.areas.unknown.join(", "))
                " names no context with paths, so it counts as touching everything."
            }
        }
        @if !data.areas.names.is_empty() {
            ul.areas-outside #touches-expansion {
                @for entry in &data.areas.names {
                    li {
                        code { (entry.name) }
                        " = "
                        (entry.prefixes.join(", "))
                    }
                }
            }
        }
    }
}

/// The idea requirements a card serves; nothing for a card from no idea.
fn served_section(serves: &[Served], key: &str) -> Markup {
    html! {
        @if !serves.is_empty() {
            section.related #serves aria-labelledby="serves-heading" {
                h2 #serves-heading { "Requirements served" }
                ul {
                    @for served in serves {
                        li data-requirement=(served.requirement_id) {
                            @if served.kind == RequirementKind::Must { "Must: " } @else { "Should: " }
                            (served.text) " (from "
                            a href={ "/p/" (key) "/ideas/" (served.idea) "#req-" (served.requirement_id) } {
                                "idea #" (served.idea) " " (served.idea_title)
                            }
                            ", planned from version " (served.idea_version) ")"
                        }
                    }
                }
            }
        }
    }
}

// Line icons of the issue page, on a 24 by 24 grid (see `shell::icon`).
const ICON_PENCIL: &str = "M12 20h9 M16.5 3.5a2.1 2.1 0 0 1 3 3L7 19l-4 1 1-4z";
const ICON_MORE: &str = "M4.5 12a1 1 0 1 0 2 0a1 1 0 1 0-2 0z M11 12a1 1 0 1 0 2 0a1 1 0 1 0-2 0z M17.5 12a1 1 0 1 0 2 0a1 1 0 1 0-2 0z";
pub(super) const ICON_ARCHIVE: &str = "M3 4h18v4H3z M5 8v12h14V8 M10 12h4";
const ICON_PLUS: &str = "M12 5v14 M5 12h14";
const ICON_SEARCH: &str = "M11 4a7 7 0 1 0 0 14 7 7 0 1 0 0-14z M20 20l-3.5-3.5";
const ICON_GRID: &str = "M4 4h7v7H4z M13 4h7v7h-7z M4 13h7v7H4z M13 13h7v7h-7z";
const ICON_LIST: &str = "M9 6h11 M9 12h11 M9 18h11 M4.5 6h.01 M4.5 12h.01 M4.5 18h.01";
const ICON_FOLDER: &str = "M3 6h6l2 2h10v11H3z";
const ICON_FOLDERS: &str = "M4 7h5l2 2h9v10H4z M7 4h4l2 2h8v2";
const ICON_BRANCH: &str = "M6 4a2 2 0 1 0 0 4 2 2 0 1 0 0-4z M6 16a2 2 0 1 0 0 4 2 2 0 1 0 0-4z M18 6a2 2 0 1 0 0 4 2 2 0 1 0 0-4z M6 8v8 M18 10c0 4-6 3-11 6.5";
const ICON_BOARD: &str = "M4 4h16v16H4z M9 8v8 M12 8v4 M15 8v6";
const ICON_FLAG: &str = "M6 21V4 M6 4h12l-3 4 3 4H6";
const ICON_DOC: &str = "M6 3h8l4 4v14H6z M14 3v4h4 M9 12h6 M9 16h6";
const ICON_COPY: &str = "M8 8h12v12H8z M16 8V4H4v12h4";
const ICON_RUN_WAITING: &str = "M12 3a9 9 0 1 0 0 18 9 9 0 1 0 0-18z";
const ICON_RUN_OK: &str = "M12 3a9 9 0 1 0 0 18 9 9 0 1 0 0-18z M8.5 12.5l2.5 2.5 4.5-5";
const ICON_RUN_FAILED: &str = "M12 3a9 9 0 1 0 0 18 9 9 0 1 0 0-18z M9 9l6 6 M15 9l-6 6";
const ICON_RUN_STOPPED: &str = "M12 3a9 9 0 1 0 0 18 9 9 0 1 0 0-18z M8 12h8";
const ICON_CHEVRON: &str = "M6 9l6 6 6-6";
const ICON_FLAG_OFF: &str = "M6 21V4 M6 4h12l-3 4 3 4H6 M3 3l18 18";
const ICON_TYPE: &str = "M5 5h14v14H5z";
const ICON_FILTER: &str = "M4 5h16l-6 7.5V19l-4-2v-4.5z";
const ICON_PIN: &str = "M9 4h6l-1 6 3 3H7l3-3z M12 13v7";
const ICON_GEAR: &str = "M12 9a3 3 0 1 0 0 6 3 3 0 1 0 0-6z M19.4 15a1.7 1.7 0 0 0 .3 1.8l.1.1a2 2 0 1 1-2.8 2.8l-.1-.1a1.7 1.7 0 0 0-1.8-.3 1.7 1.7 0 0 0-1 1.5V21a2 2 0 1 1-4 0v-.1a1.7 1.7 0 0 0-1.1-1.5 1.7 1.7 0 0 0-1.8.3l-.1.1a2 2 0 1 1-2.8-2.8l.1-.1a1.7 1.7 0 0 0 .3-1.8 1.7 1.7 0 0 0-1.5-1H3a2 2 0 1 1 0-4h.1a1.7 1.7 0 0 0 1.5-1.1 1.7 1.7 0 0 0-.3-1.8l-.1-.1a2 2 0 1 1 2.8-2.8l.1.1a1.7 1.7 0 0 0 1.8.3H9a1.7 1.7 0 0 0 1-1.5V3a2 2 0 1 1 4 0v.1a1.7 1.7 0 0 0 1 1.5 1.7 1.7 0 0 0 1.8-.3l.1-.1a2 2 0 1 1 2.8 2.8l-.1.1a1.7 1.7 0 0 0-.3 1.8V9a1.7 1.7 0 0 0 1.5 1H21a2 2 0 1 1 0 4h-.1a1.7 1.7 0 0 0-1.5 1z";
const ICON_REFINED: &str =
    "M12 3v4 M12 17v4 M3 12h4 M17 12h4 M6 6l2 2 M16 16l2 2 M6 18l2-2 M16 8l2-2";
const ICON_EXTERNAL: &str =
    "M15 3h6v6 M10 14L21 3 M18 13v6a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2V8a2 2 0 0 1 2-2h6";
const ICON_CLOSE: &str = "M18 6L6 18 M6 6l12 12";
const ICON_HEADING: &str = "M6 4v16 M18 4v16 M6 12h12";
const ICON_BOLD: &str = "M7 5h6a3.5 3.5 0 0 1 0 7H7z M7 12h7a3.5 3.5 0 0 1 0 7H7z";
const ICON_ITALIC: &str = "M19 4h-9 M14 20H5 M15 4L9 20";
const ICON_NUMBERED: &str = "M10 6h10 M10 12h10 M10 18h10 M4 5h1v4 M4 9h2 M4 15h2l-2 3h2";
const ICON_QUOTE: &str = "M4 6h16 M8 12h12 M8 18h12 M4 11v8";
const ICON_CODE: &str = "M8 7l-5 5 5 5 M16 7l5 5-5 5";
const ICON_LINK: &str = "M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1 M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1";
const ICON_ISSUE: &str = "M12 4a8 8 0 1 0 0 16 8 8 0 1 0 0-16z M12 10a2 2 0 1 0 0 4 2 2 0 1 0 0-4z";

/// The card's rarely used actions, in the library's dropdown menu. Only
/// Archive today; its item carries the same `data-action` the page script
/// answers wherever the button is.
fn issue_menu() -> Markup {
    html! {
        div.dropdown-menu.head-actions {
            button.btn #issue-menu-trigger data-variant="ghost" data-size="icon-sm" type="button"
                aria-haspopup="menu" aria-controls="issue-menu" aria-expanded="false" {
                (shell::icon(ICON_MORE))
                span.sr-only { "More actions" }
            }
            div #issue-menu-popover data-popover aria-hidden="true" data-align="end" {
                div #issue-menu role="menu" aria-labelledby="issue-menu-trigger" {
                    button.danger-item role="menuitem" type="button" data-action="archive" {
                        (shell::icon(ICON_ARCHIVE))
                        "Archive"
                    }
                }
            }
        }
    }
}

/// The title and description as text, and the form the Edit button shows in
/// their place. The script redraws `#card-text` alone after a save, so typed
/// text elsewhere on the card is left as it is.
fn card_text(issue: &Issue) -> Markup {
    html! {
        div.card-read #card-read {
            div #card-text {
                h2.card-title { (issue.title) }
                @if issue.description.trim().is_empty() {
                    p.empty { "No description." }
                } @else {
                    div.markdown { (markdown::render(&issue.description)) }
                }
            }
            button.btn data-variant="ghost" data-size="icon-sm" type="button" data-action="edit-card"
                aria-controls="card-edit" title="Edit" {
                (shell::icon(ICON_PENCIL))
                span.sr-only { "Edit title and description" }
            }
        }
        div.card-edit.surface-card #card-edit hidden {
            div.field {
                label for="f-title" { "Title" }
                input.input #f-title data-field="title" value=(issue.title) maxlength="300";
                p.field-msg role="alert" {}
            }
            div.field {
                label for="f-description" { "Description" }
                textarea.textarea #f-description data-field="description" rows="10" {
                    "\n" (issue.description)
                }
                div.row {
                    button.btn data-variant="outline" type="button" data-action="save-description" { "Save description" }
                    button.btn data-variant="outline" type="button" data-action="close-card-edit" { "Done" }
                }
                p.field-msg role="alert" {}
            }
        }
    }
}

pub fn issue_page(data: &IssueData) -> Markup {
    let issue = &data.detail.issue;
    let key = data.project.key.as_str();
    let lookup = Lookup::new(
        &data.columns,
        &data.types,
        &data.labels,
        &data.users,
        &data.initiatives,
    );
    let title = format!("{} {}", issue.identifier, issue.title);
    let mut frame = Frame::new(&title, "issue");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    frame.last_event = Some(data.last_event);
    frame.issue_id = Some(issue.id);
    frame.issue_number = Some(issue.number);
    layout(
        &frame,
        html! {
            article.issue {
                nav.breadcrumb.crumbs aria-label="Breadcrumb" {
                    ol {
                        li { a href={ "/p/" (key) } { (data.project.name) } }
                        li aria-hidden="true" { "\u{a0}/\u{a0}" }
                        li { span aria-current="page" { (issue.identifier) } }
                    }
                }
                div.issue-head {
                    @if let Some(column) = data.columns.iter().find(|c| c.id == issue.column_id) {
                        (state_icon(column.state_type))
                    }
                    h1 { span.ident { (issue.identifier) } }
                    @if issue.archived { span.badge data-variant="destructive" { "archived" } }
                    @if issue.blocked { span.badge data-variant="destructive" { "Blocked" } }
                    (triage_chip(data.detail.readiness.as_ref().and_then(|r| r.status)))
                    @if data.detail.removal.is_some() {
                        span.badge data-variant="destructive" { "Removal requested" }
                    }
                    @if !data.limit_markers.is_empty() {
                        a.badge data-variant="destructive" href="#workflow-limits" { "Waiting for a person" }
                    }
                    @if issue.archived {
                        // An archived card is restored from the head, not from a menu.
                        button.btn.head-actions data-variant="outline" data-size="sm" type="button" data-action="unarchive" { "Restore" }
                    } @else {
                        (issue_menu())
                    }
                }
                (super::changes_view::issue_tabs(key, issue.number, "task", data.artifact_count))
                p.field-msg #page-msg role="alert" {}
                (workflow_confirmations(data))
                (workflow_limits(data))
                (super::blocks::section(&data.blocks, key))
                div.issue-grid {
                    div.issue-main {
                        (card_text(issue))
                        (original_section(data))
                        (relations(data, key, &lookup))
                        (runs_list(key, &data.runs, &data.usage))
                        (output_panel("issue-output", None, ""))
                        (conversation(data, &lookup))
                    }
                    aside.issue-side.surface-card aria-label="Fields" {
                        (validation_field(&data.validation))
                        div.field {
                            label for="f-column" { "Column" }
                            select.select #f-column data-field="column" {
                                @for column in &data.columns {
                                    option value=(column.id) selected[column.id == issue.column_id] {
                                        (column.name) " (" (column.state_type.as_str()) ")"
                                    }
                                }
                            }
                            p.field-msg role="alert" {}
                        }
                        div.field {
                            label for="f-type" { "Type" }
                            select.select #f-type data-field="type_id" {
                                @for kind in &data.types {
                                    option value=(kind.id) selected[kind.id == issue.type_id] {
                                        (kind.name)
                                    }
                                }
                            }
                            p.field-msg role="alert" {}
                        }
                        div.field {
                            label for="f-priority" { "Priority" }
                            select.select #f-priority data-field="priority" {
                                option value="" selected[issue.priority.is_none()] { "None" }
                                @for priority in PRIORITIES {
                                    option value=(priority.as_str())
                                        selected[issue.priority == Some(priority)] {
                                        (priority.as_str())
                                    }
                                }
                            }
                            p.field-msg role="alert" {}
                        }
                        div.field {
                            label for="f-context" { "Context" }
                            select.select #f-context data-field="context_id" data-context-picker {
                                (context_options(&data.contexts, issue.context_id))
                            }
                            p.field-msg role="alert" {}
                        }
                        div.field {
                            label for="f-assignee" { "Assignee" }
                            select.select #f-assignee data-field="assignee_id" {
                                option value="" selected[issue.assignee_id.is_none()] { "Unassigned" }
                                @for user in data.users.iter().filter(|u| !u.disabled || Some(u.id) == issue.assignee_id) {
                                    option value=(user.id) selected[Some(user.id) == issue.assignee_id] data-agent[user.role == Role::Agent] {
                                        (user.name)
                                    }
                                }
                            }
                            p.field-msg role="alert" {}
                        }
                        div.field {
                            label for="f-initiative" { "Initiative" }
                            select.select #f-initiative data-field="initiative" {
                                option value="" selected[issue.initiative_id.is_none()] { "None" }
                                @for initiative in &data.initiatives {
                                    option value=(initiative.id)
                                        selected[Some(initiative.id) == issue.initiative_id] {
                                        (initiative.name)
                                        " (" (status_name(initiative.status)) ")"
                                    }
                                }
                            }
                            p.field-msg role="alert" {}
                        }
                        div.field {
                            label for="f-parent" { "Parent" span.sr-only { " issue number" } }
                            input.input #f-parent data-field="parent" type="number" min="1" inputmode="numeric"
                                placeholder="None" value=[issue.parent];
                            p.field-msg role="alert" {}
                        }
                        fieldset.field data-field="labels" {
                            legend { "Labels" }
                            @if data.labels.is_empty() {
                                p.empty { "No labels in this project." }
                            }
                            // Not direct children of the `.field`: the library draws
                            // those as bordered choice cards.
                            div.check-list {
                                @for label in &data.labels {
                                    label.label.check {
                                        input.input type="checkbox" value=(label.id)
                                            checked[issue.labels.contains(&label.id)];
                                        span.chip.chip-label data-color=(label.color) { (label.name) }
                                    }
                                }
                            }
                            p.field-msg role="alert" {}
                        }
                        (side_facts(data, key))
                        p.meta {
                            "Created "
                            (when_tag(issue.created))
                            "."
                        }
                    }
                }
            }
        },
    )
}
