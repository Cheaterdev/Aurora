//! The "Inbox" page and the count beside it in the navigation: every open
//! decision that waits for a person, in three cards by what is asked of them,
//! with the buttons that settle each one; the items put aside until a later
//! day; and what was recently done from here. The actions are plain forms (see
//! `inbox_actions`).

use std::future::Future;

use aurora_store::asked::{self, Open};
use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::inbox::{Item, Kind, Signal};
use aurora_store::inbox_triage::{self, Entry, Triaged};
use aurora_store::{Store, now_millis, projects};
use axum::Extension;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use maud::{Markup, html};
use serde::Deserialize;

use super::contexts::fresh_request_id;
use super::forms::flash;
use super::ideas_view::sentence;
use super::runs_view::filter_picker;
use super::team_picker::{self, Pick, Teams};
use super::time::{utc_iso, when_tag};
use super::view::{Frame, layout};
use super::{html_response, listing, no_store, question, shell};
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

/// What the item's second line says about its kind, its icon and the colour of
/// its tile.
pub(super) fn kind_parts(kind: Kind) -> (&'static str, &'static str, usize) {
    match kind {
        Kind::Confirmation => ("finished", listing::ICON_HAND, 2),
        Kind::NeedsPerson => ("needs a person", listing::ICON_QUESTION, 0),
        Kind::CoordinatorQuestion => ("the coordinator asks", listing::ICON_QUESTION, 0),
        Kind::CoordinatorProposal => ("proposed by the coordinator", listing::ICON_IDEA, 4),
        Kind::RunFailed => ("run did not finish", listing::ICON_WARN, 3),
        Kind::CheckFailed => ("did not pass its check", listing::ICON_WARN, 3),
        Kind::ReviewRequest => ("to review", listing::ICON_EYE, 5),
        Kind::ValidationFailed => ("tests failed", listing::ICON_WARN, 3),
        Kind::OutsidePaths => ("changed files outside its area", listing::ICON_FOLDERS, 3),
        Kind::LinkConfirmation => ("workflow asks to go on", listing::ICON_FLOW, 2),
        Kind::WorkflowLimit => ("workflow stopped at its limit", listing::ICON_FLOW, 3),
        Kind::Held => ("on hold", listing::ICON_PAUSE, 1),
        Kind::IdeaQuestions => ("planning asks", listing::ICON_IDEA, 4),
        Kind::IdeaBreakdown => ("plan proposed", listing::ICON_IDEA, 4),
    }
}

/// The cards of the page: what is asked of the person.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Group {
    Questions,
    Decisions,
    Stopped,
}

impl Group {
    const ALL: [Group; 3] = [Group::Questions, Group::Decisions, Group::Stopped];

    fn of(kind: Kind) -> Group {
        match kind {
            Kind::NeedsPerson | Kind::CoordinatorQuestion | Kind::IdeaQuestions => Group::Questions,
            Kind::Confirmation
            | Kind::CoordinatorProposal
            | Kind::ReviewRequest
            | Kind::LinkConfirmation
            | Kind::IdeaBreakdown => Group::Decisions,
            Kind::RunFailed
            | Kind::CheckFailed
            | Kind::ValidationFailed
            | Kind::OutsidePaths
            | Kind::WorkflowLimit
            | Kind::Held => Group::Stopped,
        }
    }

    fn parts(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Group::Questions => (
                "questions",
                "Questions for you",
                "An answer starts the team again",
            ),
            Group::Decisions => (
                "decisions",
                "Ready for your decision",
                "The work is done or proposed",
            ),
            Group::Stopped => ("stopped", "Stopped", "Will not go on by itself"),
        }
    }
}

#[derive(Deserialize, Default)]
pub(super) struct Params {
    project: Option<String>,
    /// What a form just did, for the notice.
    done: Option<String>,
    /// The card an answer started nothing on, as `KEY-n`.
    card: Option<String>,
}

