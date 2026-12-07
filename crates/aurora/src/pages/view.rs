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
use aurora_store::dashboard::{Bucket, Dashboard};
use aurora_store::documents::{DocumentDetail, DocumentLinks, DocumentSummary, LinkedDocument};
use aurora_store::events::Event;
use aurora_store::idea_tracing::Served;
use aurora_store::ideas::RequirementKind;
use aurora_store::initiatives::{Health, Initiative, InitiativeStatus, InitiativeView, Progress};
use aurora_store::intake::{LineChange, TriageStatus, line_changes};
use aurora_store::issues::{Issue, Priority};
use aurora_store::links::{Blocker, IssueLinks, LinkedIssue};
use aurora_store::outcome::RunOutcome;
use aurora_store::projects::{Column, IssueType, Label, Project, StateType};
use aurora_store::prompt::{TemplateSource, VariableInfo};
use aurora_store::runs::{Run, RunStatus, UsageTotals, WorktreeState};
use aurora_store::search::{Hit, Kind, Segment};
use maud::{DOCTYPE, Markup, html};
use serde_json::Value;

use super::assets;
use super::claude_form;
use super::contexts::fresh_request_id;
use super::data::{
    ActivityData, AgentData, AgentsData, BoardData, CommentsData, DashboardData, DocumentData,
    DocumentsData, HistoryData, HomeData, InitiativeData, InitiativesData, IssueData, PromptData,
    RevisionData, RunPageData, RunsData, SEARCH_PAGE_SIZE, SearchData, SearchOutcome,
};
use super::forms::{self, FieldError, empty_box, error_summary, field_error, label_text};
use super::shell;
use super::theme;
use super::time::{utc_iso, utc_text, when_tag};
use crate::markdown;

const PRIORITIES: [Priority; 4] = [
    Priority::Urgent,
    Priority::High,
    Priority::Medium,
    Priority::Low,
];

const STATUSES: [InitiativeStatus; 5] = [
    InitiativeStatus::Planned,
    InitiativeStatus::Active,
    InitiativeStatus::Paused,
    InitiativeStatus::Completed,
    InitiativeStatus::Canceled,
];

