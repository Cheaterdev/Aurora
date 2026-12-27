//! The page of one initiative: its stage with what comes next, its text,
//! requirements, issues, links and documents, and the dialogs that change
//! them. What only a planned initiative (an idea) has is in `ideas_view.rs`.
//!
//! The forms of an idea are plain posts (see `ideas.rs`); those of any other
//! initiative go through the script to the REST API.

use aurora_store::documents::DocumentSummary;
use aurora_store::idea_tracing::TaskState;
use aurora_store::ideas::{AuthorKind, LinkKind, RequirementKind, RequirementStatus};
use aurora_store::initiative_content::InitiativeRequirement;
use aurora_store::initiatives::{Health, Initiative, InitiativeStatus, Progress};
use aurora_store::issues::Issue;
use aurora_store::projects::StateType;
use maud::{Markup, html};

use super::data::InitiativeData;
use super::forms::{flash, label_text};
use super::ideas::{Draft, IdeaData, is_planned};
use super::ideas_view;
use super::runs_view::{ICON_CHECK, ICON_X};
use super::settings_parts::{card, quiet};
use super::time::when_tag;
use super::view::{
    NewIssue, health_key, health_text, may_change, new_document_dialog, new_issue_dialog,
    picker_at, picker_field, state_icon, status_items, waiting_chip,
};
use super::workflow_editor_view::ICON_BACK;
use super::{listing, shell};
use crate::markdown;

const EDIT: &str = "edit-initiative";
const REQUIREMENT: &str = "edit-requirement";
const LINK: &str = "link-initiative";
const DELETE: &str = "delete-initiative";
const HOW: &str = "initiative-how";
const ADD_ISSUES: &str = "add-issues";
const ADD_DOCUMENTS: &str = "add-documents";

pub(super) const NOT_YOURS: &str = "Only the owner or an approver of this project can do this.";

/// The line under the stages: who does what next.
pub(super) struct Next {
    pub hue: usize,
    pub icon: &'static str,
    pub title: String,
    pub text: Markup,
    pub action: Markup,
}

pub(super) fn open_dialog(dialog: &str, variant: &str, icon: Option<&str>, words: &str) -> Markup {
    html! {
        button.btn data-variant=(variant) type="button" data-action="open-dialog"
            data-dialog=(dialog) aria-controls=(dialog) {
            @if let Some(icon) = icon { (shell::icon(icon)) }
            (words)
        }
    }
}

/// The requirements that are questions nobody has answered.
fn open_questions(data: &InitiativeData) -> Vec<&InitiativeRequirement> {
    data.detail
        .requirements
        .iter()
        .filter(|r| r.kind == RequirementKind::Question && r.status == RequirementStatus::Open)
        .collect()
}

/// An answered question holds its answer below its text (see `ideas::answer`).
fn question_and_answer(text: &str) -> (&str, Option<&str>) {
    match text.split_once("\n\nAnswer: ") {
        Some((question, answer)) => (question, Some(answer)),
        None => (text, None),
    }
}

pub(super) fn kind_name(kind: RequirementKind) -> &'static str {
    match kind {
        RequirementKind::Must => "Must",
        RequirementKind::Should => "Should",
        RequirementKind::Question => "Question",
    }
}

pub(super) fn kind_mark(kind: RequirementKind) -> Markup {
    html! { span.ini-kind data-kind=(kind.as_str()) { (kind_name(kind)) } }
}

/// Whether the reader is offered the forms that change the text.
fn may_edit(data: &InitiativeData) -> bool {
    data.idea.as_ref().is_none_or(|idea| idea.may_edit)
}

// ---- adding issues and documents ----

/// The issues of the project that are not in this initiative.
fn other_issues(data: &InitiativeData) -> impl Iterator<Item = &Issue> {
    let own = data.detail.view.initiative.id;
    data.issues
        .iter()
        .filter(move |issue| issue.initiative_id != Some(own))
}

fn other_documents(data: &InitiativeData) -> impl Iterator<Item = &DocumentSummary> {
    data.documents
        .iter()
        .map(|(_, document)| document)
        .filter(|d| !data.detail.documents.iter().any(|linked| linked.id == d.id))
}

/// "New card" and "Add existing", each only when it has something to offer.
fn issue_buttons(data: &InitiativeData, first: &str, size: Option<&str>) -> Markup {
    let column = data
        .columns
        .iter()
        .find(|c| c.state_type != StateType::Idea)
        .filter(|_| !data.types.is_empty());
    html! {
        @if let Some(column) = column {
            button.btn data-variant=(first) data-size=[size] type="button" data-action="new-issue"
                data-column-id=(column.id) aria-controls="new-issue" {
                (shell::icon(listing::ICON_PLUS)) "New card"
            }
        }
        @if other_issues(data).next().is_some() {
            button.btn data-variant="outline" data-size=[size] type="button" data-action="open-dialog"
                data-dialog=(ADD_ISSUES) aria-controls=(ADD_ISSUES) { "Add existing" }
        }
    }
}

// ---- the stage ----

const TRACK: [&str; 4] = ["Sketch", "Planned", "In progress", "Done"];

/// Where the initiative stands on the track, and the icon and word there.
fn position(data: &InitiativeData) -> (usize, &'static str, &'static str) {
    let view = &data.detail.view;
    match view.initiative.status {
        InitiativeStatus::Proposed => (0, listing::ICON_EDIT, TRACK[0]),
        InitiativeStatus::Planned => (1, listing::ICON_LOG, TRACK[1]),
        InitiativeStatus::Active => (2, listing::ICON_PLAY, TRACK[2]),
        InitiativeStatus::Paused => (2, listing::ICON_PAUSE, "Paused"),
        InitiativeStatus::Completed => (3, ICON_CHECK, TRACK[3]),
        InitiativeStatus::Canceled => {
            // An accepted plan starts the work before any of its cards moves.
            let begun = if data.idea.is_some() {
                view.progress.total > 0
            } else {
                view.progress.total > view.progress.open
            };
            let at = if view.initiative.sketch {
                0
            } else if begun {
                2
            } else {
                1
            };
            let word = if data.idea.is_some() {
                "Dropped"
            } else {
                "Canceled"
            };
            (at, ICON_X, word)
        }
    }
}