impl Params {
    /// The filter a form carried back.
    pub(super) fn new(project: &str) -> Params {
        Params {
            project: Some(project.to_string()),
            done: None,
            card: None,
        }
    }
}

struct Data {
    user: User,
    /// Every project: key and name.
    projects: Vec<(String, String)>,
    /// Every item waiting now, before filtering.
    all: usize,
    /// The key of the only project shown.
    project: Option<String>,
    /// The items the filter keeps that wait now, in the inbox's order.
    items: Vec<Triaged>,
    /// The items the filter keeps that are put aside, in the inbox's order.
    deferred: Vec<Triaged>,
    /// The human teams an item can be given to.
    teams: Teams,
    history: Vec<Entry>,
    /// The open questions behind items that need a person, by project and
    /// card number.
    questions: Vec<(String, i64, Open)>,
    notice: Option<&'static str>,
    stuck: Option<(String, i64)>,
    error: Option<String>,
    now: i64,
}

impl Data {
    /// The question a `needs_person` signal is about.
    fn question(&self, item: &Item, signal: &Signal) -> Option<&Open> {
        self.questions
            .iter()
            .find(|(project, number, open)| {
                *project == item.project
                    && *number == item.number
                    && signal.kind == Kind::NeedsPerson
                    && signal.run_id == Some(open.run_id)
            })
            .map(|(_, _, open)| open)
    }
}

/// `done` after an answer that started no run.
pub(super) const NOTHING_STARTED: &str = "answered_waiting";

/// The card named by `KEY-n`, when it is one.
fn named_card(text: &str) -> Option<(String, i64)> {
    let (key, number) = text.rsplit_once('-')?;
    Some((key.to_string(), number.parse().ok()?))
}

/// Says which button goes on with an answered card nothing was started for.
fn not_started(card: Option<&(String, i64)>) -> Markup {
    html! {
        @if let Some((key, number)) = card {
            div.alert.flash role="status" {
                section {
                    "Answered: your comment is on the card, but no run was started. Open "
                    a href={ "/p/" (key) "/" (number) } { (key) "-" (number) }
                    " and press Start a run to go on."
                }
            }
        }
    }
}

/// The sentence after a form, by what it did.
fn notice(done: &str) -> Option<&'static str> {
    Some(match done {
        "confirmed" => "Confirmed: the card is completed.",
        "sent_back" => "Sent back: your reason is on the card.",
        "answered" => "Answered: your comment is on the card and a team goes on with it.",
        "tried_again" => "Started again: the team goes on with the card.",
        "link_confirmed" => "The workflow goes on.",
        "link_rejected" => "The workflow does not take this step.",
        "dismissed" => "Dismissed. The card stays as it is.",
        "run_dismissed" => "Dismissed. The card stays as it is.",
        "question_answered" => "The question is answered.",
        "breakdown_accepted" => "The breakdown is accepted.",
        "breakdown_refused" => "The breakdown is refused and goes back to planning.",
        "proposal_accepted" => "Accepted: the proposed card is in the backlog.",
        "proposal_refused" => "Refused: the proposed card is canceled.",
        "assigned" => "Given to the person you chose.",
        "unassigned" => "It is given to nobody now.",
        "deferred" => "Put aside until the day you chose.",
        "undeferred" => "Back in the list.",
        _ => return None,
    })
}

/// `YYYY-MM-DD` of an instant, UTC.
fn day_text(millis: i64) -> String {
    utc_iso(millis).chars().take(10).collect()
}

/// The start of the Monday after `now`, UTC.
fn next_monday(now: i64) -> i64 {
    let day = now.div_euclid(DAY_MILLIS);
    // Day 0, 1970-01-01, was a Thursday.
    (day + 7 - (day + 3).rem_euclid(7)) * DAY_MILLIS
}

/// A reason from the store as a sentence of its own.
fn full_sentence(text: &str) -> String {
    let mut text = sentence(text.trim());
    if !text.ends_with(['.', '!', '?', ':', '\u{2026}']) {
        text.push('.');
    }
    text
}

