//! The "Inbox" page and the count beside it in the navigation: every open
//! decision that waits for a person, grouped by project and kind, with the
//! actions that settle each one, who it is given to, the items put aside until
//! a later day and what was recently done from here. The filters and the
//! actions are plain forms (see `inbox_actions`), so the page works without
//! the script.

use std::collections::HashMap;
use std::future::Future;

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::ideas::{self, RequirementKind, RequirementStatus};
use aurora_store::inbox::{Kind, Ranked, Signal, SubjectKind};
use aurora_store::inbox_triage::{self, Entry, Triaged};
use aurora_store::{Store, idea_planning, now_millis, projects};
use axum::Extension;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use maud::{Markup, html};
use serde::Deserialize;

use super::contexts::fresh_request_id;
use super::forms::{empty_box, flash};
use super::team_picker::{self, Pick, Teams};
use super::time::{utc_iso, when_tag};
use super::view::{Frame, layout};
use super::{html_response, listing, no_store};
use crate::routes::ApiError;

/// How many history entries the page shows.
const HISTORY_SHOWN: i64 = 20;

const DAY_MILLIS: i64 = 86_400_000;

tokio::task_local! {
    static WAITING: i64;
}

/// The inbox count of the page being built.
pub(super) fn waiting() -> i64 {
    WAITING.try_with(|count| *count).unwrap_or_default()
}

/// Runs `page` with `count` as [`waiting`].
pub(super) async fn with<F: Future>(count: i64, page: F) -> F::Output {
    WAITING.scope(count, page).await
}

/// The kind's name, its group heading, its icon and its tile colour.
fn kind_parts(kind: Kind) -> (&'static str, &'static str, &'static str, usize) {
    match kind {
        Kind::Confirmation => ("Confirmation", "To confirm", listing::ICON_HAND, 2),
        Kind::NeedsPerson => (
            "Needs a person",
            "Runs that need a person",
            listing::ICON_AT,
            3,
        ),
        Kind::CoordinatorQuestion => (
            "Coordinator asks",
            "Questions from the coordinator",
            listing::ICON_QUESTION,
            3,
        ),
        Kind::CoordinatorProposal => (
            "Proposed card",
            "Cards the coordinator proposes",
            listing::ICON_IDEA,
            4,
        ),
        Kind::RunFailed => (
            "Run failed",
            "Runs that did not finish",
            listing::ICON_WARN,
            3,
        ),
        Kind::ReviewRequest => ("Review request", "Changes to review", listing::ICON_HAND, 5),
        Kind::ValidationFailed => (
            "Validation failed",
            "Failed validation runs",
            listing::ICON_WARN,
            6,
        ),
        Kind::OutsidePaths => (
            "Outside paths",
            "Changes outside their context's paths",
            listing::ICON_WARN,
            6,
        ),
        Kind::LinkConfirmation => (
            "Link to confirm",
            "Workflow links to confirm",
            listing::ICON_FLOW,
            2,
        ),
        Kind::WorkflowLimit => (
            "Workflow limit",
            "Workflows waiting at a limit",
            listing::ICON_WARN,
            6,
        ),
        Kind::Held => ("Held", "Held cards", listing::ICON_PAUSE, 1),
        Kind::IdeaQuestions => (
            "Planning questions",
            "Initiatives with open questions",
            listing::ICON_IDEA,
            4,
        ),
        Kind::IdeaBreakdown => (
            "Initiative breakdown",
            "Initiatives with a proposed breakdown",
            listing::ICON_IDEA,
            4,
        ),
    }
}

#[derive(Deserialize, Default)]
pub(super) struct Params {
    project: Option<String>,
    kind: Option<String>,
    /// What a form just did, for the notice.
    done: Option<String>,
}

impl Params {
    /// The filters a form carried back.
    pub(super) fn new(project: &str, kind: &str) -> Params {
        Params {
            project: Some(project.to_string()),
            kind: Some(kind.to_string()),
            done: None,
        }
    }
}

struct Filter {
    project: Option<String>,
    /// The text as given, so an unknown kind matches nothing rather than all.
    kind: Option<String>,
}