fn track(data: &InitiativeData) -> Markup {
    let (at, icon, word) = position(data);
    let status = data.detail.view.initiative.status;
    let state = |n: usize| match n.cmp(&at) {
        std::cmp::Ordering::Less => "was",
        std::cmp::Ordering::Greater => "later",
        std::cmp::Ordering::Equal => match status {
            InitiativeStatus::Completed => "was",
            InitiativeStatus::Canceled | InitiativeStatus::Paused => "off",
            _ => "now",
        },
    };
    html! {
        ol.ini-track aria-label="Stage" {
            @for (n, name) in TRACK.iter().enumerate() {
                li data-state=(state(n)) aria-current=[(n == at).then_some("step")] {
                    span.ini-dot aria-hidden="true" {
                        @if n == at { (shell::icon(icon)) } @else if n < at { (shell::icon(ICON_CHECK)) }
                    }
                    @if n == at { strong { (word) } } @else { (name) }
                }
            }
        }
    }
}

fn status_button(initiative: &Initiative, status: InitiativeStatus, words: &str) -> Markup {
    html! {
        button.btn type="button" data-action="set-initiative-status"
            data-initiative-id=(initiative.id) data-status=(status.as_str()) { (words) }
    }
}

/// What comes next for an initiative without an agent-written plan.
fn next_step(data: &InitiativeData) -> Next {
    let view = &data.detail.view;
    let initiative = &view.initiative;
    let progress = &view.progress;
    let edited = initiative
        .approved_version
        .is_some_and(|approved| approved != initiative.version);
    let changeable = may_change(initiative, false, data.may_approve);
    let next = |hue, icon, title: &str, text: Markup, action: Markup| Next {
        hue,
        icon,
        title: title.to_string(),
        text,
        action,
    };
    let set = |status, words| {
        html! { @if changeable { (status_button(initiative, status, words)) } }
    };
    let sketch = initiative.status == InitiativeStatus::Proposed;
    if sketch || (edited && initiative.status != InitiativeStatus::Canceled) {
        let questions = open_questions(data).len();
        return next(
            4,
            listing::ICON_HAND,
            if sketch {
                "Next: approve this sketch"
            } else {
                "Next: approve the edits"
            },
            html! {
                @if sketch {
                    "Then it can be planned. You can still edit it before that."
                } @else {
                    "Version " (initiative.approved_version.unwrap_or_default())
                    " is approved. It has been edited since."
                }
                @if questions > 0 {
                    " " (listing::count(questions, "question is", "questions are"))
                    " still open; approving does not answer them."
                }
                @if !data.may_approve { " " (NOT_YOURS) }
            },
            html! {
                @if data.may_approve {
                    button.btn type="button" data-action="approve-initiative"
                        data-version=(initiative.version) { (shell::icon(ICON_CHECK)) "Approve" }
                }
            },
        );
    }
    match initiative.status {
        InitiativeStatus::Paused => next(
            2,
            listing::ICON_PAUSE,
            "Paused",
            html! { "Nothing is expected until it goes on." },
            set(InitiativeStatus::Active, "Continue"),
        ),
        InitiativeStatus::Completed => next(
            1,
            listing::ICON_CHECK_ALL,
            "Done",
            still_open(data).map_or_else(
                || html! { "Nothing is left to do." },
                |open| html! { "Still open: " (open) "." },
            ),
            html! {},
        ),
        InitiativeStatus::Canceled => next(
            6,
            listing::ICON_BAN,
            "Canceled",
            html! { "Nothing is left to do. The menu above opens it again." },
            html! {},
        ),
        _ if progress.total == 0 => next(
            0,
            listing::ICON_PLUS,
            "Next: add cards",
            html! { "Create one here, or add cards that exist already." },
            issue_buttons(data, "primary", None),
        ),
        _ if progress.done == progress.total => next(
            4,
            listing::ICON_HAND,
            "Next: mark it done",
            html! {
                "Every card is finished."
                @if let Some(open) = still_open(data) { " Still open: " (open) "." }
            },
            set(InitiativeStatus::Completed, "Mark done"),
        ),
        InitiativeStatus::Planned => next(
            0,
            listing::ICON_PLAY,
            "Next: start the work",
            html! { (progress.total - progress.done) " of its cards are not finished." },
            set(InitiativeStatus::Active, "Mark in progress"),
        ),
        _ => next(
            0,
            listing::ICON_PLAY,
            "Next: finish the cards",
            left(data),
            html! {},
        ),
    }
}