/// The fields every form about an item carries.
fn item_fields(data: &Data, item: &Item) -> Markup {
    html! {
        input type="hidden" name="project" value=(item.project);
        input type="hidden" name="subject" value=(item.subject.as_str());
        input type="hidden" name="number" value=(item.number);
        input type="hidden" name="filter_project" value=(data.project.as_deref().unwrap_or(""));
        input type="hidden" name="request_id" value=(fresh_request_id());
    }
}

/// An item's id in the page, for the ids of its parts.
fn dom_id(item: &Item) -> String {
    format!(
        "inbox-{}-{}-{}",
        item.project,
        item.subject.as_str(),
        item.number
    )
}

/// What an action is about besides the item: a hidden field.
fn about(name: &str, value: i64) -> Markup {
    html! { input type="hidden" name=(name) value=(value); }
}

/// One button that posts an action without words.
fn button_form(
    data: &Data,
    item: &Item,
    action: &str,
    extra: Markup,
    variant: &str,
    text: &str,
) -> Markup {
    html! {
        form method="post" action="/inbox/act" data-busy="Working\u{2026}" {
            (item_fields(data, item))
            input type="hidden" name="action" value=(action);
            (extra)
            button.btn data-variant=(variant) data-size="sm" type="submit" {
                (text) span.sr-only { " " (item.label) }
            }
        }
    }
}

/// A button that only opens the place where the item is settled.
fn open_button(item: &Item, href: &str, text: &str) -> Markup {
    html! {
        a.btn data-variant="outline" data-size="sm" href=(href) {
            (text) span.sr-only { " " (item.label) }
        }
    }
}

/// Why a person is needed, in a sentence or two.
fn said(data: &Data, item: &Item, signal: &Signal) -> Markup {
    if let Some(open) = data.question(item, signal) {
        return html! {
            p.inbox-text { (open.question) }
            @if open.refused > 0 {
                p.meta {
                    a href={ "/p/" (item.project) "/runs/" (open.run_id) } {
                        "It was not allowed to do "
                        (listing::count(open.refused, "thing", "things")) " itself"
                    }
                }
            }
        };
    }
    let next = match signal.kind {
        Kind::CheckFailed => " Add a task for what is missing, or complete the card yourself.",
        Kind::ValidationFailed => " It leaves the inbox when a later run passes.",
        Kind::Held => " Remove the label on the card to let the workflow take it.",
        _ => "",
    };
    let reason = match signal.kind {
        Kind::Confirmation => signal
            .reason
            .strip_prefix("ready for confirmation: ")
            .unwrap_or(&signal.reason),
        // The line above already says who proposes it.
        Kind::CoordinatorProposal => &signal.blocks,
        _ => &signal.reason,
    };
    html! { p.inbox-text { (full_sentence(reason)) (next) } }
}

/// The buttons that settle a signal, the main one last, or that open the place
/// where it is settled.
fn buttons(data: &Data, item: &Item, signal: &Signal) -> Markup {
    let send = |action, extra, variant, text| button_form(data, item, action, extra, variant, text);
    let changes = format!("{}/changes", item.link);
    match signal.kind {
        Kind::Confirmation => html! {
            button.btn data-variant="outline" data-size="sm" type="button" data-action="inbox-words"
                aria-expanded="false" aria-controls={ (dom_id(item)) "-back" } {
                "Send back" span.sr-only { " " (item.label) }
            }
            (send("confirm", html! {}, "primary", "Confirm"))
        },
        Kind::CoordinatorQuestion => open_button(item, &item.link, "Decide on the card"),
        Kind::CoordinatorProposal => html! {
            (send("refuse_proposal", html! {}, "outline", "Refuse"))
            (send("accept_proposal", html! {}, "primary", "Accept"))
        },
        Kind::RunFailed => html! {
            @if let Some(run) = signal.run_id {
                (send("try_again", about("run", run), "primary", "Try again"))
            }
        },
        Kind::CheckFailed => open_button(item, &item.link, "See what is missing"),
        Kind::ReviewRequest => {
            open_button(item, signal.link.as_deref().unwrap_or(&item.link), "Review")
        }
        Kind::ValidationFailed => open_button(item, &changes, "See the tests"),
        Kind::OutsidePaths => open_button(
            item,
            &format!("{changes}#change-integration"),
            "Look at the files",
        ),
        Kind::LinkConfirmation => html! {
            @if let Some(firing) = signal.firing_id {
                (send("reject_link", about("firing", firing), "outline", "Stop here"))
                (send("confirm_link", about("firing", firing), "primary", "Go on"))
            }
        },
        Kind::WorkflowLimit | Kind::Held => open_button(item, &item.link, "Open the card"),
        // Answered in place; the idea kinds are only in old history.
        Kind::NeedsPerson | Kind::IdeaQuestions | Kind::IdeaBreakdown => html! {},
    }
}