impl Filter {
    fn of(params: &Params) -> Filter {
        let given = |v: &Option<String>| {
            v.as_ref()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
        };
        Filter {
            project: given(&params.project),
            kind: given(&params.kind),
        }
    }

    fn is_empty(&self) -> bool {
        self.project.is_none() && self.kind.is_none()
    }

    fn keeps(&self, item: &Ranked) -> bool {
        self.project
            .as_ref()
            .is_none_or(|p| *p == item.item.project)
            && self
                .kind
                .as_ref()
                .is_none_or(|k| Kind::parse(k).is_some_and(|k| item.item.has_signal(k)))
    }
}

/// What the actions on an idea need: its open questions, the proposal that
/// waits and whether this person may decide on it.
#[derive(Default)]
struct IdeaParts {
    questions: Vec<(i64, String)>,
    proposal: Option<i64>,
    may_approve: bool,
}

struct Data {
    user: User,
    /// Every project: key and name.
    projects: Vec<(String, String)>,
    /// Every item waiting now, before filtering.
    all: usize,
    /// Every item put aside, before filtering.
    all_deferred: usize,
    filter: Filter,
    /// The items the filter keeps that wait now, in the inbox's order.
    items: Vec<Triaged>,
    /// The items the filter keeps that are put aside, in the inbox's order.
    deferred: Vec<Triaged>,
    /// The human teams an item can be given to.
    teams: Teams,
    /// By project key and idea number.
    ideas: HashMap<(String, i64), IdeaParts>,
    history: Vec<Entry>,
    notice: Option<&'static str>,
    error: Option<String>,
    now: i64,
}

/// The sentence after a form, by what it did.
fn notice(done: &str) -> Option<&'static str> {
    Some(match done {
        "confirmed" => "Confirmed: the card is completed.",
        "sent_back" => "Sent back: your reason is on the card.",
        "answered" => "Answered: your comment is on the card.",
        "link_confirmed" => "The workflow link is confirmed.",
        "link_rejected" => "The workflow link is rejected.",
        "dismissed" => "The marker is dismissed.",
        "run_dismissed" => "The run is dismissed from the inbox.",
        "question_answered" => "The question is answered.",
        "breakdown_accepted" => "The breakdown is accepted.",
        "breakdown_refused" => "The breakdown is refused and goes back to planning.",
        "proposal_accepted" => "The proposed card is accepted and is in the backlog.",
        "proposal_refused" => "The proposed card is refused and canceled.",
        "assigned" => "Assigned.",
        "unassigned" => "No one is assigned now.",
        "deferred" => "Put aside until the day you chose.",
        "undeferred" => "Back in the list.",
        _ => return None,
    })
}

/// Where a signal's evidence is: its run, else the card or idea.
fn evidence(project: &str, item_link: &str, signal: &Signal) -> (String, String) {
    match signal.run_id {
        Some(run) => (format!("/p/{project}/runs/{run}"), format!("Run {run}")),
        None => (item_link.to_string(), "Open".to_string()),
    }
}

/// `YYYY-MM-DD` of an instant, UTC.
fn day_text(millis: i64) -> String {
    utc_iso(millis).chars().take(10).collect()
}

/// The fields every form about an item carries.
fn item_fields(item: &aurora_store::inbox::Item, filter: &Filter) -> Markup {
    html! {
        input type="hidden" name="project" value=(item.project);
        input type="hidden" name="subject" value=(item.subject.as_str());
        input type="hidden" name="number" value=(item.number);
        input type="hidden" name="filter_project" value=(filter.project.as_deref().unwrap_or(""));
        input type="hidden" name="filter_kind" value=(filter.kind.as_deref().unwrap_or(""));
        input type="hidden" name="request_id" value=(fresh_request_id());
    }
}

/// An item's id in the page, for the ids of its fields.
fn dom_id(item: &aurora_store::inbox::Item) -> String {
    format!(
        "inbox-{}-{}-{}",
        item.project,
        item.subject.as_str(),
        item.number
    )
}