/// What is unfinished, as "1 issue, 2 requirements"; `None` when nothing is.
fn still_open(data: &InitiativeData) -> Option<String> {
    let progress = &data.detail.view.progress;
    let questions = open_questions(data).len();
    let requirements = data
        .detail
        .requirements
        .iter()
        .filter(|r| r.kind != RequirementKind::Question && r.status == RequirementStatus::Open)
        .count();
    let parts: Vec<String> = [
        (
            usize::try_from(progress.total - progress.done).unwrap_or(0),
            "card",
            "cards",
        ),
        (requirements, "requirement", "requirements"),
        (questions, "question", "questions"),
    ]
    .into_iter()
    .filter(|(n, ..)| *n > 0)
    .map(|(n, one, many)| listing::count(n, one, many))
    .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// "2 in progress, 1 not started."
pub(super) fn left(data: &InitiativeData) -> Markup {
    let progress = &data.detail.view.progress;
    html! { (progress.started) " in progress, " (progress.open) " not started." }
}

fn stage_card(data: &InitiativeData) -> Markup {
    let next = match &data.idea {
        Some(idea) => ideas_view::next_step(data, idea),
        None => next_step(data),
    };
    html! {
        section.card.dash-card #initiative-stage aria-label="Stage" {
            section { (track(data)) }
            section.ini-next {
                (listing::tile(next.hue, next.icon))
                div { strong { (next.title) } p { (next.text) } }
                div.ini-acts { (next.action) }
            }
        }
    }
}

// ---- the main column ----

fn description_card(data: &InitiativeData) -> Markup {
    let text = data.detail.view.initiative.description.trim();
    let editable = may_edit(data);
    html! {
        (card("description-h", "Description", None, "", html! {
            @if editable && !text.is_empty() {
                button.btn data-variant="outline" data-size="sm" type="button" data-action="open-dialog"
                    data-dialog=(EDIT) aria-controls=(EDIT) {
                    (shell::icon(listing::ICON_EDIT)) "Edit"
                }
            }
        }, html! {
            section {
                @if text.is_empty() {
                    (quiet(listing::ICON_EDIT, html! {
                        strong { "No description yet" }
                        "Say in a few lines what you want and why."
                    }, html! {
                        @if editable { (open_dialog(EDIT, "outline", None, "Write it")) }
                    }))
                } @else {
                    div.markdown { (markdown::render(&data.detail.view.initiative.description)) }
                }
            }
        }))
    }
}

fn questions_card(data: &InitiativeData) -> Markup {
    let open = open_questions(data);
    if open.is_empty() {
        return html! {};
    }
    let editable = may_edit(data);
    let about = if editable {
        "Leave an answer empty to only mark the question answered"
    } else {
        "Only a person can answer them now"
    };
    html! {
        div #open-questions {
            (card("questions-h", "Open questions", Some(open.len()), about, html! {}, html! {
                section {
                    ul.ini-questions {
                        @for question in open {
                            li data-question=(question.id) {
                                p.requirement-text id={ "question-" (question.id) } { (question.text) }
                                @if editable { (answer_form(data, question)) }
                            }
                        }
                    }
                }
            }))
        }
    }
}

fn answer_form(data: &InitiativeData, question: &InitiativeRequirement) -> Markup {
    let id = question.id;
    let draft = match data.idea.as_ref().and_then(|idea| idea.draft.as_ref()) {
        Some(Draft::Answer { id: of, text }) if *of == id => text.as_str(),
        _ => "",
    };
    let inner = html! {
        textarea.textarea name="answer" rows="1" maxlength="20000" placeholder="Your answer"
            aria-label="Answer" aria-describedby={ "question-" (id) } { "\n" (draft) }
        button.btn data-variant="outline" type="submit" { "Answer" }
    };
    html! {
        @if let Some(idea) = &data.idea {
            form.ini-answer method="post" action={ (idea.base()) "/requirements/" (id) "/answer" }
                data-busy="Saving\u{2026}" {
                (ideas_view::request_field())
                (inner)
            }
        } @else {
            form.ini-answer data-form="initiative-answer" data-id=(id) data-question=(question.text) {
                (inner)
                p.field-msg role="alert" {}
            }
        }
    }
}

/// How many cards of a requirement are finished, or where it stands without any.
fn requirement_fact(data: &InitiativeData, item: &InitiativeRequirement) -> Markup {
    let word = match item.status {
        RequirementStatus::Open => "open",
        RequirementStatus::Answered => "answered",
        RequirementStatus::Covered => "covered",
    };
    let planned = data.idea.as_ref().filter(|idea| is_planned(&idea.idea));
    let cards: Vec<_> = planned
        .into_iter()
        .flat_map(|idea| &idea.idea.tracing.coverage)
        .filter(|c| c.requirement_id == item.id)
        .flat_map(|c| &c.tasks)
        .filter(|t| t.state != TaskState::OutOfPlan)
        .collect();
    let done = cards
        .iter()
        .filter(|t| t.state == TaskState::Finished)
        .count();
    let question = item.kind == RequirementKind::Question;
    let missing = !question
        && planned.is_some()
        && cards.is_empty()
        && item.status == RequirementStatus::Open;
    html! {
        span.val-fact data-bad[missing] {
            @if !cards.is_empty() {
                (done) " of " (listing::count(cards.len(), "card", "cards")) " done"
            } @else if missing {
                "no card"
            } @else if question || item.status != RequirementStatus::Open {
                (word)
            }
        }
    }
}

/// The cards that cover a requirement, as links.
fn covering_cards(data: &InitiativeData, id: i64) -> Markup {
    let key = &data.project.key;
    let tasks: Vec<_> = data
        .idea
        .iter()
        .flat_map(|idea| &idea.idea.tracing.coverage)
        .filter(|c| c.requirement_id == id)
        .flat_map(|c| &c.tasks)
        .collect();
    html! {
        @if !tasks.is_empty() {
            span.val-meta {
                @for (n, task) in tasks.iter().enumerate() {
                    @if n > 0 { ", " }
                    a href={ "/p/" (key) "/" (task.number) } data-task=(task.issue)
                        title={ (task.title) " \u{2013} " (task.column) } { (task.issue) }
                }
            }
        }
    }
}