/// The forms under the text: an answer, or why the work is sent back.
fn words(data: &Data, item: &Item, signal: &Signal) -> Markup {
    let base = dom_id(item);
    match signal.kind {
        Kind::NeedsPerson => {
            let open = data.question(item, signal);
            let multiple = open.is_some_and(|open| open.multiple);
            let suggestions = open
                .map(|open| open.suggestions.as_slice())
                .unwrap_or_default();
            html! {
                @if multiple {
                    form.inbox-reply method="post" action="/inbox/act" data-busy="Working\u{2026}"
                        data-tick-or-type {
                        (item_fields(data, item))
                        input type="hidden" name="action" value="answer";
                        (question::ticks(suggestions))
                        label.sr-only for={ (base) "-answer" } { "Your own answer for " (item.label) }
                        input.input #{ (base) "-answer" } name="text" maxlength="20000"
                            autocomplete="off" placeholder="Add your own answer\u{2026}";
                        button.btn type="submit" data-size="sm" data-variant="primary" { "Send" }
                        p.field-msg role="alert" {}
                    }
                } @else if !suggestions.is_empty() {
                    form.inbox-reply method="post" action="/inbox/act" data-busy="Working\u{2026}" {
                        (item_fields(data, item))
                        input type="hidden" name="action" value="answer";
                        @for (at, suggestion) in suggestions.iter().enumerate() {
                            button.btn type="submit" name="text" value=(suggestion) data-size="sm"
                                data-variant=(if at == 0 { "primary" } else { "outline" }) {
                                (suggestion)
                            }
                        }
                    }
                }
                @if !multiple {
                    form.inbox-reply method="post" action="/inbox/act" data-busy="Working\u{2026}" {
                        (item_fields(data, item))
                        input type="hidden" name="action" value="answer";
                        label.sr-only for={ (base) "-answer" } { "Your answer for " (item.label) }
                        input.input #{ (base) "-answer" } name="text" required maxlength="20000"
                            autocomplete="off"
                            placeholder=(if suggestions.is_empty() { "Type your answer\u{2026}" }
                                else { "Or type another answer\u{2026}" });
                        button.btn type="submit" data-size="sm"
                            data-variant=(if suggestions.is_empty() { "primary" } else { "outline" }) {
                            "Send"
                        }
                    }
                }
            }
        }
        Kind::Confirmation => html! {
            form.inbox-reply #{ (base) "-back" } method="post" action="/inbox/act"
                data-busy="Working\u{2026}" hidden {
                (item_fields(data, item))
                input type="hidden" name="action" value="send_back";
                label.sr-only for={ (base) "-wrong" } { "What is still wrong with " (item.label) }
                input.input #{ (base) "-wrong" } name="text" required maxlength="20000"
                    autocomplete="off" placeholder="What is still wrong?";
                button.btn type="submit" data-size="sm" data-variant="primary" { "Send back" }
            }
        },
        _ => html! {},
    }
}