pub struct Frame<'a> {
    pub title: &'a str,
    /// `board`, `issue`, `run`, `runs`, `dashboard`,`initiatives`, `initiative`, `documents`, `document`, `history`,
    /// `revision`, `home`, `appearance`, `sign-in` or `setup`; the script picks its behaviour from it.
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
            section.card-form {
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
            section.card-form {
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
            section.card-form {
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
        li.search-hit {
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
                form.search-filters method="get" action="/search" {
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

pub fn home(data: &HomeData) -> Markup {
    let mut frame = Frame::new("Projects", "home");
    frame.user = Some(&data.user);
    layout(
        &frame,
        html! {
            section.page {
                h1 { "Projects" }
                @if data.projects.is_empty() {
                    div.empty {
                        header {
                            h2 { "No projects yet." }
                            p { "A project holds the issues of one piece of work." }
                        }
                        section {
                            a.btn data-variant="primary" href="#new-project" { "Create the first one" }
                        }
                    }
                } @else {
                    ul.project-list {
                        @for project in &data.projects {
                            li {
                                a href={ "/p/" (project.key) } {
                                    span.key { (project.key) }
                                    " "
                                    (project.name)
                                }
                            }
                        }
                    }
                }
                h2 #new-project { "New project" }
                form.inline-form data-form="new-project" {
                    div.field {
                        label.label for="project-key" { "Key" }
                        input.input #project-key name="key" required minlength="2" maxlength="10"
                            pattern="[A-Z][A-Z0-9]{1,9}" placeholder="TRK" autocomplete="off"
                            title="2-10 characters: an uppercase letter, then uppercase letters or digits";
                    }
                    div.field {
                        label.label for="project-name" { "Name" }
                        input.input #project-name name="name" required maxlength="100"
                            placeholder="Tracker" autocomplete="off";
                    }
                    button.btn data-variant="primary" type="submit" { "Create project" }
                    p.field-msg role="alert" {}
                }
            }
        },
    )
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

fn add_form(column: &Column, types: &[IssueType]) -> Markup {
    html! {
        div.add {
            @if types.is_empty() {
                p.hint { "Add an issue type under Project tools to create issues." }
            } @else {
                button.btn.add-btn data-variant="outline" type="button" data-action="show-add" { "+ Add issue" }
                form.add-form data-form="add-issue" data-column-id=(column.id) hidden {
                    label.sr-only for={ "title-" (column.id) } { "Title of the new issue" }
                    input.input id={ "title-" (column.id) } name="title" required maxlength="300"
                        placeholder="Issue title" autocomplete="off";
                    @if types.len() > 1 {
                        label.sr-only for={ "type-" (column.id) } { "Type" }
                        select.select id={ "type-" (column.id) } name="type_id" {
                            @for kind in types {
                                option value=(kind.id) { (kind.name) }
                            }
                        }
                    }
                    div.row {
                        button.btn data-variant="primary" type="submit" { "Add" }
                        button.btn data-variant="outline" type="button" data-action="hide-add" { "Cancel" }
                    }
                    p.field-msg role="alert" {}
                }
            }
        }
    }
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
    html! {
        section.related.original #original-text aria-labelledby="original-heading" {
            h2 #original-heading { "Original and refined text" }
            h3 { "As first written" }
            p { strong { (original.title) } }
            pre { (original.description) }
            @if changed {
                h3 { "Refined text" }
                p { strong { (issue.title) } }
                pre { (issue.description) }
                h3 { "What changed" }
                @if original.title != issue.title {
                    p { "Title: " del { (original.title) } " " ins { (issue.title) } }
                }
                @if original.description != issue.description {
                    pre.text-changes {
                        @for (change, line) in
                            line_changes(&original.description, &issue.description) {
                            @match change {
                                LineChange::Same => { span { "  " (line) "\n" } }
                                LineChange::Removed => { del { "- " (line) "\n" } }
                                LineChange::Added => { ins { "+ " (line) "\n" } }
                            }
                        }
                    }
                }
            } @else {
                p.empty { "The text has not been changed since." }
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
    let bars = match priority {
        Priority::Low => 1,
        Priority::Medium => 2,
        Priority::High | Priority::Urgent => 3,
    };
    html! {
        span.prio data-priority=(name) title={ "Priority: " (name) } {
            svg viewBox="0 0 16 16" aria-hidden="true" focusable="false" {
                @if priority == Priority::Urgent {
                    path d="M2 2h12v12H2zM7 4.5v4.5h2V4.5zM7 10.5v2h2v-2z" fill-rule="evenodd" {}
                } @else {
                    @for (n, (x, y)) in [(2, 10), (6, 6), (10, 2)].into_iter().enumerate() {
                        rect.off[n >= bars] x=(x) y=(y) width="3" height=(14 - y) rx="1" {}
                    }
                }
            }
            span.sr-only { "Priority: " (name) }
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
            data-number=(issue.number) data-column-id=(issue.column_id) {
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
            div.card-foot.bare[issue.assignee_id.is_none()] {
                // Only the stylesheet shows it, to a finger, once the script runs.
                button.move-toggle type="button" data-action="show-move" aria-expanded="false" {
                    "Move"
                    span.sr-only { " " (issue.identifier) }
                }
                @if let Some(assignee) = issue.assignee_id {
                    (avatar(
                        data.users.iter().find(|user| user.id == assignee),
                        &lookup.user(assignee),
                    ))
                }
            }
            label.move-to {
                span.sr-only { "Move " (issue.identifier) " to column" }
                select.move-select data-number=(issue.number) {
                    @for column in &data.columns {
                        option value=(column.id) selected[column.id == issue.column_id] {
                            (column.name)
                        }
                    }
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
                section.column data-column-id=(column.id) data-state=(column.state_type.as_str())
                    aria-labelledby={ "column-" (column.id) } {
                    header.column-head {
                        (state_icon(column.state_type))
                        h2 id={ "column-" (column.id) } { (column.name) }
                        span.sr-only { "State: " (column.state_type.as_str()) }
                        span.count { (cards.len()) }
                    }
                    ol.cards data-column-id=(column.id) {
                        @for issue in &cards {
                            (card(issue, key, data, &lookup))
                        }
                    }
                    @if cards.is_empty() {
                        p.empty.column-empty { "No issues in " (column.name) "." }
                    }
                    (add_form(column, &data.types))
                }
            }
        }
    }
}

/// The repository runs take their working copies from. Owner only: the caller
/// does not build it for anyone else.
fn repository_form(project: &Project) -> Markup {
    html! {
        form.inline-form data-form="repo-settings" {
            h3 { "Repository" }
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

/// Shown only while a document is pinned, closed until asked for.
fn coordinator_notes_box(data: &BoardData) -> Markup {
    let key = &data.project.key;
    html! {
        @if let Some(pinned) = &data.notes.pinned {
            details.notes-box {
                summary {
                    h2 #notes-heading { "Coordinator notes" }
                    " "
                    span.notes-title { (pinned.title) }
                }
                p.notes-pinned {
                    a href={ "/p/" (key) "/documents/" (pinned.document_id) } { (pinned.title) }
                    " · " (pinned.chars) " characters · changed " (when_tag(pinned.updated))
                    " · "
                    a href={ "/p/" (key) "/documents/" (pinned.document_id) } { "Edit" }
                }
                @if data.user.role == Role::Owner {
                    form.inline-form data-form="unpin-notes" {
                        button.btn data-variant="outline" type="submit" { "Unpin" }
                        p.field-msg role="alert" {}
                    }
                }
            }
        }
    }
}

/// Part of the project tools. Owner only: the caller does not build it for
/// anyone else.
fn pin_notes_form(data: &BoardData) -> Markup {
    html! {
        @if data.documents.is_empty() {
            div.inline-form {
                h3 { "Coordinator notes" }
                p.hint {
                    a href={ "/p/" (data.project.key) "/documents" } { "Create a document" }
                    " first; it can then be pinned here."
                }
            }
        } @else {
            form.inline-form data-form="pin-notes" {
                h3 { "Coordinator notes" }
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
    }
}

/// The empty side panel. The script fills it with the content of a card's own
/// page. It stays outside `#board`, which live updates replace as a whole.
fn card_panel() -> Markup {
    html! {
        dialog #card-panel.card-panel aria-label="Card" {
            div.panel-head {
                a #card-panel-full { "Open full page" }
                button.btn data-variant="outline" type="button" data-action="close-panel" { "Close" }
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
                // The top bar names the project; screen readers get a heading too.
                h1.sr-only { (data.project.name) }
                (coordinator_notes_box(data))
                @if data.types.is_empty() {
                    p.notice {
                        "This project has no issue types yet. Add one under Project tools below."
                    }
                }
                (board_fragment(data))
                (card_panel())
                details.tools {
                    summary { "Project tools" }
                    div.tools-body {
                        form.inline-form data-form="new-type" {
                            h3 { "New issue type" }
                            div.field {
                                label.label for="type-name" { "Name" }
                                input.input #type-name name="name" required maxlength="100"
                                    placeholder="Task" autocomplete="off";
                            }
                            button.btn data-variant="outline" type="submit" { "Add type" }
                            p.field-msg role="alert" {}
                        }
                        form.inline-form data-form="new-label" {
                            h3 { "New label" }
                            div.field {
                                label.label for="label-name" { "Name" }
                                input.input #label-name name="name" required maxlength="100"
                                    placeholder="bug" autocomplete="off";
                            }
                            div.field {
                                label.label for="label-color" { "Color" }
                                input #label-color name="color" type="color" value="#808080";
                            }
                            button.btn data-variant="outline" type="submit" { "Add label" }
                            p.field-msg role="alert" {}
                        }
                        @if data.user.role == Role::Owner {
                            (pin_notes_form(data))
                            (repository_form(&data.project))
                        }
                    }
                }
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

fn initiative_item(view: &InitiativeView, key: &str) -> Markup {
    let initiative = &view.initiative;
    html! {
        li.initiative-item {
            div.initiative-head {
                a.initiative-name href={ "/p/" (key) "/initiatives/" (initiative.id) } {
                    (initiative.name)
                }
                span.badge data-variant="secondary" data-status=(initiative.status.as_str()) {
                    (initiative.status.as_str())
                }
                span.meta {
                    @if let Some(date) = &initiative.target_date {
                        "Target " (date)
                    } @else {
                        "No target date"
                    }
                }
            }
            (progress_bar(&initiative.name, &view.progress, view.health))
        }
    }
}

fn initiative_list(data: &InitiativesData) -> Markup {
    let key = data.project.key.as_str();
    html! {
        section #initiative-list aria-label="Initiatives" {
            @if data.initiatives.is_empty() {
                (forms::empty_box(html! { "No initiatives yet. Create the first one below." }))
            } @else {
                ul.initiative-list {
                    @for view in &data.initiatives { (initiative_item(view, key)) }
                }
            }
        }
    }
}

/// The list alone; also what `GET /p/{key}/initiatives/list` returns for live refreshes.
pub fn initiatives_fragment(data: &InitiativesData) -> Markup {
    initiative_list(data)
}

pub fn initiatives_page(data: &InitiativesData) -> Markup {
    let mut frame = Frame::new("Initiatives", "initiatives");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    frame.last_event = Some(data.last_event);
    layout(
        &frame,
        html! {
            section.page {
                h1 { "Initiatives" }
                (initiative_list(data))
                h2 { "New initiative" }
                form.inline-form data-form="new-initiative" {
                    div.field {
                        label.label for="initiative-name" { "Name" }
                        input.input #initiative-name name="name" required maxlength="200"
                            placeholder="Launch" autocomplete="off";
                    }
                    div.field {
                        label.label for="initiative-target" { "Target date (optional)" }
                        input.input #initiative-target name="target_date" type="date";
                    }
                    button.btn data-variant="primary" type="submit" { "Create initiative" }
                    p.field-msg role="alert" {}
                }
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
        section #initiative-progress aria-labelledby="progress-heading" {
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
                    button.btn.danger data-variant="outline" type="button" data-action="delete-initiative" { "Delete" }
                }
                p.field-msg #page-msg role="alert" {}
                div.issue-grid {
                    div.issue-main {
                        div.initiative-details {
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
                        (initiative_progress_fragment(data))
                        (documents_section(&data.detail.documents, key))
                    }
                    aside.issue-side aria-label="Fields" {
                        div.field {
                            label.label for="f-status" { "Status" }
                            select.select #f-status data-field="status" {
                                @for status in STATUSES {
                                    option value=(status.as_str())
                                        selected[status == initiative.status] {
                                        (status.as_str())
                                    }
                                }
                            }
                            p.field-msg role="alert" {}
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
        section #documents.empty-section[documents.is_empty()] aria-labelledby="documents-heading" {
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

fn document_options(documents: &[(usize, DocumentSummary)], selected: Option<i64>) -> Markup {
    html! {
        option value="" selected[selected.is_none()] { "None (top level)" }
        @for (depth, doc) in documents {
            option value=(doc.id) selected[selected == Some(doc.id)] {
                (" \u{b7} ".repeat(*depth)) (doc.title)
            }
        }
    }
}

fn document_tree(data: &DocumentsData) -> Markup {
    let key = data.project.key.as_str();
    html! {
        section #doc-tree aria-label="Documents" {
            @if data.documents.is_empty() {
                (forms::empty_box(html! { "No documents yet. Create the first one below." }))
            } @else {
                ul.doc-tree {
                    @for (depth, doc) in &data.documents {
                        li data-depth=(depth) {
                            a href={ "/p/" (key) "/documents/" (doc.id) } { (doc.title) }
                            " "
                            span.meta {
                                "updated "
                                (when_tag(doc.updated))
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The tree alone; also what `GET /p/{key}/documents/list` returns for live refreshes.
pub fn documents_fragment(data: &DocumentsData) -> Markup {
    document_tree(data)
}

pub fn documents_page(data: &DocumentsData) -> Markup {
    let mut frame = Frame::new("Documents", "documents");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    frame.last_event = Some(data.last_event);
    layout(
        &frame,
        html! {
            section.page {
                h1 { "Documents" }
                (document_tree(data))
                h2 { "New document" }
                form.inline-form data-form="new-document" {
                    div.field {
                        label.label for="document-title" { "Title" }
                        input.input #document-title name="title" required maxlength="200"
                            placeholder="Design notes" autocomplete="off";
                    }
                    div.field {
                        label.label for="document-parent" { "Parent" }
                        select.select #document-parent name="parent" {
                            (document_options(&data.documents, data.parent))
                        }
                    }
                    button.btn data-variant="primary" type="submit" { "Create document" }
                    p.field-msg role="alert" {}
                }
            }
        },
    )
}

fn links_of_document(links: &DocumentLinks, key: &str, archived: bool) -> Markup {
    let none = links.issues.is_empty() && links.initiatives.is_empty();
    html! {
        section #doc-links aria-labelledby="doc-links-heading" {
            h2 #doc-links-heading { "Linked to" }
            @if none {
                (forms::empty_box(html! { "Not linked to any issue or initiative." }))
            } @else {
                ul.links-list {
                    @for issue in &links.issues {
                        li {
                            a href={ "/p/" (key) "/" (issue.number) } {
                                span.ident { (issue.identifier) }
                                " "
                                (issue.title)
                            }
                            " "
                            button.btn.danger data-variant="outline" type="button" data-action="remove-doc-link" data-link-id=(issue.link_id) {
                                "Unlink"
                                span.sr-only { " " (issue.identifier) }
                            }
                        }
                    }
                    @for initiative in &links.initiatives {
                        li {
                            a href={ "/p/" (key) "/initiatives/" (initiative.id) } {
                                span.badge data-variant="secondary" { "initiative" }
                                " "
                                (initiative.name)
                            }
                            " "
                            button.btn.danger data-variant="outline" type="button" data-action="remove-doc-link" data-link-id=(initiative.link_id) {
                                "Unlink"
                                span.sr-only { " " (initiative.name) }
                            }
                        }
                    }
                }
            }
            @if !archived {
                form.inline-form data-form="add-doc-link" {
                    h3 { "Link to an issue or initiative" }
                    div.field {
                        label.label for="doc-link-kind" { "Kind" }
                        select.select #doc-link-kind name="kind" {
                            option value="issue" { "Issue number" }
                            option value="initiative" { "Initiative id" }
                        }
                    }
                    div.field {
                        label.label for="doc-link-target" { "Number" }
                        input.input #doc-link-target name="target" type="number" min="1"
                            inputmode="numeric" required;
                    }
                    button.btn data-variant="outline" type="submit" { "Add link" }
                    p.field-msg role="alert" {}
                }
            }
        }
    }
}

/// The whole document, editor included; also what `GET /p/{key}/documents/{id}/content`
/// returns for live refreshes. `data-revision` is the revision a save is based on.
pub fn document_fragment(data: &DocumentData) -> Markup {
    let key = data.project.key.as_str();
    let doc = &data.detail.document;
    html! {
        article #doc data-revision=(doc.revision) data-archived=(doc.archived) {
            div.issue-head {
                h1 #doc-title { (doc.title) }
                @if doc.archived { span.badge data-variant="destructive" { "archived" } }
                @if !doc.archived {
                    button.btn data-variant="outline" type="button" data-action="edit-document" { "Edit" }
                }
                @if doc.archived {
                    button.btn data-variant="outline" type="button" data-action="unarchive-document" { "Restore" }
                } @else {
                    button.btn.danger data-variant="outline" type="button" data-action="archive-document" { "Archive" }
                }
                a.btn data-variant="outline" href={ "/p/" (key) "/documents/" (doc.id) "/history" } {
                    "History (" (doc.revision) ")"
                }
            }
            p.meta {
                "Revision " (doc.revision) ", updated "
                (when_tag(doc.updated))
                "."
            }
            p.field-msg #page-msg role="alert" {}
            section.markdown #doc-body aria-label="Document" {
                @if doc.body.trim().is_empty() {
                    (forms::empty_box(html! { "This document is empty." }))
                } @else {
                    (markdown::render(&doc.body))
                }
            }
            @if !doc.archived {
                form.doc-editor #doc-editor data-form="save-document" hidden {
                    div.field {
                        label.label for="doc-edit-title" { "Title" }
                        input.input #doc-edit-title name="title" value=(doc.title) required maxlength="200";
                    }
                    div.field {
                        label.label for="doc-edit-body" { "Body (Markdown)" }
                        textarea.textarea #doc-edit-body name="body" rows="20" maxlength="200000" {
                            "\n" (doc.body)
                        }
                    }
                    div.row {
                        button.btn data-variant="primary" type="submit" { "Save" }
                        button.btn data-variant="outline" type="button" data-action="preview-document" { "Preview" }
                        button.btn data-variant="outline" type="button" data-action="cancel-edit" { "Cancel" }
                        button.btn data-variant="outline" type="button" data-action="reload-page" #doc-reload hidden {
                            "Reload the latest version"
                        }
                    }
                    p.field-msg role="alert" {}
                    div.markdown #doc-preview aria-label="Preview" hidden {}
                }
            }
            section #doc-children aria-labelledby="doc-children-heading" {
                h2 #doc-children-heading { "Sub-documents" }
                @if data.detail.children.is_empty() {
                    (forms::empty_box(html! { "No sub-documents." }))
                } @else {
                    ul.links-list {
                        @for child in &data.detail.children {
                            li { a href={ "/p/" (key) "/documents/" (child.id) } { (child.title) } }
                        }
                    }
                }
                @if !doc.archived {
                    p {
                        a href={ "/p/" (key) "/documents?parent=" (doc.id) } { "Add a sub-document" }
                    }
                }
            }
            (links_of_document(&data.detail.links, key, doc.archived))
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
            section.page.doc-page {
                (document_crumbs(&data.project, &data.detail))
                (document_fragment(data))
            }
        },
    )
}

// ---- agents ----

/// The fields of the create and edit forms. `agent` is `None` on the create form.
fn agent_fields(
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
    html! {
        @if agent.is_none() {
            div.field {
                label.label for="a-name" { "Name" }
                input.input #a-name name="name" required maxlength="100" autocomplete="off"
                    placeholder="claude-code";
            }
        }
        div.field {
            label.label for="a-description" { "Description" }
            input.input #a-description name="description" maxlength="1000" autocomplete="off"
                value=[agent.map(|a| a.description.as_str())];
        }
        div.field {
            label.label for="a-command" { "Command" }
            input.input #a-command name="command" required maxlength="500" autocomplete="off"
                placeholder="claude" value=[private.map(|p| p.command.as_str())];
        }
        div.field data-plain hidden[claude] {
            label.label for="a-args" { "Arguments, one per line" }
            textarea.textarea #a-args name="args" rows="3" spellcheck="false" { "\n" (args) }
        }
        div.field {
            label.label for="a-model" { "Model (optional)" }
            input.input #a-model name="model" maxlength="200" autocomplete="off"
                value=[private.and_then(|p| p.model.as_deref())];
        }
        (claude_form::fields(agent, default_context))
        div.field {
            label.label for="a-work-dir" { "Working directory (optional, absolute path)" }
            input.input #a-work-dir name="work_dir" maxlength="1000" autocomplete="off"
                value=[private.and_then(|p| p.work_dir.as_deref())];
        }
        div.field {
            label.label for="a-instructions" { "Instructions" }
            textarea.textarea #a-instructions name="instructions" rows="6" maxlength="20000"
                data-prompt-field {
                "\n" (private.map_or("", |p| p.instructions.as_str()))
            }
        }
        div.field {
            label.label for="a-role" { "Role" }
            select.select #a-role name="role" {
                option value="worker" selected[agent.is_none_or(|a| a.role != "coordinator")] {
                    "Worker: does the cards it is given"
                }
                option value="coordinator" selected[agent.is_some_and(|a| a.role == "coordinator")] {
                    "Coordinator: starts with the project's notes, handoffs and board state"
                }
            }
            p.hint { "The role grants nothing extra; it only decides what the first message contains." }
        }
        fieldset.fieldset.checks {
            legend data-variant="label" { "Start a run when" }
            label.label.check {
                input.input type="checkbox" name="on_assign" checked[on_assign];
                " an issue is assigned to this agent"
            }
            label.label.check {
                input.input type="checkbox" name="on_mention" checked[on_mention];
                " this agent is mentioned in a comment"
            }
        }
        div.field {
            label.label for="a-max" { "Max concurrent runs (1-16)" }
            input.input #a-max name="max_concurrent" type="number" min="1" max="16" value=(max_concurrent);
        }
        div.field {
            label.label for="a-timeout" { "Timeout in seconds (60-86400)" }
            input.input #a-timeout name="timeout_seconds" type="number" min="60" max="86400"
                value=(timeout);
        }
        div.field {
            label.label for="a-max-run" { "Budget: stop a run after this many seconds (optional)" }
            input.input #a-max-run name="max_run_seconds" type="number" min="1" max="86400"
                value=[agent.and_then(|a| a.max_run_seconds)];
        }
        div.field {
            label.label for="a-max-cost" { "Budget: stop a run above this cost in US dollars (optional)" }
            input.input #a-max-cost name="max_cost_usd" type="number" min="0.000001" step="any"
                value=[agent.and_then(|a| a.max_cost_micros).map(|m| format!("{}", m as f64 / 1e6))];
            p.hint {
                "Needs an agent that reports its running cost; otherwise only the time limit acts."
            }
        }
        fieldset.fieldset.checks {
            legend data-variant="label" { "Allowed projects" }
            p.hint {
                "An agent with no project ticked can access no project at all."
            }
            @if projects.is_empty() {
                (empty_box(html! { "There are no projects yet." }))
            }
            @for project in projects {
                label.label.check {
                    input.input type="checkbox" name="project" value=(project.key)
                        checked[agent.is_some_and(|a| a.projects.contains(&project.key))];
                    " "
                    span.key { (project.key) }
                    " "
                    (project.name)
                }
            }
        }
    }
}

pub fn agents_page(data: &AgentsData) -> Markup {
    let mut frame = Frame::new("Agents", "agents");
    frame.user = Some(&data.user);
    layout(
        &frame,
        html! {
            section.page {
                h1 { "Agents" }
                div #key-box.key-box hidden role="status" {
                    p { strong { "Copy this key now. It is shown once and cannot be shown again." } }
                    p { code #key-value {} }
                    p.hint { "Add it to Claude Code with:" }
                    p { code #key-command {} }
                    button.btn data-variant="outline" type="button" data-action="copy-key" { "Copy key" }
                }
                @if data.agents.is_empty() {
                    (empty_box(html! {
                        "No agents yet. "
                        @if data.owner { a href="#new-agent" { "Create the first agent" } "." }
                    }))
                } @else {
                    ul.agent-list {
                        @for agent in &data.agents {
                            li {
                                a href={ "/agents/" (agent.id) } { (agent.name) }
                                @if !agent.enabled { " " span.badge data-variant="outline" { "disabled" } }
                                " "
                                span.hint {
                                    @if agent.projects.is_empty() {
                                        "no projects"
                                    } @else {
                                        (agent.projects.join(", "))
                                    }
                                }
                            }
                        }
                    }
                }
                @if data.owner {
                    h2 #new-agent { "New agent" }
                    form.agent-form data-form="new-agent" {
                        (agent_fields(None, &data.projects, None))
                        label.label.check {
                            input.input type="checkbox" name="create_key" checked;
                            " Create a key for this agent"
                        }
                        div.row { button.btn data-variant="primary" type="submit" { "Create agent" } }
                        p.field-msg role="alert" {}
                    }
                } @else {
                    p.hint { "Only the owner can create or edit agents." }
                }
                @if let Some(report) = &data.housekeeping {
                    (housekeeping_panel(report))
                }
            }
        },
    )
}

/// What start-up reconciliation leaves for the owner to decide. Text
/// only: Aurora never removes a working copy, and the commands are for a
/// person to run.
fn housekeeping_panel(report: &crate::housekeeping::Report) -> Markup {
    html! {
        section.housekeeping #housekeeping {
            h2 { "Housekeeping" }
            p.hint {
                "Aurora never deletes a working copy and never restarts a run by itself. "
                "This is what it found when it last looked (at page load); a person decides."
            }
            h3 { "Working copies the database does not know" }
            @if report.unknown_working_copies.is_empty() {
                (empty_box(html! { "None." }))
            } @else {
                ul.unknown-copies {
                    @for copy in &report.unknown_working_copies {
                        li { code { (copy.name) } " " span.hint { "(" (copy.kind) " in the data folder)" } }
                    }
                }
            }
            h3 { "Kept working copies" }
            @if report.kept_working_copies.is_empty() {
                (empty_box(html! { "None." }))
            } @else {
                ul.kept-copies {
                    @for copy in &report.kept_working_copies {
                        li {
                            "Run " (copy.run) ", "
                            @if let Some(branch) = &copy.branch { code { (branch) } } @else { "no branch" }
                            " " span.badge data-variant="secondary" { (copy.state.as_str()) }
                            @if !copy.folder_exists {
                                " " span.badge data-variant="destructive" { "folder missing" }
                            }
                        }
                    }
                }
            }
            h3 { "Processes found at start-up" }
            @if report.leftover_processes.is_empty() {
                (empty_box(html! { "None." }))
            } @else {
                ul.reaped {
                    @for left in &report.leftover_processes {
                        li {
                            "Run " (left.run) ": " (left.note)
                        }
                    }
                }
            }
            h3 { "Removing a working copy by hand" }
            p.hint { "Once its work is no longer needed (run these yourself):" }
            pre {
                "git -C <repository> worktree remove <worktree folder>      # add --force for a dirty one\n"
                "git -C <repository> branch -D aurora/<KEY>-<n>-run<id>\n"
                "git -C <repository> worktree prune                          # if the folder was deleted by hand"
            }
            p.hint {
                "A folder listed as unknown has no run behind it: look inside before removing it."
            }
        }
    }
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
                ul.template-list {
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

pub fn agent_page(data: &AgentData) -> Markup {
    let agent = &data.agent;
    let mut frame = Frame::new(&agent.name, "agent");
    frame.user = Some(&data.user);
    layout(
        &frame,
        html! {
            article.page data-agent-id=(agent.id) {
                nav.breadcrumb.crumbs aria-label="Breadcrumb" {
                    ol {
                        li { a href="/agents" { "Agents" } }
                        li aria-hidden="true" { "\u{a0}/\u{a0}" }
                        li { span aria-current="page" { (agent.name) } }
                    }
                }
                div.issue-head {
                    h1 { (agent.name) }
                    @if !agent.enabled { span.badge data-variant="outline" { "disabled" } }
                    @if data.owner {
                        div.row.head-actions {
                            @if agent.enabled {
                                button.btn data-variant="outline" type="button" data-action="disable-agent" { "Disable" }
                            } @else {
                                button.btn data-variant="outline" type="button" data-action="enable-agent" { "Enable" }
                            }
                            button.btn.danger data-variant="outline" type="button" data-action="delete-agent" { "Delete" }
                        }
                    }
                }
                p.field-msg #page-msg role="alert" {}
                p {
                    a href={ "/agents/" (agent.id) "/contexts" } { "Contexts" }
                    " " span.hint { "what this agent remembers between runs" }
                }
                @if data.owner {
                    form.agent-form data-form="edit-agent" {
                        (agent_fields(Some(agent), &data.projects, data.default_context.as_deref()))
                        div.row { button.btn data-variant="primary" type="submit" { "Save" } }
                        p.field-msg role="alert" {}
                    }
                    @if let Some(prompt) = &data.prompt {
                        (prompt_section(&data.projects, prompt))
                    }
                    (run_now_section(agent))
                    (queue_panel(data))
                    h2 { "Keys" }
                    @if data.keys.is_empty() {
                        (empty_box(html! { "This agent has no keys." }))
                    } @else {
                        ul.key-list {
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
        section.queue-panel aria-labelledby="queue-heading" {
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
        section.run-now aria-labelledby="run-now-heading" {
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
                        li { a href={ "/p/" (key) "/documents/" (doc.id) "/history" } { "History" } }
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
        other => (other.to_string(), Vec::new()),
    }
}

fn activity_list(events: &[Event], lookup: &Lookup<'_>) -> Markup {
    // A mention is for the runner and the mentioned user; the comment line says enough.
    let shown: Vec<&Event> = events
        .iter()
        .rev()
        .filter(|e| e.kind != "mention.created")
        .collect();
    html! {
        section #activity.activity aria-labelledby="activity-heading" {
            h2 #activity-heading { "Activity" }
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

/// What a person does with a kept working copy. Shown, never run.
fn merge_hint(run: i64, branch: &str, base: Option<&str>) -> Markup {
    let base = base.unwrap_or("<the branch the run started from>");
    html! {
        div.merge-hint #merge-hint {
            h3 { "Next step for a person" }
            p.hint {
                "Run " (run) " kept its work on the branch " code { (branch) }
                ". Aurora does not merge it. To bring it into " code { (base) } ", run these in the repository yourself:"
            }
            pre {
                "git switch " (base) "\n"
                "git merge --no-ff " (branch)
            }
        }
    }
}

/// The code the issue says it touches, and whether the latest run that kept
/// changes stayed inside it. Shown as text so the result never depends on colour.
fn areas_section(check: &aurora_store::areas::IssueAreaCheck) -> Markup {
    use aurora_store::areas::CheckState;
    // With nothing declared and no run to report on, only the form is left.
    let empty = check.areas.is_empty() && check.run_id.is_none();
    let form = html! {
        p.hint {
            "The folders, files or named areas (such as @store) this task touches. "
            "Runs that touch the same code do not start at the same time."
        }
        label for="f-areas" { "One area per line" }
        textarea.textarea #f-areas rows="3" { "\n" (check.areas.join("\n")) }
        div.row {
            button.btn data-variant="outline" type="button" data-action="save-areas" { "Save areas" }
        }
        p.field-msg #areas-msg role="alert" {}
    };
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
                    @if check.areas.is_empty() && check.run_id.is_some() {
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
                (merge_hint(run, branch, check.base_ref.as_deref()))
            }
            @if empty {
                details.collapsed {
                    summary.btn data-variant="outline" { "Declare areas" }
                    (form)
                }
            } @else {
                (form)
            }
        }
    }
}

fn links_section(links: &IssueLinks, blocked: bool, key: &str, lookup: &Lookup<'_>) -> Markup {
    let none = *links == IssueLinks::default();
    html! {
        section #links.empty-section[none && !blocked] aria-labelledby="links-heading" {
            h2 #links-heading { "Links" }
            @if blocked {
                p.blocked-note { strong { "Blocked" } " until its blockers are done." }
            }
            @if none {
                p.empty { "No links." }
            }
            (link_group("Blocks", &links.blocks, key, lookup))
            (link_group("Blocked by", &links.blocked_by, key, lookup))
            (link_group("Related", &links.related, key, lookup))
            (link_group("Duplicate of", &links.duplicates, key, lookup))
            (link_group("Duplicated by", &links.duplicated_by, key, lookup))
            details.collapsed {
                summary.btn data-variant="outline" { "Add a link" }
                form.inline-form data-form="add-link" {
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
            }
            p.field-msg #links-msg role="alert" {}
        }
    }
}

/// The body split at the mentions it resolved to: `(is_mention, text)`.
fn body_pieces(comment: &Comment) -> Vec<(bool, &str)> {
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
    html! {
        form class=(class) data-form=(kind) data-parent-id=[parent] data-comment-id=[comment]
            hidden[kind != "add-comment"] {
            div.field {
                label for=(id) { (label) }
                textarea.textarea id=(id) name="body" rows="4" required maxlength="20000" data-mention {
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
                        button.btn data-variant="outline" type="button" data-action="show-reply" {
                            "Reply"
                            span.sr-only { " to " (comment.author.name) }
                        }
                    }
                    @if may_change {
                        button.btn data-variant="outline" type="button" data-action="show-edit" {
                            "Edit"
                            span.sr-only { " comment by " (comment.author.name) }
                        }
                        button.btn.danger data-variant="outline" type="button" data-action="delete-comment" {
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
        section #comments.comments aria-labelledby="comments-heading" {
            h2 #comments-heading { "Comments" }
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
        section #run-outcome.run-outcome aria-labelledby="run-outcome-h" {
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

/// What one finished run took and reported; nothing for a run that has not
/// started. Usage an agent did not report says so instead of showing 0.
fn run_usage(run: &Run) -> Markup {
    let Some(duration) = run.duration_ms else {
        return html! {};
    };
    let tokens = tokens_text(run.input_tokens, run.output_tokens);
    html! {
        span.meta.usage {
            "took " (duration_text(duration)) ", "
            @if let Some(tokens) = &tokens { (tokens) ", " } @else { "tokens not reported, " }
            @if let Some(cost) = run.cost_micros { "cost " (cost_text(cost)) } @else { "cost not reported" }
        }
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
    html! {
        p.meta.usage-total {
            "Total for this issue: " (usage.runs) @if usage.runs == 1 { " run" } @else { " runs" }
            ", " (duration_text(usage.duration_ms)) ", "
            @if let Some(tokens) = &tokens { (tokens) ", " } @else { "tokens not reported, " }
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

fn runs_list(key: &str, runs: &[Run], usage: &UsageTotals) -> Markup {
    // The newest active run is the one whose output the issue page follows.
    let live = runs
        .iter()
        .find(|run| run.status.is_active())
        .map(|run| run.id);
    html! {
        section #runs.runs.empty-section[runs.is_empty()] aria-labelledby="runs-heading"
            data-live-run=[live] {
            h2 #runs-heading { "Runs" }
            @if runs.is_empty() {
                p.empty { "No runs yet." }
            } @else {
                ul.run-list {
                    @for run in runs {
                        li {
                            a.run-link href={ "/p/" (key) "/runs/" (run.id) } { "Run " (run.id) }
                            " "
                            (run_chip(run))
                            " "
                            (outcome_chip(run))
                            @if let Some(reason) = run.outcome_reason.as_ref().filter(|_| {
                                run.outcome != Some(RunOutcome::Success)
                            }) {
                                " " span.meta.outcome-reason { (reason) }
                            }
                            " "
                            span { (run.agent) }
                            " "
                            span.meta { (run.reason.as_str()) }
                            " "
                            @if run.status == RunStatus::Queued {
                                (run_time("queued", run.queued_at.or(Some(run.created))))
                            } @else {
                                (run_time("started", run.started.or(Some(run.created))))
                            }
                            (run_time("finished", run.finished))
                            @if let Some(code) = run.exit_code {
                                " " span.meta { "exit " (code) }
                            }
                            @if run.budget_stop.is_some() {
                                " " span.meta { "stopped by budget limit" }
                            }
                            @if run.limit_hit {
                                " " span.meta { "usage limit reached" }
                            }
                            @if let Some(name) = &run.context_name {
                                " " span.meta.run-context {
                                    "context " (name)
                                    @if let Some(reason) = &run.context_reason { " (" (reason) ")" }
                                }
                            }
                            @if run.finished.is_some() {
                                " " (run_usage(run))
                            }
                            @if run.status.is_active() {
                                " "
                                button.btn data-variant="outline" type="button" data-action="cancel-run" data-run-id=(run.id) {
                                    "Cancel"
                                }
                            }
                            @if run.worktree_state != WorktreeState::None {
                                " " (worktree_chip(run))
                                @if let Some(branch) = &run.branch {
                                    " " code.branch { (branch) }
                                }
                                @if run.has_changes {
                                    " " span.meta { (run.changed_files) " changed files" }
                                }
                            }
                        }
                    }
                }
                (usage_total(usage))
            }
        }
    }
}

pub fn runs_fragment(data: &RunsData) -> Markup {
    runs_list(&data.project, &data.runs, &data.usage)
}

// ---- dashboard ----

pub fn dashboard_page(data: &DashboardData) -> Markup {
    let mut frame = Frame::new("Dashboard", "dashboard");
    frame.user = Some(&data.user);
    frame.last_event = Some(data.last_event);
    layout(
        &frame,
        html! {
            section.page.dashboard-page {
                h1 { "Dashboard" }
                p.hint {
                    "What the agents are doing right now. This page updates by itself."
                }
                (dashboard_fragment(&data.dashboard))
            }
        },
    )
}

/// Everything that changes: the page script replaces this element when a run
/// changes. The `elapsed` spans carry their start time for the script's clock.
pub fn dashboard_fragment(d: &Dashboard) -> Markup {
    html! {
        div #dashboard.dashboard data-now=(d.now) {
            (dash_tiles(d))
            (dash_active(d))
            (dash_queue(d))
            (dash_recent(d))
            (dash_cost(d))
            (dash_agents(d))
            (dash_throughput(d))
        }
    }
}

/// The figures of the sections below at a glance.
fn dash_tiles(d: &Dashboard) -> Markup {
    let today = &d.cost_today.total;
    html! {
        ul.stats aria-label="Summary" {
            li.tile.tile-accent {
                strong { (d.active.len()) }
                " "
                span { "running now" }
            }
            li.tile {
                strong { (d.queued_total) }
                " "
                span { "queued" }
            }
            li.tile {
                strong { (today.runs) }
                " "
                span { "ended today" }
            }
            li.tile {
                // Unknown is never shown as 0.
                @if today.runs == 0 {
                    strong { "\u{2013}" }
                } @else if today.runs_with_cost == 0 {
                    strong.not-reported { "not reported" }
                } @else {
                    strong { (cost_text(today.cost_micros)) }
                }
                " "
                span {
                    "cost today"
                    @if today.runs_with_cost > 0 && today.runs_with_cost < today.runs {
                        ", from " (today.runs_with_cost) " of " (today.runs) " runs"
                    }
                }
            }
        }
    }
}

/// A time that has been going on since `since`; the script keeps it ticking.
fn elapsed(now: i64, since: i64) -> Markup {
    html! { span.elapsed data-since=(since) { (duration_text(now - since)) } }
}

fn issue_link(project: &str, number: i64, issue: &str, title: &str) -> Markup {
    html! {
        a.run-link href={ "/p/" (project) "/" (number) } { (issue) }
        " "
        span.dash-title { (title) }
    }
}

fn dash_active(d: &Dashboard) -> Markup {
    html! {
        section.dash-section aria-labelledby="dash-active-h" {
            h2 #dash-active-h { "Active runs " span.count { "(" (d.active.len()) ")" } }
            @if d.active.is_empty() {
                (forms::empty_box(html! {
                    "No agent is running right now. Start a run from an issue or an "
                    a href="/agents" { "agent's page" } "."
                }))
            } @else {
                ul.dash-list {
                    @for run in &d.active {
                        li {
                            (issue_link(&run.project, run.issue_number, &run.issue, &run.title))
                            " "
                            a href={ "/agents/" (run.agent_id) } { (run.agent) }
                            " "
                            span.badge data-variant=(run_variant(run.status.as_str()))
                                data-status=(run.status.as_str()) {
                                (run.status.as_str())
                            }
                            " "
                            span.meta { "running for " (elapsed(d.now, run.since)) }
                            " "
                            a.meta href={ "/p/" (run.project) "/runs/" (run.run_id) } {
                                "Run " (run.run_id)
                            }
                        }
                    }
                }
            }
        }
    }
}

fn dash_queue(d: &Dashboard) -> Markup {
    html! {
        section.dash-section aria-labelledby="dash-queue-h" {
            h2 #dash-queue-h { "Queue " span.count { "(" (d.queued_total) ")" } }
            @if d.queued.is_empty() {
                (forms::empty_box(html! { "Nothing is waiting for a slot." }))
            } @else {
                ol.dash-list {
                    @for run in &d.queued {
                        li {
                            span.meta { "#" (run.position) }
                            " "
                            (issue_link(&run.project, run.issue_number, &run.issue, &run.title))
                            " "
                            a href={ "/agents/" (run.agent_id) } { (run.agent) }
                            " "
                            span.meta {
                                "waiting " (elapsed(d.now, run.queued_at)) ", held back by "
                                @if run.waiting_on == "context" {
                                    "its context (" (aurora_store::runs::CONTEXT_BUSY) ")"
                                } @else if run.waiting_on == "area" {
                                    "an overlap (" (run.reason) ")"
                                } @else if run.waiting_on == "agent" {
                                    "the agent's own limit"
                                } @else {
                                    "the overall limit"
                                }
                            }
                        }
                    }
                }
                @if d.queued_total > i64::try_from(d.queued.len()).unwrap_or(i64::MAX) {
                    p.hint { "Showing the oldest " (d.queued.len()) " of " (d.queued_total) "." }
                }
            }
        }
    }
}

fn dash_recent(d: &Dashboard) -> Markup {
    html! {
        section.dash-section aria-labelledby="dash-recent-h" {
            h2 #dash-recent-h { "Recent finishes and failures" }
            p { a.btn data-variant="outline" href="/runs" { "All runs" } }
            @if d.recent.is_empty() {
                (forms::empty_box(html! { "No run has ended yet. Runs appear here when they finish or fail." }))
            } @else {
                ul.dash-list {
                    @for run in &d.recent {
                        li {
                            span.badge data-variant=(run_variant(run.outcome.as_str()))
                                data-outcome=(run.outcome.as_str()) {
                                (run.outcome.label())
                            }
                            " "
                            (issue_link(&run.project, run.issue_number, &run.issue, &run.title))
                            " "
                            a href={ "/agents/" (run.agent_id) } { (run.agent) }
                            " "
                            span.meta {
                                @if let Some(ms) = run.duration_ms {
                                    "took " (duration_text(ms))
                                } @else {
                                    "never started"
                                }
                                ", "
                                @if let Some(cost) = run.cost_micros {
                                    "cost " (cost_text(cost))
                                } @else {
                                    "cost not reported"
                                }
                            }
                            " "
                            (run_time("ended", Some(run.finished)))
                            " "
                            a.meta href={ "/p/" (run.project) "/runs/" (run.run_id) } {
                                "Run " (run.run_id)
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Cost of the runs that ended today, or "not reported" when none of them
/// reported one: never 0 for unknown.
fn cost_or_unreported(totals: &UsageTotals) -> Markup {
    html! {
        @if totals.runs_with_cost == 0 {
            "not reported"
        } @else {
            (cost_text(totals.cost_micros))
            @if totals.runs_with_cost < totals.runs {
                " (" (totals.runs_with_cost) " of " (totals.runs) " runs reported a cost)"
            }
        }
    }
}

fn dash_cost(d: &Dashboard) -> Markup {
    let today = &d.cost_today;
    html! {
        section.dash-section aria-labelledby="dash-cost-h" {
            h2 #dash-cost-h { "Cost today " span.count { "(UTC day " (today.day) ")" } }
            @if today.total.runs == 0 {
                (forms::empty_box(html! { "No run has ended today, so there is nothing to add up." }))
            } @else {
                p.dash-total {
                    strong { (cost_or_unreported(&today.total)) }
                    " from " (today.total.runs)
                    @if today.total.runs == 1 { " run" } @else { " runs" }
                    " that ended today"
                }
                ul.dash-list {
                    @for agent in &today.by_agent {
                        li {
                            @if let Some(id) = agent.agent_id {
                                a href={ "/agents/" (id) } { (agent.name) }
                            } @else {
                                (agent.name)
                            }
                            " "
                            span.meta {
                                (cost_or_unreported(&agent.totals)) ", "
                                (agent.totals.runs)
                                @if agent.totals.runs == 1 { " run" } @else { " runs" }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Tokens, working time and runs of one window, for the agents table. Tokens
/// the agents did not report are "not reported", never 0.
fn window_usage(totals: &UsageTotals) -> Markup {
    html! {
        @if totals.runs == 0 {
            "no runs"
        } @else {
            (duration_text(totals.duration_ms)) " working, "
            @if totals.runs_with_tokens == 0 {
                "tokens not reported"
            } @else {
                (count_text(totals.input_tokens)) " in / " (count_text(totals.output_tokens))
                " out tokens"
            }
            ", " (totals.runs) @if totals.runs == 1 { " run" } @else { " runs" }
        }
    }
}

fn dash_agents(d: &Dashboard) -> Markup {
    html! {
        section.dash-section aria-labelledby="dash-agents-h" {
            h2 #dash-agents-h { "Agent usage " span.count { "(UTC days; by when runs ended)" } }
            @if d.agents.is_empty() {
                (forms::empty_box(html! { "No agent has finished a run in the last 7 days." }))
            } @else {
                ul.dash-list {
                    @for agent in &d.agents {
                        li {
                            a href={ "/agents/" (agent.agent_id) } { (agent.agent) }
                            div.meta { "Today: " (window_usage(&agent.today)) }
                            div.meta { "Last 7 days: " (window_usage(&agent.week)) }
                            div.meta {
                                "Usage-limit hits in the last 7 days: " (agent.week.limit_hits)
                                @if let Some(at) = agent.last_limit_hit {
                                    ". Last hit " (run_time("", Some(at)))
                                    @if let Some(reset) = agent.expected_reset {
                                        ", expected reset " (run_time("", Some(reset)))
                                    } @else {
                                        ", reset time not known or already passed"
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

const CHART_WIDTH: i64 = 480;
const CHART_HEIGHT: i64 = 120;
/// Room under the bars for the first and last label.
const CHART_LABELS: i64 = 16;

/// Bars of runs that ended per bucket, as inline SVG: the part that ended
/// `succeeded` and the rest stacked, the size in a `title` on every bar and
/// in the label of the whole picture.
fn bar_chart(buckets: &[Bucket], what: &str, label: fn(i64) -> String) -> Markup {
    let count = i64::try_from(buckets.len()).unwrap_or(1).max(1);
    let most = buckets.iter().map(|b| b.finished).max().unwrap_or(0).max(1);
    let total: i64 = buckets.iter().map(|b| b.finished).sum();
    let slot = CHART_WIDTH / count;
    let bar = (slot - 3).max(1);
    let plot = CHART_HEIGHT - CHART_LABELS - 14;
    let base = CHART_HEIGHT - CHART_LABELS;
    let summary = format!("Runs that ended per {what}: {total} in all, at most {most} in one.");
    html! {
        svg.chart role="img" aria-label=(summary)
            viewBox={ "0 0 " (CHART_WIDTH) " " (CHART_HEIGHT) } preserveAspectRatio="xMidYMid meet" {
            text.chart-label x="0" y="10" { (most) }
            line.chart-axis x1="0" y1=(base) x2=(CHART_WIDTH) y2=(base) {}
            @for (index, bucket) in buckets.iter().enumerate() {
                @let x = i64::try_from(index).unwrap_or(0) * slot + 1;
                @let height = bucket.finished * plot / most;
                @let ok_height = bucket.succeeded * plot / most;
                g {
                    title {
                        (label(bucket.start)) ": " (bucket.finished)
                        @if bucket.finished == 1 { " run" } @else { " runs" }
                        " ended, " (bucket.succeeded) " succeeded"
                    }
                    // A bucket with runs always shows at least a sliver.
                    @if bucket.finished > 0 {
                        rect.bar-other x=(x) y=(base - height.max(1)) width=(bar)
                            height=(height.max(1)) {}
                        @if ok_height > 0 {
                            rect.bar-ok x=(x) y=(base - ok_height) width=(bar) height=(ok_height) {}
                        }
                    } @else {
                        rect.bar-none x=(x) y=(base - 1) width=(bar) height="1" {}
                    }
                }
            }
            text.chart-label x="0" y=(CHART_HEIGHT - 2) { (label(buckets.first().map_or(0, |b| b.start))) }
            text.chart-label.chart-end x=(CHART_WIDTH) y=(CHART_HEIGHT - 2) text-anchor="end" {
                (label(buckets.last().map_or(0, |b| b.start)))
            }
        }
    }
}

fn hour_label(start: i64) -> String {
    let iso = utc_iso(start);
    format!("{} {} UTC", &iso[5..10], &iso[11..16])
}

fn day_label(start: i64) -> String {
    utc_iso(start)[..10].to_string()
}

fn dash_throughput(d: &Dashboard) -> Markup {
    let t = &d.throughput;
    let hourly: i64 = t.hourly.iter().map(|b| b.finished).sum();
    let daily: i64 = t.daily.iter().map(|b| b.finished).sum();
    html! {
        section.dash-section aria-labelledby="dash-through-h" {
            h2 #dash-through-h { "Throughput" }
            p.hint {
                "Runs that ended, by UTC hour and day. Accent-coloured bars: ended "
                "successfully; grey: failed, interrupted or canceled."
            }
            h3 { "Last 24 hours, per hour" }
            @if hourly == 0 {
                (forms::empty_box(html! { "No run ended in the last 24 hours." }))
            } @else {
                (bar_chart(&t.hourly, "hour", hour_label))
            }
            h3 { "Last 14 days, per day" }
            @if daily == 0 {
                (forms::empty_box(html! { "No run ended in the last 14 days." }))
            } @else {
                (bar_chart(&t.daily, "day", day_label))
            }
        }
    }
}

/// What changes while a run goes on: facts, the stop button, the first
/// message and the output. Everything is element text, never markup.
pub fn run_fragment(data: &RunPageData) -> Markup {
    let run = &data.detail.run;
    let key = data.project.key.as_str();
    html! {
        div #run-live.run-live data-status=(run.status.as_str()) {
            div.row {
                (run_chip(run))
                @if run.status.is_active() {
                    button.btn data-variant="outline" type="button" data-action="cancel-run" data-run-id=(run.id) {
                        "Cancel run"
                    }
                }
            }
            @if run.status == RunStatus::Queued {
                p.hint.queue-note {
                    "Waiting for a free slot: the agent's limit of concurrent runs or the "
                    "overall limit of runs is reached. It starts by itself, oldest first."
                }
            }
            @if let Some(hold) = &data.hold {
                p.blocked-note #run-hold role="status" {
                    "Held: " (hold) ". It starts when that run is done."
                }
                @if data.user.kind == "human" {
                    div.row {
                        button.btn data-variant="outline" type="button" data-action="override-hold" data-run-id=(run.id) {
                            "Run anyway"
                        }
                    }
                }
            }
            @if run.status == RunStatus::Interrupted {
                p.hint {
                    "Interrupted: the server stopped or crashed while this run was active, "
                    "so it did not finish. The process may have changed things before that."
                }
            }
            (outcome_evidence(run))
            dl.facts {
                dt { "Agent" }
                dd { a href={ "/agents/" (run.agent_id) } { (run.agent) } }
                dt { "Issue" }
                dd { a href={ "/p/" (key) "/" (run.issue_number) } { (run.issue) } }
                dt { "Started because" }
                dd {
                    (run.reason.as_str())
                    @if run.edited { " (message edited by a person)" }
                }
                @if let Some(source) = &run.template_source {
                    dt { "Message written from" }
                    dd { (source.replace('_', " ")) }
                }
                dt { "Created" }
                dd { (run_time("", Some(run.created))) }
                @if let Some(at) = run.queued_at {
                    dt { "Queued" }
                    dd { (run_time("", Some(at))) }
                }
                @if run.started.is_some() {
                    dt { "Started" }
                    dd { (run_time("", run.started)) }
                }
                @if run.finished.is_some() {
                    dt { "Finished" }
                    dd { (run_time("", run.finished)) }
                }
                @if let Some(code) = run.exit_code {
                    dt { "Exit code" }
                    dd { (code) }
                }
                @if let Some(error) = &run.error {
                    dt { "Error" }
                    dd { (error) }
                }
                @if let Some(limit) = run.budget_stop {
                    dt { "Stopped by" }
                    dd { "the agent's " (limit.as_str()) " budget limit" }
                }
                @if run.limit_hit {
                    dt { "Usage limit" }
                    dd {
                        "the model provider's usage limit was reached"
                        @if let Some(reset) = run.limit_reset_at {
                            "; it resets " (run_time("", Some(reset)))
                        }
                    }
                }
                @if run.context_id.is_some() || run.context_name.is_some() {
                    dt { "Context" }
                    dd {
                        @if let Some(name) = &run.context_name { strong { (name) } ", " }
                        @if let Some(reason) = &run.context_reason { "chosen: " (reason) "; " }
                        @if run.context_resumed { "continued a saved session" }
                        @else { "started a fresh session" }
                        @if let Some(note) = &run.context_note { ": " (note) }
                    }
                }
                @if let Some(ms) = run.duration_ms {
                    dt { "Duration" }
                    dd { (duration_text(ms)) }
                }
                @if run.finished.is_some() {
                    dt { "Tokens" }
                    dd {
                        @if let Some(tokens) = tokens_text(run.input_tokens, run.output_tokens) {
                            (tokens)
                        } @else { "not reported" }
                    }
                    dt { "Cost" }
                    dd {
                        @if let Some(cost) = run.cost_micros { (cost_text(cost)) } @else { "not reported" }
                    }
                }
                dt { "Working copy" }
                dd {
                    (worktree_chip(run))
                    @if run.worktree_state == WorktreeState::None {
                        (worktree_text(run))
                    }
                }
                @if let Some(branch) = &run.branch {
                    dt { "Branch" }
                    dd { code.branch { (branch) } }
                }
                @if let Some(path) = &run.worktree_path {
                    dt { "Folder" }
                    dd { code.path { (path) } }
                }
                @if let Some(base) = &run.base_ref {
                    dt { "Started from" }
                    dd {
                        code { (base) }
                        @if let Some(commit) = &run.base_commit {
                            " at " code { (short_sha(commit)) }
                        }
                    }
                }
                @if run.has_changes {
                    dt { "Changes" }
                    dd {
                        (run.changed_files) " changed files, "
                        (run.ahead) " commits ahead"
                    }
                }
                @if let Some(note) = &run.worktree_note {
                    dt { "Working copy note" }
                    dd { (note) }
                }
            }
            @if let Some(files) = &run.changed_paths {
                section #changed-files aria-labelledby="changed-files-heading" {
                    h2 #changed-files-heading { "Changed files" }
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
                (merge_hint(run.id, branch, run.base_ref.as_deref()))
            }
            h2 { "First message" }
            @if run.status == RunStatus::Queued && data.detail.message.is_empty() {
                p.empty { "It is written when the run starts, from the issue as it is then." }
            } @else {
                pre.run-text { (data.detail.message) }
            }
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
        section.run-output id=(id) aria-labelledby={ (id) "-heading" }
            data-run-id=[run_id] data-active=(active) hidden[run.is_none()] {
            div.output-head {
                h2 id={ (id) "-heading" } { "Output" }
                span.meta data-role="state" role="status" {}
                label.output-follow data-role="follow-label" hidden {
                    input.input type="checkbox" data-role="follow" checked;
                    " Follow"
                }
                label.output-follow data-role="raw-label" hidden {
                    input.input type="checkbox" data-role="raw";
                    " Raw output"
                }
                a.output-download data-role="download" href=[run_id.map(|n| format!("/api/v1/runs/{n}/transcript.txt?download=1"))] {
                    "Download"
                }
            }
            @if run.is_some_and(|r| r.output_truncated) {
                p.hint { "Only the last part of the output is shown until the full transcript loads." }
            }
            p.empty data-role="empty" hidden[!tail.is_empty()] {
                @if active {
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
            pre.run-text.transcript data-role="view" tabindex="0" hidden[tail.is_empty()] { (tail) }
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
            article.page {
                nav.crumbs aria-label="Breadcrumb" {
                    a href={ "/p/" (key) } { (data.project.name) }
                    " / "
                    a href={ "/p/" (key) "/" (run.issue_number) } { (run.issue) }
                    " / "
                    span { "Run " (run.id) }
                }
                div.issue-head {
                    h1 { "Run " (run.id) }
                }
                p.field-msg #page-msg role="alert" {}
                @if let Some(step) = &run.workflow_step {
                    p.meta #started-by {
                        @if let Some(name) = &step.workflow {
                            "Started by workflow " (name)
                        } @else {
                            "Started by a deleted workflow"
                        }
                        ": node " (step.node)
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
                    "Created by workflow " (name) ", node " (node)
                } @else {
                    "Created by a deleted workflow, node " (node)
                }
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
            @if data.areas.areas.is_empty() {
                a href="#areas" { "not declared" }
            } @else {
                @for (index, area) in data.areas.areas.iter().enumerate() {
                    @if index > 0 { ", " }
                    @if let Some(entry) = data.areas.names.iter().find(|n| n.name == *area) {
                        code title=(entry.prefixes.join(", ")) { (area) }
                    } @else {
                        code { (area) }
                    }
                }
            }
        }
        @if !data.areas.unknown.is_empty() {
            p.blocked-note #touches-unknown role="status" {
                strong { "Warning: " }
                (data.areas.unknown.join(", "))
                " is not in the project's named areas, so it counts as touching everything."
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
            button.btn data-variant="outline" type="button" data-action="edit-card" aria-controls="card-edit" {
                "Edit"
                span.sr-only { " title and description" }
            }
        }
        div.card-edit #card-edit hidden {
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
                        button.btn data-variant="outline" type="button" data-action="unarchive" { "Restore" }
                    } @else {
                        button.btn.danger data-variant="outline" type="button" data-action="archive" { "Archive" }
                    }
                }
                p.field-msg #page-msg role="alert" {}
                (workflow_confirmations(data))
                (workflow_limits(data))
                div.issue-grid {
                    div.issue-main {
                        (card_text(issue))
                        (original_section(data))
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
                        (links_section(&data.detail.links, issue.blocked, key, &lookup))
                        (served_section(&data.detail.serves, key))
                        (areas_section(&data.areas))
                        (documents_section(&data.detail.documents, key))
                        (runs_list(key, &data.runs, &data.usage))
                        (output_panel("issue-output", None, ""))
                        (comments_list(&data.comments, &data.user))
                        (activity_list(&data.activity, &lookup))
                    }
                    aside.issue-side aria-label="Fields" {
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
                            label for="f-assignee" { "Assignee" }
                            select.select #f-assignee data-field="assignee_id" {
                                option value="" selected[issue.assignee_id.is_none()] { "Unassigned" }
                                @for user in data.users.iter().filter(|u| !u.disabled || Some(u.id) == issue.assignee_id) {
                                    option value=(user.id) selected[Some(user.id) == issue.assignee_id] {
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
                                        " (" (initiative.status.as_str()) ")"
                                    }
                                }
                            }
                            p.field-msg role="alert" {}
                        }
                        div.field {
                            label for="f-parent" { "Parent issue number" }
                            input.input #f-parent data-field="parent" type="number" min="1" inputmode="numeric"
                                value=[issue.parent];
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