/// One change of a requirement in its menu: a post of the page's one hidden
/// form for an idea, a call of the script for the others.
fn requirement_item(
    data: &InitiativeData,
    id: i64,
    (what, name, value): (&str, &str, &str),
    icon: &str,
    words: &str,
) -> Markup {
    let danger = what == "remove";
    let confirm = danger.then_some("Remove this requirement?");
    let inner = html! { (shell::icon(icon)) (words) };
    html! {
        @if let Some(idea) = &data.idea {
            button.danger-item[danger] role="menuitem" type="submit" form="requirement-change"
                formaction={ (idea.base()) "/requirements/" (id) "/" (what) }
                name=(name) value=(value) data-confirm=[confirm] { (inner) }
        } @else {
            button.danger-item[danger] role="menuitem" type="button"
                data-action={ (what) "-initiative-requirement" } data-id=(id)
                data-status=[(name == "status").then_some(value)]
                data-direction=[(name == "direction").then_some(value)] { (inner) }
        }
    }
}

/// The attributes that fill the requirement dialog.
fn requirement_button(
    data: &InitiativeData,
    item: Option<&InitiativeRequirement>,
    menu: bool,
) -> Markup {
    let base = data
        .idea
        .as_ref()
        .map(|i| format!("{}/requirements", i.base()));
    let action = base.map(|base| match item {
        Some(item) => format!("{base}/{}/save", item.id),
        None => base,
    });
    let id = item.map(|i| i.id.to_string()).unwrap_or_default();
    let text = item.map_or("", |i| i.text.as_str());
    let kind = item.map_or(RequirementKind::Must, |i| i.kind);
    let status = item.map_or(RequirementStatus::Open, |i| i.status);
    html! {
        button.btn[!menu] data-variant=[(!menu).then_some("outline")] data-size=[(!menu).then_some("sm")]
            role=[menu.then_some("menuitem")] type="button" data-action="open-dialog"
            data-dialog=(REQUIREMENT) aria-controls=(REQUIREMENT) data-form-action=[action]
            data-fill-id=(id) data-fill-text=(text) data-fill-kind=(kind.as_str())
            data-fill-status=(status.as_str()) {
            @if menu { (shell::icon(listing::ICON_EDIT)) "Edit" }
            @else { (shell::icon(listing::ICON_PLUS)) "Add" }
        }
    }
}

fn requirement_menu(data: &InitiativeData, index: usize, item: &InitiativeRequirement) -> Markup {
    let id = item.id;
    let (status, status_words) = if item.status != RequirementStatus::Open {
        (RequirementStatus::Open, "Open again")
    } else if item.kind == RequirementKind::Question {
        (RequirementStatus::Answered, "Mark answered")
    } else {
        (RequirementStatus::Covered, "Mark covered")
    };
    let last = index + 1 == data.detail.requirements.len();
    listing::menu(
        &format!("requirement-menu-{id}"),
        &item.text,
        html! {
            (requirement_button(data, Some(item), true))
            (requirement_item(data, id, ("status", "status", status.as_str()), ICON_CHECK, status_words))
            @if index > 0 || !last { hr role="separator"; }
            @if index > 0 {
                (requirement_item(data, id, ("move", "direction", "up"), ICON_UP, "Move up"))
            }
            @if !last {
                (requirement_item(data, id, ("move", "direction", "down"), ICON_DOWN, "Move down"))
            }
            hr role="separator";
            (requirement_item(data, id, ("remove", "remove", "1"), listing::ICON_TRASH, "Remove"))
        },
    )
}

const ICON_UP: &str = "M12 19V5 M6 11l6-6 6 6";
const ICON_DOWN: &str = "M12 5v14 M6 13l6 6 6-6";

fn requirements_card(data: &InitiativeData) -> Markup {
    let items = &data.detail.requirements;
    let editable = may_edit(data);
    let progress = data
        .idea
        .as_ref()
        .filter(|idea| is_planned(&idea.idea))
        .map(|idea| idea.idea.tracing.progress);
    let about = match progress {
        Some(p) if p.must > 0 => format!(
            "{} of {} done",
            p.must_finished,
            listing::count(p.must, "must", "musts")
        ),
        _ => "What it must do to count as done".to_string(),
    };
    let add = html! { @if editable { (requirement_button(data, None, false)) } };
    html! {
        div #requirements {
            (card("requirements-h", "Requirements", (!items.is_empty()).then_some(items.len()), &about,
                html! { @if !items.is_empty() { (add) } }, html! {
                section {
                    @if items.is_empty() {
                        (quiet(listing::ICON_CHECK_ALL, html! {
                            strong { "No requirements yet" }
                            "List what it must do, or leave that to the planner."
                        }, add))
                    } @else {
                        ul.val-rows.ini-requirements {
                            @for (index, item) in items.iter().enumerate() {
                                @let (text, answer) = question_and_answer(&item.text);
                                li id={ "req-" (item.id) } data-kind=(item.kind.as_str())
                                    data-status=(item.status.as_str()) {
                                    (kind_mark(item.kind))
                                    div.val-what {
                                        span.requirement-text { (text) }
                                        @if let Some(answer) = answer {
                                            span.val-meta.requirement-text { "Answer: " (answer) }
                                        }
                                        (covering_cards(data, item.id))
                                        @if item.author_kind == AuthorKind::Assistant {
                                            span.val-meta data-author="assistant" {
                                                "Added by " (author(data, item.author_id))
                                            }
                                        }
                                    }
                                    (requirement_fact(data, item))
                                    @if editable { (requirement_menu(data, index, item)) }
                                }
                            }
                        }
                    }
                }
            }))
        }
    }
}

fn author(data: &InitiativeData, id: i64) -> &str {
    data.idea
        .as_ref()
        .and_then(|idea| idea.names.get(&id))
        .map_or("an agent", String::as_str)
}