/// What the item's menu can dismiss: the action, and the field and number it
/// needs.
fn dismissal(signal: &Signal) -> Option<(&'static str, &'static str, i64)> {
    match signal.kind {
        Kind::NeedsPerson | Kind::RunFailed | Kind::CoordinatorQuestion => {
            signal.run_id.map(|run| ("dismiss_run", "run", run))
        }
        Kind::WorkflowLimit => signal.firing_id.map(|firing| ("dismiss", "firing", firing)),
        _ => None,
    }
}

/// The rest of what can be done with an item, in its menu. The forms stand
/// beside the menu, which may hold only its items.
fn menu(data: &Data, triaged: &Triaged) -> Markup {
    let item = &triaged.ranked.item;
    let base = dom_id(item);
    let defer = format!("{base}-defer");
    let run = item.signals.iter().find_map(|s| s.run_id);
    let gone: Vec<_> = item
        .signals
        .iter()
        .filter_map(|s| dismissal(s).map(|what| (s, what)))
        .collect();
    let held = triaged.assignee.as_ref().map(|p| p.id.to_string());
    let (tomorrow, monday) = (data.now + DAY_MILLIS, next_monday(data.now));
    html! {
        form #(defer) method="post" action="/inbox/defer" data-busy="" hidden {
            (item_fields(data, item))
        }
        @for (at, (_, (action, field, number))) in gone.iter().enumerate() {
            form id={ (base) "-dismiss-" (at) } method="post" action="/inbox/act" data-busy="" hidden {
                (item_fields(data, item))
                input type="hidden" name="action" value=(action);
                (about(field, *number))
            }
        }
        (listing::menu(&format!("{base}-menu"), &item.label, html! {
            @if let Some(run) = run {
                a role="menuitem" href={ "/p/" (item.project) "/runs/" (run) } {
                    (shell::icon(listing::ICON_LOG)) "Open the run"
                }
            }
            button role="menuitem" type="button" data-action="open-dialog" data-dialog="inbox-give"
                data-fill-project=(item.project) data-fill-subject=(item.subject.as_str())
                data-fill-number=(item.number) data-fill-assignee=(held.as_deref().unwrap_or("")) {
                (shell::icon(listing::ICON_PEOPLE)) "Give to someone\u{2026}"
            }
            hr role="separator";
            @if triaged.deferred_until.is_some() {
                button role="menuitem" type="submit" form=(defer) name="until" value="" {
                    (shell::icon(listing::ICON_ROTATE)) "Bring back now"
                }
            } @else {
                button role="menuitem" type="submit" form=(defer) name="until"
                    value=(day_text(tomorrow)) data-tomorrow {
                    (shell::icon(listing::ICON_CLOCK)) "Put aside until tomorrow"
                }
                @if day_text(monday) != day_text(tomorrow) {
                    button role="menuitem" type="submit" form=(defer) name="until"
                        value=(day_text(monday)) {
                        (shell::icon(listing::ICON_CLOCK)) "Put aside until Monday"
                    }
                }
                button role="menuitem" type="button" data-action="open-dialog" data-dialog="inbox-day"
                    data-fill-project=(item.project) data-fill-subject=(item.subject.as_str())
                    data-fill-number=(item.number) {
                    (shell::icon(listing::ICON_CLOCK)) "Pick a day\u{2026}"
                }
            }
            @if !gone.is_empty() { hr role="separator"; }
            @for (at, (signal, _)) in gone.iter().enumerate() {
                button role="menuitem" type="submit" form={ (base) "-dismiss-" (at) } {
                    (shell::icon(listing::ICON_CLOSE)) "Dismiss"
                    @if gone.len() > 1 { ": " (kind_parts(signal.kind).0) }
                }
            }
        }))
    }
}