/// One button that posts an action without words.
fn button_form(
    item: &aurora_store::inbox::Item,
    filter: &Filter,
    action: &str,
    extra: Markup,
    variant: &str,
    text: &str,
) -> Markup {
    html! {
        form.inbox-act method="post" action="/inbox/act" data-busy="Working\u{2026}" {
            (item_fields(item, filter))
            input type="hidden" name="action" value=(action);
            (extra)
            button.btn data-variant=(variant) data-size="sm" type="submit" {
                (text) span.sr-only { " " (item.label) }
            }
        }
    }
}

/// An action that needs a few words, folded until opened.
#[allow(clippy::too_many_arguments)]
fn text_form(
    item: &aurora_store::inbox::Item,
    filter: &Filter,
    action: &str,
    extra: Markup,
    id: &str,
    summary: &str,
    label: &str,
    button: &str,
) -> Markup {
    html! {
        details.inbox-more {
            summary { (summary) span.sr-only { " " (item.label) } }
            form.inline-form method="post" action="/inbox/act" data-busy="Working\u{2026}" {
                (item_fields(item, filter))
                input type="hidden" name="action" value=(action);
                (extra)
                label.label for=(id) { (label) }
                textarea.textarea #(id) name="text" rows="3" required maxlength="20000" {}
                div.row {
                    button.btn data-variant="outline" data-size="sm" type="submit" { (button) }
                }
            }
        }
    }
}