/// The cards by how far they are: how many, the part of the bar, the words.
fn bar_parts(progress: &Progress) -> Vec<(i64, &'static str, String)> {
    [
        (progress.completed, "done", "done"),
        (progress.started, "started", "in progress"),
        (progress.open, "open", "not started"),
        (progress.canceled, "canceled", "canceled"),
    ]
    .into_iter()
    .filter(|(n, ..)| *n > 0)
    .map(|(n, part, words)| (n, part, format!("{n} {words}")))
    .collect()
}

/// One stacked bar of the cards by how far they are.
pub(super) fn bar(progress: &Progress) -> Markup {
    let parts = bar_parts(progress);
    let words: Vec<&str> = parts.iter().map(|(.., words)| words.as_str()).collect();
    let mut at = 0;
    let placed: Vec<(i64, i64, &str)> = parts
        .iter()
        .map(|(n, part, _)| {
            let start = at;
            at += n;
            (start, *n, *part)
        })
        .collect();
    html! {
        svg.ini-bar viewBox={ "0 0 " (progress.total.max(1)) " 1" } preserveAspectRatio="none"
            role="img" aria-label=(words.join(", ")) {
            @for (x, width, part) in placed {
                rect data-part=(part) x=(x) y="0" width=(width) height="1" {}
            }
        }
    }
}

/// The words of a bar, with how many of the done cards are validated.
pub(super) fn legend(progress: &Progress, validated: usize) -> Markup {
    html! {
        ul.ini-legend aria-hidden="true" {
            @for (_, part, words) in bar_parts(progress) {
                li data-part=(part) {
                    (words)
                    @if part == "done" && validated > 0 { ", " (validated) " validated" }
                }
            }
        }
    }
}

/// What the closed issues count as: a canceled one is closed, not done.
fn closed_word(progress: &Progress) -> &'static str {
    if progress.canceled > 0 {
        "done or canceled"
    } else {
        "done"
    }
}

fn issues_card(data: &InitiativeData) -> Markup {
    let key = data.project.key.as_str();
    let progress = &data.detail.view.progress;
    let shown = i64::try_from(data.detail.issues.len()).unwrap_or(i64::MAX);
    let column = |id: i64| {
        data.columns
            .iter()
            .find(|c| c.id == id)
            .map_or("column", |c| c.name.as_str())
    };
    let empty = data.detail.issues.is_empty();
    let about = if empty {
        String::new()
    } else {
        format!(
            "{} of {} {}",
            progress.done,
            progress.total,
            closed_word(progress)
        )
    };
    let count = usize::try_from(data.detail.total).unwrap_or(0);
    html! {
        div #initiative-progress {
            (card("issues-h", "Cards", (!empty).then_some(count), &about,
                issue_buttons(data, "outline", Some("sm")), html! {
                section {
                    @if empty {
                        (quiet(listing::ICON_LOG, html! {
                            strong { "No cards yet" }
                            @if data.idea.is_some() {
                                "They appear when the plan is accepted, or when you add them here."
                            } @else {
                                "Create one here, or add cards that exist already."
                            }
                        }, html! {}))
                    } @else {
                        (bar(progress))
                        (legend(progress, 0))
                        ul.val-rows.ini-issues {
                            @for issue in &data.detail.issues {
                                li {
                                    (state_icon(issue.state_type))
                                    span.ident { (issue.identifier) }
                                    a.val-open href={ "/p/" (key) "/" (issue.number) } { (issue.title) }
                                    span.ini-marks {
                                        (waiting_chip(data.limit_stops.get(&issue.number)))
                                        span.badge data-variant="secondary" data-state=(issue.state_type.as_str()) {
                                            (column(issue.column_id))
                                        }
                                    }
                                }
                            }
                        }
                        @if data.detail.total > shown {
                            p.hint { "Showing the first " (shown) " of " (data.detail.total) " cards." }
                        }
                    }
                }
            }))
        }
    }
}

// ---- the side column ----

fn version_text(data: &InitiativeData) -> String {
    let initiative = &data.detail.view.initiative;
    let version = initiative.version;
    // Turned back into a sketch, an earlier approval no longer counts.
    if initiative.sketch {
        return format!("{version}, not approved");
    }
    match initiative.approved_version {
        Some(approved) if approved == version => format!("{version}, approved"),
        Some(approved) => format!("{version}, approved {approved}"),
        None => version.to_string(),
    }
}

fn details_card(data: &InitiativeData) -> Markup {
    let view = &data.detail.view;
    let initiative = &view.initiative;
    let health = match view.health {
        Health::None => "No signal yet",
        other => health_text(other),
    };
    card(
        "details-h",
        "Details",
        None,
        "",
        html! {},
        html! {
            section {
                dl.ini-details {
                    div {
                        dt { "Health" }
                        dd #initiative-health {
                            span.health data-health=(health_key(view.health)) {
                                span.dot aria-hidden="true" {}
                                (health)
                            }
                        }
                    }
                    div {
                        dt { label for="f-target" { "Target date" } }
                        dd.field {
                            input.input #f-target data-field="target_date" type="date"
                                value=[initiative.target_date.as_deref()];
                            p.field-msg role="alert" {}
                        }
                    }
                    div { dt { "Version" } dd { (version_text(data)) } }
                    div {
                        dt { "Created" }
                        dd {
                            (when_tag(initiative.created))
                            @if let Some(idea) = &data.idea {
                                " by " (idea.name(idea.idea.idea.author_id))
                            }
                        }
                    }
                }
            }
        },
    )
}