/// An item: its most pressing signal with the buttons that settle it, then the
/// others below.
fn row(data: &Data, triaged: &Triaged) -> Markup {
    let ranked = &triaged.ranked;
    let item = &ranked.item;
    let (kind_words, icon, hue) = kind_parts(item.kind);
    let first = item.signals.first();
    let asks = first.and_then(|signal| data.question(item, signal));
    html! {
        li.inbox-row data-kind=(item.kind.as_str()) data-subject=(item.subject.as_str()) {
            (listing::tile(hue, icon))
            div.inbox-main {
                h3 { a href=(item.link) { (item.title) } }
                p.meta {
                    span.ident { (item.label) }
                    span {
                        @if let Some(open) = asks { (open.team) " asks" } @else { (kind_words) }
                    }
                    @if let Some(until) = triaged.deferred_until {
                        span { "comes back on " (day_text(until)) }
                    } @else {
                        span { (when_tag(item.since)) }
                    }
                    @if ranked.blocked_cards > 0 {
                        strong {
                            (listing::count(
                                usize::try_from(ranked.blocked_cards).unwrap_or(usize::MAX),
                                "card waits on it",
                                "cards wait on it",
                            ))
                        }
                    }
                    @if let Some(person) = &triaged.assignee {
                        span { "given to " (person.name) }
                    }
                }
                @if let Some(signal) = first {
                    (said(data, item, signal))
                    (words(data, item, signal))
                }
            }
            div.inbox-do {
                div.inbox-buttons {
                    @if let Some(signal) = first { (buttons(data, item, signal)) }
                }
                (menu(data, triaged))
            }
            @for signal in item.signals.iter().skip(1) {
                div.inbox-also {
                    p.meta {
                        span { "Also: " (kind_parts(signal.kind).0) }
                        span { (when_tag(signal.since)) }
                    }
                    (said(data, item, signal))
                    div.inbox-buttons { (buttons(data, item, signal)) }
                    (words(data, item, signal))
                }
            }
        }
    }
}

fn card(data: &Data, (id, title, about): (&str, &str, &str), items: &[&Triaged]) -> Markup {
    html! {
        section.card aria-labelledby={ "inbox-" (id) } {
            header {
                h2 id={ "inbox-" (id) } { (title) }
                span.badge data-variant="secondary" { (items.len()) }
                p.meta { (about) }
            }
            ul { @for triaged in items { (row(data, triaged)) } }
        }
    }
}

/// The picker that leaves one project; only where there is a choice.
fn project_filter(data: &Data) -> Markup {
    let mut options = vec![(String::new(), html! { "All" })];
    options.extend(
        data.projects
            .iter()
            .map(|(key, name)| (key.clone(), html! { span.ident { (key) } " " (name) })),
    );
    html! {
        @if data.projects.len() > 1 {
            // A choice reloads the list at once (the script sends the form).
            form.run-filters method="get" action="/inbox" data-autosubmit {
                (filter_picker("inbox-project", "project", "Project", &options,
                    data.project.as_deref().unwrap_or("")))
                button.sr-only type="submit" { "Show the project" }
            }
        }
    }
}

fn empty(icon: &str, title: &str, text: Markup) -> Markup {
    html! {
        div.empty {
            header {
                figure { (shell::icon(icon)) }
                h2 { (title) }
                p { (text) }
            }
        }
    }
}

fn waiting_panel(data: &Data) -> Markup {
    if data.items.is_empty() {
        return if data.all > 0 {
            empty(
                listing::ICON_CHECK_ALL,
                "Nothing here needs you",
                html! { "Other projects have something for you. " a href="/inbox" { "Show all" } },
            )
        } else {
            empty(
                listing::ICON_CHECK_ALL,
                "Nothing needs you",
                html! { "Questions, finished work to confirm and work that stopped show up here." },
            )
        };
    }
    html! {
        @for group in Group::ALL {
            @let items: Vec<&Triaged> = data.items.iter()
                .filter(|t| Group::of(t.ranked.item.kind) == group).collect();
            @if !items.is_empty() { (card(data, group.parts(), &items)) }
        }
    }
}