/// The actions that settle the item's signals, each once.
fn actions(data: &Data, item: &aurora_store::inbox::Item) -> Markup {
    let filter = &data.filter;
    let base = dom_id(item);
    let mut kinds: Vec<Kind> = item.signals.iter().map(|s| s.kind).collect();
    kinds.dedup();
    let idea = data.ideas.get(&(item.project.clone(), item.number));
    let hidden = |name: &str, value: i64| html! { input type="hidden" name=(name) value=(value); };
    html! {
        div.inbox-actions {
            @for kind in kinds {
                @match kind {
                    Kind::Confirmation => {
                        (button_form(item, filter, "confirm", html! {}, "primary", "Confirm"))
                        (text_form(item, filter, "send_back", html! {}, &format!("{base}-back"),
                            "Send back", "What is still wrong (added to the card as a comment)",
                            "Send back"))
                    }
                    Kind::NeedsPerson => {
                        (text_form(item, filter, "answer", html! {}, &format!("{base}-answer"),
                            "Answer", "Your answer (added to the card as a comment)",
                            "Post answer"))
                    }
                    Kind::CoordinatorQuestion => {
                        a.btn data-variant="primary" data-size="sm" href=(item.link) {
                            "Open the card" span.sr-only { " " (item.label) }
                        }
                        @for signal in item.signals.iter().filter(|s| s.kind == kind) {
                            @if let Some(run) = signal.run_id {
                                (button_form(item, filter, "dismiss_run", hidden("run", run),
                                    "outline", "Dismiss"))
                            }
                        }
                    }
                    Kind::CoordinatorProposal => {
                        (button_form(item, filter, "accept_proposal", html! {}, "primary", "Accept"))
                        (button_form(item, filter, "refuse_proposal", html! {}, "outline", "Refuse"))
                    }
                    Kind::RunFailed => {
                        @for signal in item.signals.iter().filter(|s| s.kind == kind) {
                            @if let Some(run) = signal.run_id {
                                (button_form(item, filter, "dismiss_run", hidden("run", run),
                                    "outline", "Dismiss"))
                            }
                        }
                    }
                    Kind::ReviewRequest => {
                        @for signal in item.signals.iter().filter(|s| s.kind == kind) {
                            @if let Some(link) = &signal.link {
                                a.btn data-variant="primary" data-size="sm" href=(link) {
                                    @if signal.review_id.is_some() {
                                        "Review the change"
                                    } @else {
                                        "Review the artifact"
                                    }
                                    span.sr-only { " " (item.label) }
                                }
                            }
                        }
                    }
                    Kind::ValidationFailed => {
                        p.hint { "It leaves the inbox when a later run of the definition passes." }
                    }
                    Kind::OutsidePaths => {
                        a.btn data-variant="primary" data-size="sm"
                            href={ (item.link) "/changes#change-integration" } {
                            "Look at the files" span.sr-only { " " (item.label) }
                        }
                    }
                    Kind::LinkConfirmation => {
                        @for signal in item.signals.iter().filter(|s| s.kind == kind) {
                            @if let Some(firing) = signal.firing_id {
                                (button_form(item, filter, "confirm_link", hidden("firing", firing),
                                    "primary", "Confirm link"))
                                (button_form(item, filter, "reject_link", hidden("firing", firing),
                                    "outline", "Reject link"))
                            }
                        }
                    }
                    Kind::WorkflowLimit => {
                        @for signal in item.signals.iter().filter(|s| s.kind == kind) {
                            @if let Some(firing) = signal.firing_id {
                                (button_form(item, filter, "dismiss", hidden("firing", firing),
                                    "outline", "Dismiss marker"))
                            }
                        }
                    }
                    Kind::Held => {
                        p.hint { "Remove the hold label on the card to let the workflow take it." }
                    }
                    Kind::IdeaQuestions => {
                        @if let Some(idea) = idea {
                            details.inbox-more {
                                summary {
                                    "Answer " (listing::count(idea.questions.len(), "question", "questions"))
                                    span.sr-only { " " (item.label) }
                                }
                                @for (id, question) in &idea.questions {
                                    @let field = format!("{base}-q{id}");
                                    form.inline-form method="post" action="/inbox/act" data-busy="Working\u{2026}" {
                                        (item_fields(item, filter))
                                        input type="hidden" name="action" value="answer_question";
                                        (hidden("question", *id))
                                        label.label for=(field) { (question) }
                                        textarea.textarea #(field) name="text" rows="2" maxlength="20000" {}
                                        div.row {
                                            button.btn data-variant="outline" data-size="sm" type="submit" { "Answer" }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    Kind::IdeaBreakdown => {
                        @match idea {
                            Some(IdeaParts { proposal: Some(proposal), may_approve: true, .. }) => {
                                (button_form(item, filter, "accept", hidden("proposal", *proposal),
                                    "primary", "Accept breakdown"))
                                (text_form(item, filter, "refuse", hidden("proposal", *proposal),
                                    &format!("{base}-refuse"), "Refuse",
                                    "Why (the initiative goes back to planning with it)", "Refuse breakdown"))
                            }
                            Some(IdeaParts { proposal: Some(_), .. }) => {
                                p.hint { "Only the owner or an approver of this project can accept or refuse the breakdown." }
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }
}

/// Who the item is given to and whether it is put aside, and the forms to
/// change both.
fn triage_panel(data: &Data, triaged: &Triaged) -> Markup {
    let item = &triaged.ranked.item;
    let filter = &data.filter;
    let base = dom_id(item);
    let id = format!("{base}-assignee");
    html! {
        details.inbox-more.inbox-triage {
            summary { "Assign or put aside" span.sr-only { " " (item.label) } }
            form.inline-form method="post" action="/inbox/assign" data-busy="Saving\u{2026}" {
                (item_fields(item, filter))
                div.field {
                    label id={ (id) "-label" } { "Team" }
                    (team_picker::picker(&data.teams, &Pick {
                        id: &id,
                        name: "assignee",
                        field: None,
                        current: triaged.assignee.as_ref().map(|p| (p.id, p.name.as_str())),
                        none: "No team",
                    }))
                }
                div.row {
                    button.btn data-variant="outline" data-size="sm" type="submit" { "Save" }
                }
            }
            @if let Some(until) = triaged.deferred_until {
                form.inline-form method="post" action="/inbox/defer" data-busy="Saving\u{2026}" {
                    (item_fields(item, filter))
                    input type="hidden" name="until" value="";
                    p.hint { "Put aside until " (day_text(until)) " (UTC)." }
                    div.row {
                        button.btn data-variant="outline" data-size="sm" type="submit" { "Bring back now" }
                    }
                }
            } @else {
                form.inline-form method="post" action="/inbox/defer" data-busy="Saving\u{2026}" {
                    (item_fields(item, filter))
                    label.label for={ (base) "-until" } { "Put aside until" }
                    input.input #{ (base) "-until" } type="date" name="until" required
                        min=(day_text(data.now + DAY_MILLIS));
                    p.hint { "It leaves the list and the count until that day starts (UTC)." }
                    div.row {
                        button.btn data-variant="outline" data-size="sm" type="submit" { "Put aside" }
                    }
                }
            }
        }
    }
}

fn row(data: &Data, triaged: &Triaged) -> Markup {
    let ranked = &triaged.ranked;
    let item = &ranked.item;
    let (word, _, icon, hue) = kind_parts(item.kind);
    let what = item.subject.as_str();
    let first = item.signals.first();
    // The heading opens the card or idea; a run is the evidence of its own.
    let extra_evidence = item.signals.len() > 1 || first.is_some_and(|s| s.run_id.is_some());
    html! {
        article.item.inbox-item data-variant="outline" data-kind=(item.kind.as_str())
            data-subject=(what) {
            figure { (listing::tile(hue, icon)) }
            section {
                h4 {
                    a href=(item.link) {
                        span.ident { (item.label) } " " (item.title)
                    }
                    span.badge data-variant="outline" { (word) }
                }
                p { (item.reason) }
                p.meta {
                    span { "Holds up: " (item.blocks) }
                    @if ranked.blocked_cards > 0 {
                        span.chip.chip-blocked {
                            (listing::count(
                                usize::try_from(ranked.blocked_cards).unwrap_or(usize::MAX),
                                "open card waits on it",
                                "open cards wait on it",
                            ))
                        }
                    }
                    @if let Some(person) = &triaged.assignee {
                        span.chip { "Assigned to " (person.name) }
                    }
                    @if let Some(until) = triaged.deferred_until {
                        span.chip { "Put aside until " (day_text(until)) }
                    }
                }
                @if extra_evidence {
                    ul.inbox-evidence aria-label={ "Evidence for " (item.label) } {
                        @for signal in &item.signals {
                            @let (href, text) = evidence(&item.project, &item.link, signal);
                            li {
                                span.badge data-variant="secondary" { (kind_parts(signal.kind).0) }
                                " " (signal.reason) " "
                                a href=(href) { (text) }
                                " "
                                span.meta { (when_tag(signal.since)) }
                            }
                        }
                    }
                }
                (actions(data, item))
                (triage_panel(data, triaged))
            }
            aside {
                span.meta { "Waiting since " (when_tag(item.since)) }
            }
        }
    }
}

/// The items of one project, by kind in the order of urgency. With a kind
/// chosen in the filter, every item is under that kind, which may be one of
/// its other signals.
fn project_group(
    data: &Data,
    key: &str,
    name: Option<&str>,
    items: &[&Triaged],
    chosen: Option<Kind>,
) -> Markup {
    let group_of = |t: &Triaged| chosen.unwrap_or(t.ranked.item.kind);
    let heading = format!("inbox-{key}");
    html! {
        section.inbox-project aria-labelledby=(heading) {
            h2 #(heading) {
                span.ident { (key) }
                @if let Some(name) = name { " " (name) }
                " "
                span.badge data-variant="secondary" {
                    (items.len()) span.sr-only { " waiting" }
                }
            }
            @for kind in Kind::ALL {
                @let of_kind: Vec<&&Triaged> = items.iter().filter(|t| group_of(t) == kind).collect();
                @if !of_kind.is_empty() {
                    @let id = format!("inbox-{key}-{}", kind.as_str());
                    section.inbox-kind aria-labelledby=(id) {
                        h3 #(id) { (kind_parts(kind).1) " (" (of_kind.len()) ")" }
                        div.item-group {
                            @for triaged in of_kind { (row(data, triaged)) }
                        }
                    }
                }
            }
        }
    }
}

fn filters(data: &Data) -> Markup {
    let filter = &data.filter;
    html! {
        form.search-filters.surface-list.inbox-filters method="get" action="/inbox" {
            div.field {
                label.label for="inbox-project" { "Project" }
                select.select #inbox-project name="project" {
                    option value="" selected[filter.project.is_none()] { "All projects" }
                    @for (key, name) in &data.projects {
                        option value=(key) selected[filter.project.as_deref() == Some(key.as_str())] {
                            (key) " " (name)
                        }
                    }
                }
            }
            div.field {
                label.label for="inbox-kind" { "Kind" }
                select.select #inbox-kind name="kind" {
                    option value="" selected[filter.kind.is_none()] { "Every kind" }
                    @for kind in Kind::ALL {
                        option value=(kind.as_str())
                            selected[filter.kind.as_deref() == Some(kind.as_str())] {
                            (kind_parts(kind).0)
                        }
                    }
                }
            }
            button.btn data-variant="primary" type="submit" { "Show" }
            @if !filter.is_empty() {
                a.btn data-variant="ghost" href="/inbox" { "Clear filters" }
            }
        }
    }
}

/// The items of every project, projects in key order; inside each, the items
/// keep the inbox's order.
fn groups(data: &Data, items: &[Triaged]) -> Markup {
    let mut keys: Vec<&str> = items
        .iter()
        .map(|t| t.ranked.item.project.as_str())
        .collect();
    keys.sort_unstable();
    keys.dedup();
    let name_of = |key: &str| {
        data.projects
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, name)| name.as_str())
    };
    let chosen = data.filter.kind.as_deref().and_then(Kind::parse);
    html! {
        @for key in keys {
            @let of_project: Vec<&Triaged> =
                items.iter().filter(|t| t.ranked.item.project == key).collect();
            (project_group(data, key, name_of(key), &of_project, chosen))
        }
    }
}

/// One history line: who did what to which item, and when.
fn history_line(entry: &Entry) -> Markup {
    let (verb, joiner) = match entry.action.as_str() {
        "confirmed" => ("confirmed", ""),
        "sent_back" => ("sent back", ": "),
        "answered" => ("answered on", ": "),
        "link_confirmed" => ("confirmed a workflow link on", ""),
        "link_rejected" => ("rejected a workflow link on", ""),
        "dismissed" => ("dismissed a workflow marker on", ""),
        "run_dismissed" => ("dismissed a failed run on", ""),
        "question_answered" => ("answered a question on", ": "),
        "breakdown_accepted" => ("accepted the breakdown of", ""),
        "breakdown_refused" => ("refused the breakdown of", ": "),
        "proposal_accepted" => ("accepted the proposed card", ""),
        "proposal_refused" => ("refused the proposed card", ""),
        "assigned" => ("assigned", " to "),
        "unassigned" => ("took the assignment off", ""),
        "deferred" => ("put aside", " until "),
        "undeferred" => ("brought back", ""),
        other => (other, ": "),
    };
    html! {
        li {
            span.meta { (when_tag(entry.time)) }
            " " (entry.actor) " " (verb) " "
            a href=(entry.link) { (entry.label) }
            @if !entry.detail.is_empty() && !joiner.is_empty() {
                (joiner) span.inbox-detail { (entry.detail) }
            }
        }
    }
}

fn view(data: &Data) -> Markup {
    let mut frame = Frame::new("Inbox", "inbox");
    frame.user = Some(&data.user);
    let summary = html! {
        @if data.all == 0 {
            "Decisions that wait for a person."
        } @else {
            (listing::count(data.all, "item waits", "items wait"))
            " · the one holding up the most open cards first, then the oldest"
        }
    };
    let anything = data.all + data.all_deferred > 0;
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.narrow-page.inbox-page #list-page {
                (listing::head("Inbox", Some(summary), html! {}))
                (flash(data.notice, data.error.as_deref()))
                @if !anything {
                    (empty_box(html! {
                        "Nothing waits for a person. Cards to confirm, runs that need an "
                        "answer, workflow stops, held cards and planned initiatives with "
                        "questions or a proposed breakdown show up here."
                    }))
                } @else {
                    (filters(data))
                    @if data.items.is_empty() && data.deferred.is_empty() {
                        div role="status" {
                            (empty_box(html! {
                                "Nothing matches these filters. "
                                a href="/inbox" { "Show everything" } "."
                            }))
                        }
                    } @else {
                        @if data.items.is_empty() {
                            (empty_box(html! { "Nothing waits now; every item here is put aside." }))
                        }
                        (groups(data, &data.items))
                        @if !data.deferred.is_empty() {
                            section.inbox-deferred aria-labelledby="inbox-deferred-h" {
                                h2 #inbox-deferred-h {
                                    "Put aside (" (data.deferred.len()) ")"
                                }
                                p.hint { "Each comes back to the list on its day, or now with \"Bring back now\"." }
                                (groups(data, &data.deferred))
                            }
                        }
                    }
                }
                @if !data.history.is_empty() {
                    section.inbox-history aria-labelledby="inbox-history-h" {
                        h2 #inbox-history-h { "Recently done from the inbox" }
                        ul { @for entry in &data.history { (history_line(entry)) } }
                    }
                }
            }
        },
    )
}

/// The page, with what a form just did or why it failed.
pub(super) async fn render(
    store: Store,
    principal: Principal,
    params: Params,
    error: Option<(StatusCode, String)>,
) -> Result<Response, ApiError> {
    let id = principal.user_id;
    let filter = Filter::of(&params);
    let done = params.done.as_deref().and_then(notice);
    let (status, error) = match error {
        Some((status, message)) => (status, Some(message)),
        None => (StatusCode::OK, None),
    };
    let data = store
        .read(move |c| {
            let now = now_millis();
            // Pages are for people, who may read every project.
            let all = inbox_triage::triaged(c, now, None, Some(id))?;
            let projects = projects::list_projects(c)?
                .into_iter()
                .map(|p| (p.key, p.name))
                .collect();
            let (deferred, waiting): (Vec<Triaged>, Vec<Triaged>) =
                all.into_iter().partition(|t| t.deferred_until.is_some());
            let (count, count_deferred) = (waiting.len(), deferred.len());
            let items: Vec<Triaged> = waiting
                .into_iter()
                .filter(|t| filter.keeps(&t.ranked))
                .collect();
            let deferred: Vec<Triaged> = deferred
                .into_iter()
                .filter(|t| filter.keeps(&t.ranked))
                .collect();
            let mut idea_parts = HashMap::new();
            for triaged in items.iter().chain(&deferred) {
                let item = &triaged.ranked.item;
                if item.subject != SubjectKind::Idea {
                    continue;
                }
                let detail = ideas::get_idea(c, &item.project, item.number)?;
                let questions = detail
                    .requirements
                    .iter()
                    .filter(|r| {
                        r.kind == RequirementKind::Question && r.status == RequirementStatus::Open
                    })
                    .map(|r| (r.id, r.text.clone()))
                    .collect();
                let proposal = idea_planning::current_proposal(c, &item.project, item.number)?
                    .filter(|p| p.accepted.is_none())
                    .map(|p| p.id);
                let may_approve = ideas::may_approve(c, &principal, detail.idea.project_id)?;
                idea_parts.insert(
                    (item.project.clone(), item.number),
                    IdeaParts {
                        questions,
                        proposal,
                        may_approve,
                    },
                );
            }
            let teams = Teams::of_people(c)?;
            Ok(Data {
                user: store_auth::get_user(c, id)?,
                projects,
                all: count,
                all_deferred: count_deferred,
                filter,
                items,
                deferred,
                teams,
                ideas: idea_parts,
                history: inbox_triage::history(c, HISTORY_SHOWN)?,
                notice: done,
                error,
                now,
            })
        })
        .await?;
    Ok(no_store(html_response(status, view(&data))))
}

pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Query(params): Query<Params>,
) -> Result<Response, ApiError> {
    render(store, principal, params, None).await
}