fn link_phrase(kind: LinkKind, outward: bool) -> &'static str {
    match (kind, outward) {
        (LinkKind::DependsOn, true) => "Depends on",
        (LinkKind::DependsOn, false) => "Needed by",
        (LinkKind::PartOf, true) => "Part of",
        (LinkKind::PartOf, false) => "Contains",
        (LinkKind::Refines, true) => "Refines",
        (LinkKind::Refines, false) => "Refined by",
        (LinkKind::ConflictsWith, _) => "Conflicts with",
    }
}

fn unlink(action: &str, id: i64, document: Option<i64>, name: &str) -> Markup {
    let label = format!("Unlink {name}");
    html! {
        button.btn data-variant="ghost" data-size="icon-sm" type="button" data-action=(action)
            data-id=[document.is_none().then_some(id)] data-link-id=[document.map(|_| id)]
            data-document-id=[document] aria-label=(label) title="Unlink" {
            (shell::icon(listing::ICON_CLOSE))
        }
    }
}

fn links_card(data: &InitiativeData) -> Markup {
    let own = data.detail.view.initiative.id;
    let key = data.project.key.as_str();
    let name = |id: i64| {
        data.others
            .iter()
            .find(|other| other.id == id)
            .map_or("initiative", |other| other.name.as_str())
    };
    card(
        "links-h",
        "Linked initiatives",
        None,
        "",
        html! {
            @if data.others.len() > 1 {
                button.btn data-variant="ghost" data-size="icon-sm" type="button" data-action="open-dialog"
                    data-dialog=(LINK) aria-controls=(LINK) aria-label="Link an initiative" title="Link an initiative" {
                    (shell::icon(listing::ICON_PLUS))
                }
            }
        },
        html! {
            section {
                @if data.detail.links.is_empty() {
                    p.hint { "None yet" }
                } @else {
                    ul.ini-list {
                        @for link in &data.detail.links {
                            @let other = if link.from == own { link.to } else { link.from };
                            li {
                                (shell::icon(listing::ICON_FLAG))
                                span {
                                    small { (link_phrase(link.kind, link.from == own)) }
                                    a href={ "/p/" (key) "/initiatives/" (other) } { (name(other)) }
                                }
                                (unlink("remove-initiative-link", link.id, None, name(other)))
                            }
                        }
                    }
                }
            }
        },
    )
}

fn documents_card(data: &InitiativeData) -> Markup {
    let key = data.project.key.as_str();
    let documents = &data.detail.documents;
    let report = data.idea.as_ref().and_then(|idea| idea.discovery.first());
    card(
        "documents-h",
        "Documents",
        None,
        "",
        html! {
            button.btn data-variant="outline" data-size="sm" type="button" data-action="open-dialog"
                data-dialog="new-document" aria-controls="new-document" {
                (shell::icon(listing::ICON_PLUS)) "New"
            }
            @if other_documents(data).next().is_some() {
                button.btn data-variant="outline" data-size="sm" type="button" data-action="open-dialog"
                    data-dialog=(ADD_DOCUMENTS) aria-controls=(ADD_DOCUMENTS) { "Add existing" }
            }
        },
        html! {
            section {
                @if documents.is_empty() && report.is_none() {
                    p.hint { "None yet" }
                } @else {
                    ul.ini-list {
                        @for doc in documents {
                            li {
                                (shell::icon(listing::ICON_DOC))
                                span { a href={ "/p/" (key) "/documents/" (doc.id) } { (doc.title) } }
                                (unlink("remove-doc-link", doc.link_id, Some(doc.id), &doc.title))
                            }
                        }
                        @if let Some(report) = report {
                            li {
                                (shell::icon(listing::ICON_DOCS))
                                span {
                                    button.ini-link type="button" data-action="open-dialog"
                                        data-dialog=(ideas_view::REPORT) aria-controls=(ideas_view::REPORT) {
                                        "What the planner found"
                                    }
                                    small { "for version " (report.idea_version) }
                                }
                            }
                        }
                    }
                }
            }
        },
    )
}

// ---- dialogs ----

fn edit_dialog(data: &InitiativeData) -> Markup {
    let initiative = &data.detail.view.initiative;
    let draft = match data.idea.as_ref().and_then(|idea| idea.draft.as_ref()) {
        Some(Draft::Idea { title, body }) => Some((title.as_str(), body.as_str())),
        _ => None,
    };
    let (title, body) = draft.unwrap_or((&initiative.name, &initiative.description));
    let about = if initiative.approved_version.is_some() && !initiative.sketch {
        "Saving makes a new version, which needs approval again."
    } else {
        "Saving makes a new version."
    };
    // The names the idea's form and the script send them under.
    let (title_name, body_name) = if data.idea.is_some() {
        ("title", "body")
    } else {
        ("name", "description")
    };
    let parts = listing::dialog_parts(
        EDIT,
        "Edit initiative",
        about,
        html! {
            section {
                div.field {
                    label for="edit-title" { (label_text("Title", true)) }
                    input.input #edit-title name=(title_name) value=(title) required maxlength="200"
                        autocomplete="off";
                }
                div.field {
                    label for="edit-body" { (label_text("Description", false)) }
                    textarea.textarea #edit-body name=(body_name) rows="8" maxlength="100000" { "\n" (body) }
                    p.hint { "Markdown works." }
                }
                p.field-msg role="alert" {}
            }
            footer { (listing::cancel()) button.btn type="submit" { "Save" } }
        },
    );
    listing::dialog(
        EDIT,
        draft.is_some(),
        html! {
            @if let Some(idea) = &data.idea {
                form method="post" action={ (idea.base()) "/save" } data-busy="Saving\u{2026}" {
                    (ideas_view::request_field())
                    (parts)
                }
            } @else {
                form data-form="initiative-edit" { (parts) }
            }
        },
    )
}