fn aside_panel(data: &Data) -> Markup {
    let items: Vec<&Triaged> = data.deferred.iter().collect();
    if items.is_empty() {
        return empty(
            listing::ICON_CLOCK,
            "Nothing is put aside",
            html! { "Put an item aside from its menu and it comes back on the day you choose." },
        );
    }
    card(
        data,
        ("aside", "Put aside", "Each comes back on its day"),
        &items,
    )
}

/// One history line: who did what to which item, and when.
fn history_line(entry: &Entry) -> Markup {
    let (verb, joiner) = match entry.action.as_str() {
        "confirmed" => ("confirmed", ""),
        "sent_back" => ("sent back", ": "),
        "answered" => ("answered on", ": "),
        "tried_again" => ("started another try of", ""),
        "link_confirmed" => ("let the workflow go on with", ""),
        "link_rejected" => ("stopped the workflow on", ""),
        "dismissed" => ("dismissed a workflow stop on", ""),
        "run_dismissed" => ("dismissed a run on", ""),
        "question_answered" => ("answered a question on", ": "),
        "breakdown_accepted" => ("accepted the breakdown of", ""),
        "breakdown_refused" => ("refused the breakdown of", ": "),
        "proposal_accepted" => ("accepted the proposed card", ""),
        "proposal_refused" => ("refused the proposed card", ""),
        "assigned" => ("gave", " to "),
        "unassigned" => ("took the person off", ""),
        "deferred" => ("put aside", " until "),
        "undeferred" => ("brought back", ""),
        other => (other, ": "),
    };
    html! {
        li.inbox-done {
            p {
                (entry.actor) " " (verb) " " a href=(entry.link) { (entry.label) }
                @if !entry.detail.is_empty() && !joiner.is_empty() { (joiner) (entry.detail) }
            }
            span.meta { (when_tag(entry.time)) }
        }
    }
}

fn done_panel(data: &Data) -> Markup {
    if data.history.is_empty() {
        return empty(
            listing::ICON_CHECK_ALL,
            "Nothing done yet",
            html! { "What you answer and decide here is listed for later." },
        );
    }
    html! {
        section.card aria-label="Done from the inbox" {
            ul { @for entry in &data.history { (history_line(entry)) } }
        }
    }
}

/// A dialog about the item whose menu opened it; the script fills in which.
fn item_dialog(
    data: &Data,
    id: &str,
    action: &str,
    (title, about): (&str, &str),
    fields: Markup,
    submit: &str,
) -> Markup {
    html! {
        dialog.dialog id=(id) aria-labelledby={ (id) "-title" } aria-describedby={ (id) "-about" } {
            form method="post" action=(action) data-busy="Saving\u{2026}" {
                (listing::dialog_parts(id, title, about, html! {
                    section {
                        input type="hidden" name="project";
                        input type="hidden" name="subject";
                        input type="hidden" name="number";
                        input type="hidden" name="filter_project"
                            value=(data.project.as_deref().unwrap_or(""));
                        input type="hidden" name="request_id" value=(fresh_request_id());
                        div.field { (fields) }
                    }
                    footer {
                        (listing::cancel())
                        button.btn data-variant="primary" type="submit" { (submit) }
                    }
                }))
            }
        }
    }
}

fn dialogs(data: &Data) -> Markup {
    html! {
        (item_dialog(data, "inbox-give", "/inbox/assign",
            ("Give to someone", "It stays in everybody's inbox, with the name on it."),
            html! {
                label #inbox-give-to-label { "Person or team" }
                (team_picker::picker(&data.teams, &Pick {
                    id: "inbox-give-to",
                    name: "assignee",
                    field: None,
                    current: None,
                    none: "Nobody",
                }))
            },
            "Save"))
        (item_dialog(data, "inbox-day", "/inbox/defer",
            ("Put aside", "It leaves the list and comes back when the day starts (UTC)."),
            html! {
                label.label for="inbox-until" { "Until" }
                input.input #inbox-until type="date" name="until" required
                    min=(day_text(data.now + DAY_MILLIS));
            },
            "Put aside"))
    }
}

fn view(data: &Data) -> Markup {
    let mut frame = Frame::new("Inbox", "inbox");
    frame.user = Some(&data.user);
    let summary = html! {
        @if data.all == 0 {
            "Nothing needs you"
        } @else {
            (listing::count(data.all, "thing needs you", "things need you"))
        }
    };
    let tabs = [
        ("waiting", "Waiting", data.items.len(), waiting_panel(data)),
        ("aside", "Put aside", data.deferred.len(), aside_panel(data)),
        ("done", "Done", 0, done_panel(data)),
    ];
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.cards-page.inbox-page #list-page {
                (listing::head("Inbox", Some(summary), project_filter(data)))
                (flash(data.notice, data.error.as_deref()))
                (not_started(data.stuck.as_ref()))
                div.tabs {
                    nav role="tablist" aria-orientation="horizontal" data-variant="line" aria-label="Inbox" {
                        @for (at, (id, words, count, _)) in tabs.iter().enumerate() {
                            button type="button" role="tab" id={ "tab-" (id) }
                                aria-controls={ "panel-" (id) } aria-selected=((at == 0).to_string())
                                tabindex=(if at == 0 { "0" } else { "-1" }) {
                                (words)
                                @if *count > 0 { " " span.badge data-variant="secondary" { (count) } }
                            }
                        }
                    }
                    @for (at, (id, _, _, panel)) in tabs.iter().enumerate() {
                        div role="tabpanel" id={ "panel-" (id) } aria-labelledby={ "tab-" (id) }
                            tabindex="-1" hidden[at != 0] { (panel) }
                    }
                }
                (dialogs(data))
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
    let project = params
        .project
        .as_ref()
        .map(|key| key.trim().to_string())
        .filter(|key| !key.is_empty());
    let done = params.done.as_deref().and_then(notice);
    let stuck = params
        .card
        .as_deref()
        .filter(|_| params.done.as_deref() == Some(NOTHING_STARTED))
        .and_then(named_card);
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
            let count = all.iter().filter(|t| t.deferred_until.is_none()).count();
            let (deferred, items): (Vec<Triaged>, Vec<Triaged>) = all
                .into_iter()
                .filter(|t| project.as_ref().is_none_or(|p| *p == t.ranked.item.project))
                .partition(|t| t.deferred_until.is_some());
            let mut questions = Vec::new();
            for triaged in items.iter().chain(&deferred) {
                let item = &triaged.ranked.item;
                if item.has_signal(Kind::NeedsPerson)
                    && let Some(open) = asked::open(c, &item.project, item.number)?
                {
                    questions.push((item.project.clone(), item.number, open));
                }
            }
            let teams = Teams::of_people(c)?;
            Ok(Data {
                user: store_auth::get_user(c, id)?,
                projects,
                all: count,
                project,
                items,
                deferred,
                teams,
                history: inbox_triage::history(c, HISTORY_SHOWN)?,
                questions,
                notice: done,
                stuck,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monday_is_always_the_next_one() {
        // 2027-01-02 is a Saturday, 2027-01-04 a Monday.
        let saturday = 20_820 * DAY_MILLIS;
        assert_eq!(day_text(saturday), "2027-01-02");
        assert_eq!(day_text(next_monday(saturday)), "2027-01-04");
        assert_eq!(day_text(next_monday(saturday + DAY_MILLIS)), "2027-01-04");
        assert_eq!(
            day_text(next_monday(saturday + 2 * DAY_MILLIS + 5)),
            "2027-01-11"
        );
    }

    #[test]
    fn a_reason_reads_as_a_sentence() {
        assert_eq!(full_sentence("the run failed"), "The run failed.");
        assert_eq!(full_sentence("which one?"), "Which one?");
    }
}