fn requirement_dialog(data: &InitiativeData) -> Markup {
    let draft = match data.idea.as_ref().and_then(|idea| idea.draft.as_ref()) {
        Some(Draft::Requirement {
            id,
            text,
            kind,
            status,
        }) => Some((*id, text.as_str(), *kind, *status)),
        _ => None,
    };
    let (id, text, kind, status) =
        draft.unwrap_or((None, "", RequirementKind::Must, RequirementStatus::Open));
    let kinds: Vec<(String, Markup)> = [
        RequirementKind::Must,
        RequirementKind::Should,
        RequirementKind::Question,
    ]
    .iter()
    .map(|k| (k.as_str().to_string(), kind_mark(*k)))
    .collect();
    let parts = listing::dialog_parts(
        REQUIREMENT,
        "Requirement",
        "One thing it must do, should do, or that is not decided yet.",
        html! {
            section {
                input type="hidden" name="id" value=[id];
                input type="hidden" name="status" value=(status.as_str());
                div.field {
                    label id="requirement-kind-label" { "Kind" }
                    (picker_at("requirement-kind", "kind", &kinds, kind.as_str()))
                }
                div.field {
                    label for="requirement-text" { (label_text("Text", true)) }
                    textarea.textarea #requirement-text name="text" rows="3" required maxlength="20000" {
                        "\n" (text)
                    }
                }
                p.field-msg role="alert" {}
            }
            footer { (listing::cancel()) button.btn type="submit" { "Save" } }
        },
    );
    listing::dialog(
        REQUIREMENT,
        draft.is_some(),
        html! {
            @if let Some(idea) = &data.idea {
                @let base = format!("{}/requirements", idea.base());
                @let action = id.map_or(base.clone(), |id| format!("{base}/{id}/save"));
                form method="post" action=(action) data-busy="Saving\u{2026}" {
                    (ideas_view::request_field())
                    (parts)
                }
            } @else {
                form data-form="initiative-requirement" { (parts) }
            }
        },
    )
}

/// A dialog with a filter over tickable lines; the script adds what is ticked.
pub(super) fn pick_dialog(
    id: &str,
    form: &str,
    title: &str,
    about: &str,
    what: &str,
    lines: Markup,
) -> Markup {
    listing::dialog(
        id,
        false,
        html! {
            form data-form=(form) {
                (listing::dialog_parts(id, title, about, html! {
                    section {
                        label.input-group {
                            (shell::icon(listing::ICON_SEARCH))
                            input.input type="search" autocomplete="off" data-pick-filter
                                placeholder="Filter" aria-label={ "Filter " (what) };
                        }
                        div.pick-list role="group" aria-label=(what) { (lines) }
                        p.field-msg role="alert" {}
                    }
                    footer { (listing::cancel()) button.btn type="submit" { "Add" } }
                }))
            }
        },
    )
}

fn add_issues_dialog(data: &InitiativeData) -> Markup {
    let held = |id: i64| data.others.iter().find(|other| other.id == id);
    pick_dialog(
        ADD_ISSUES,
        "initiative-add-issues",
        "Add cards",
        "A card belongs to one initiative: adding it moves it here.",
        "cards",
        html! {
            @for issue in other_issues(data) {
                label data-filter=(format!("{} {}", issue.identifier, issue.title).to_lowercase()) {
                    input type="checkbox" name="issue" value=(issue.number);
                    span.ident { (issue.identifier) }
                    span.name { (issue.title) }
                    @if let Some(other) = issue.initiative_id.and_then(held) {
                        span.linked { "in " (other.name) }
                    }
                }
            }
        },
    )
}

fn add_documents_dialog(data: &InitiativeData) -> Markup {
    pick_dialog(
        ADD_DOCUMENTS,
        "initiative-add-documents",
        "Add documents",
        "The agents working on this initiative's cards get them.",
        "documents",
        html! {
            @for document in other_documents(data) {
                label data-filter=(document.title.to_lowercase()) {
                    input type="checkbox" name="document" value=(document.id);
                    (shell::icon(listing::ICON_DOC))
                    span.name { (document.title) }
                }
            }
        },
    )
}

fn link_dialog(data: &InitiativeData) -> Markup {
    let own = data.detail.view.initiative.id;
    let kinds: Vec<(String, Markup)> = [
        LinkKind::DependsOn,
        LinkKind::PartOf,
        LinkKind::ConflictsWith,
        LinkKind::Refines,
    ]
    .iter()
    .map(|k| {
        (
            k.as_str().to_string(),
            html! { span { (link_phrase(*k, true)) } },
        )
    })
    .collect();
    listing::dialog(
        LINK,
        false,
        html! {
            form data-form="initiative-link" {
                (listing::dialog_parts(LINK, "Link an initiative", "How this one relates to another.", html! {
                    section {
                        (picker_field("link-kind", "kind", "This initiative", &kinds))
                        div.field {
                            label for="link-to" { "Initiative" }
                            select.select #link-to name="to" {
                                @for other in data.others.iter().filter(|other| other.id != own) {
                                    option value=(other.id) { (other.name) }
                                }
                            }
                        }
                        p.field-msg role="alert" {}
                    }
                    footer { (listing::cancel()) button.btn type="submit" { "Link" } }
                }))
            }
        },
    )
}

fn delete_dialog() -> Markup {
    listing::dialog(
        DELETE,
        false,
        html! {
            div {
                (listing::dialog_parts(DELETE, "Delete this initiative?",
                    "Its cards stay, but leave the initiative.", html! {
                    footer {
                        (listing::cancel())
                        button.btn data-variant="destructive" type="button" data-action="delete-initiative" {
                            "Delete"
                        }
                    }
                }))
            }
        },
    )
}

fn how_dialog() -> Markup {
    let steps = [
        (
            listing::ICON_EDIT,
            "Start with a sketch",
            "A title and a few lines are enough. Approve it when it says what you want.",
        ),
        (
            listing::ICON_BRAIN,
            "It gets a plan",
            "A planner agent, if the project has one, asks questions and proposes cards. You accept \
             the plan or send it back. Or pick the initiative on cards yourself.",
        ),
        (
            listing::ICON_PLAY,
            "The cards are worked on",
            "Progress and health come from them.",
        ),
        (
            listing::ICON_CHECK_ALL,
            "You close it",
            "An initiative is done only when a person says so.",
        ),
    ];
    listing::dialog(
        HOW,
        false,
        html! {
            div {
                (listing::dialog_parts(HOW, "How initiatives work", "From a few lines to finished work", html! {
                    section {
                        ol.val-steps {
                            @for (icon, title, text) in steps {
                                li {
                                    span.project-tile aria-hidden="true" { (shell::icon(icon)) }
                                    div { strong { (title) } p { (text) } }
                                }
                            }
                        }
                    }
                    footer { button.btn type="button" data-action="close-dialog" { "Done" } }
                }))
            }
        },
    )
}

// ---- the page ----

fn page_menu(data: &InitiativeData) -> Markup {
    let initiative = &data.detail.view.initiative;
    let changeable = may_change(initiative, data.idea.is_some(), data.may_approve);
    let editable = may_edit(data);
    let droppable = data.idea.as_ref().is_some_and(ideas_view::may_drop);
    if !(changeable || editable || droppable) {
        return html! {};
    }
    listing::menu(
        "initiative-menu",
        &initiative.name,
        html! {
            @if editable {
                button role="menuitem" type="button" data-action="open-dialog" data-dialog=(EDIT) {
                    (shell::icon(listing::ICON_EDIT)) "Edit title and text"
                }
            }
            @if changeable {
                hr role="separator";
                (status_items(initiative))
                hr role="separator";
                button.danger-item role="menuitem" type="button" data-action="open-dialog" data-dialog=(DELETE) {
                    (shell::icon(listing::ICON_TRASH)) "Delete\u{2026}"
                }
            }
            @if droppable {
                @if editable { hr role="separator"; }
                button.danger-item role="menuitem" type="button" data-action="open-dialog"
                    data-dialog=(ideas_view::DROP) {
                    (shell::icon(listing::ICON_BAN)) "Drop\u{2026}"
                }
            }
        },
    )
}

fn head(data: &InitiativeData) -> Markup {
    let view = &data.detail.view;
    let initiative = &view.initiative;
    html! {
        div.page-head {
            div.ini-head {
                (listing::tile(listing::hue(initiative.id), listing::ICON_FLAG))
                div.page-title {
                    h1 #initiative-title { (initiative.name) }
                    p.meta {
                        @if view.progress.total == 0 { "No cards yet" }
                        @else { (view.progress.done) " of " (view.progress.total) " cards " (closed_word(&view.progress)) }
                        @if let Some(date) = &initiative.target_date { " \u{b7} target " (date) }
                    }
                }
            }
            div.page-tools {
                (open_dialog(HOW, "ghost", Some(listing::ICON_INFO), "How it works"))
                (page_menu(data))
            }
        }
    }
}

/// Everything below the top bar; the script swaps `#initiative-content` when
/// the initiative or an issue of it changes.
pub(super) fn body(data: &InitiativeData) -> Markup {
    let key = data.project.key.as_str();
    let idea: Option<&IdeaData> = data.idea.as_ref();
    let changeable = may_change(
        &data.detail.view.initiative,
        idea.is_some(),
        data.may_approve,
    );
    html! {
        section.page.projects-page.list-page.cards-page.initiative-page {
            a.wf-back href={ "/p/" (key) "/initiatives" } { (shell::icon(ICON_BACK)) "Initiatives" }
            div #initiative-content {
                (head(data))
                p.field-msg #page-msg role="alert" {}
                @if let Some(idea) = idea {
                    (flash(idea.notice, idea.error.as_deref()))
                    form #requirement-change method="post" action={ (idea.base()) "/requirements" }
                        data-busy="" hidden { (ideas_view::request_field()) }
                }
                div.val-stack {
                    (stage_card(data))
                    @if let Some(idea) = idea { (ideas_view::difference_notice(idea)) }
                    div.ini-columns {
                        div.val-stack {
                            (questions_card(data))
                            @if let Some(idea) = idea {
                                (ideas_view::proposal_card(idea))
                                (ideas_view::evaluation_card(idea))
                            }
                            (description_card(data))
                            (requirements_card(data))
                            (issues_card(data))
                        }
                        aside.val-stack aria-label="Details" {
                            (details_card(data))
                            (links_card(data))
                            (documents_card(data))
                        }
                    }
                }
                @if may_edit(data) {
                    (edit_dialog(data))
                    (requirement_dialog(data))
                }
                @if !data.types.is_empty() {
                    (new_issue_dialog(&NewIssue {
                        project: &data.project,
                        columns: &data.columns,
                        types: &data.types,
                        labels: &data.labels,
                        teams: &data.teams,
                        initiatives: &data.others,
                        initiative: Some(data.detail.view.initiative.id),
                    }))
                }
                @if other_issues(data).next().is_some() { (add_issues_dialog(data)) }
                (new_document_dialog(&data.documents))
                @if other_documents(data).next().is_some() { (add_documents_dialog(data)) }
                @if data.others.len() > 1 { (link_dialog(data)) }
                @if changeable { (delete_dialog()) }
                @if let Some(idea) = idea { (ideas_view::dialogs(idea)) }
                (how_dialog())
            }
        }
    }
}
