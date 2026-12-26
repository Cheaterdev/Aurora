//! What a planned initiative (an idea) adds to its page (see `ideas.rs` and
//! `initiative_content.rs`): who acts next, the planner's proposal and report,
//! what changed since planning, the evaluation and their dialogs. Every value
//! is escaped by maud.

use aurora_store::idea_discovery::{Duplicate, DuplicateKind, Match};
use aurora_store::idea_evaluation::{AfterDelivery, Evaluation, EvaluationStatus, Verdict};
use aurora_store::idea_planning::{Proposal, Size, Task};
use aurora_store::idea_replanning::{Change, Difference};
use aurora_store::idea_tracing::TaskState;
use aurora_store::ideas::{RequirementKind, Stage};
use maud::{Markup, html};

use super::contexts::fresh_request_id;
use super::data::InitiativeData;
use super::forms::label_text;
use super::ideas::{Draft, IdeaData, open_questions};
use super::initiative_content::{NOT_YOURS, Next, kind_mark, left, open_dialog};
use super::runs_view::{ICON_CHECK, ICON_X};
use super::settings_parts::{card, quiet};
use super::view::{ICON_CHEVRON, picker_field};
use super::{listing, shell};

pub(super) const REPORT: &str = "planner-report";
pub(super) const DROP: &str = "drop-initiative";
const DIFFERENCE: &str = "planned-difference";
const REFUSE: &str = "refuse-plan";
const OPEN_CARDS: &str = "open-cards";
const EVALUATE: &str = "write-evaluation";

fn stage_label(stage: Stage) -> &'static str {
    match stage {
        Stage::Draft => "Draft",
        Stage::Proposed => "Proposed",
        Stage::Approved => "Approved",
        Stage::Planning => "Planning",
        Stage::NeedsAnswers => "Needs answers",
        Stage::BreakdownProposed => "Breakdown proposed",
        Stage::InDelivery => "In delivery",
        Stage::Done => "Done",
        Stage::Dropped => "Dropped",
    }
}

/// The colour of a stage: grey before and after, blue while it is shaped,
/// amber while it waits for answers, violet in delivery, green when done.
fn stage_hue(stage: Stage) -> usize {
    match stage {
        Stage::Draft | Stage::Dropped => 6,
        Stage::NeedsAnswers => 2,
        Stage::InDelivery => 4,
        Stage::Done => 1,
        _ => 0,
    }
}

/// The stage in words beside its dot, so it never relies on colour alone.
pub(super) fn stage_badge(stage: Stage) -> Markup {
    html! {
        span.badge data-variant="outline" {
            span.dot data-hue=(stage_hue(stage)) aria-hidden="true" {}
            (stage_label(stage))
        }
    }
}

pub(super) fn request_field() -> Markup {
    html! { input type="hidden" name="request_id" value=(fresh_request_id()); }
}

/// A card of the project, `KEY-n`, as a link.
fn card_link(key: &str, number: i64) -> Markup {
    html! { a href={ "/p/" (key) "/" (number) } { (key) "-" (number) } }
}

// ---- what comes next ----

fn attention_label(outcome: &str) -> &'static str {
    match outcome {
        "failed" => "failed",
        "interrupted" => "was interrupted",
        "canceled" => "was canceled",
        _ => "ended without asking or proposing",
    }
}

/// A button that decides at once. It carries the version on the page, so a
/// decision about text that has changed since is refused.
fn decision_form(data: &IdeaData, stage: &str, label: &str, variant: &str) -> Markup {
    html! {
        form method="post" action={ (data.base()) "/decide" } data-busy="Working\u{2026}" {
            (request_field())
            input type="hidden" name="stage" value=(stage);
            input type="hidden" name="version" value=(data.idea.idea.version);
            button.btn data-variant=(variant) type="submit" { (label) }
        }
    }
}

fn go_to(id: &str, words: &str) -> Markup {
    html! { a.btn data-variant="outline" href={ "#" (id) } { (words) } }
}

pub(super) fn next_step(page: &InitiativeData, data: &IdeaData) -> Next {
    let idea = &data.idea.idea;
    let tracing = &data.idea.tracing;
    let next = |hue, icon, title: &str, text: Markup, action: Markup| Next {
        hue,
        icon,
        title: title.to_string(),
        text,
        action,
    };
    // An action only an approver has; anyone else reads who does.
    let decide = |hue, icon, title: &str, text: Markup, action: Markup| Next {
        hue,
        icon,
        title: title.to_string(),
        text: html! { (text) @if !data.may_approve { " " (NOT_YOURS) } },
        action: html! { @if data.may_approve { (action) } },
    };
    let questions = open_questions(&data.idea).count();
    let still_open = html! {
        @if questions > 0 {
            " " (listing::count(questions, "question is", "questions are"))
            " still open; approving does not answer them."
        }
    };
    match idea.stage {
        Stage::Draft | Stage::Proposed => decide(
            4,
            listing::ICON_HAND,
            "Next: approve this sketch",
            html! { "Then it can be planned. You can still edit it before that." (still_open) },
            decision_form(data, "approved", "Approve", "primary"),
        ),
        Stage::Approved if idea.approved_version != Some(idea.version) => decide(
            4,
            listing::ICON_HAND,
            "Next: approve the edits",
            html! {
                "Version " (idea.approved_version.unwrap_or_default())
                " is approved. It has been edited since." (still_open)
            },
            decision_form(data, "approved", "Approve", "primary"),
        ),
        Stage::Approved | Stage::Planning => match &idea.planner_attention {
            Some(attention) => decide(
                3,
                listing::ICON_WARN,
                "Planner needs attention",
                html! {
                    "The planner's "
                    a href={ "/p/" (data.key) "/runs/" (attention.run_id) } { "run " (attention.run_id) }
                    " " (attention_label(&attention.outcome)) ": " (attention.reason)
                    ". It is not started again by itself."
                },
                html! {
                    form method="post" action={ (data.base()) "/plan-again" } data-busy="Working\u{2026}" {
                        (request_field())
                        button.btn type="submit" { (shell::icon(listing::ICON_ROTATE)) "Plan again" }
                    }
                },
            ),
            None => next(
                0,
                listing::ICON_BRAIN,
                "Next: the planner",
                html! {
                    "It asks questions or proposes cards. "
                    @if questions > 0 { "An answer to an open question helps it." }
                    @else { "Nothing for you to do." }
                },
                html! {},
            ),
        },
        Stage::NeedsAnswers => next(
            2,
            listing::ICON_QUESTION,
            &format!(
                "Next: answer {}",
                listing::count(questions, "question", "questions")
            ),
            html! { "The planner needs this before it can write a plan." },
            go_to("open-questions", "Go to questions"),
        ),
        Stage::BreakdownProposed => next(
            4,
            listing::ICON_HAND,
            "Next: decide on the plan",
            html! {
                @if let Some(proposal) = &data.proposal {
                    "The planner proposed "
                    (listing::count(proposal.breakdown.tasks.len(), "new card", "new cards")) "."
                }
                @if !data.may_approve { " " (NOT_YOURS) }
            },
            go_to("proposal", "Go to the plan"),
        ),
        Stage::InDelivery if tracing.offered_done => decide(
            4,
            listing::ICON_HAND,
            "Next: confirm it is done",
            html! { "Finished cards cover what it requires. Confirming closes it for good." },
            decision_form(data, "done", "Confirm done", "primary"),
        ),
        Stage::InDelivery => next(
            0,
            listing::ICON_PLAY,
            "Next: finish the cards",
            html! {
                (left(page))
                " It can be confirmed done once finished cards cover every must."
            },
            html! {},
        ),
        Stage::Done => match tracing.after_delivery {
            Some(AfterDelivery::AwaitingEvaluation) => decide(
                2,
                listing::ICON_CHECK_ALL,
                "Next: evaluate the result",
                html! { "Nobody has compared it with the requirements yet." },
                open_dialog(EVALUATE, "primary", None, "Evaluate"),
            ),
            Some(AfterDelivery::EvaluationProposed) => next(
                2,
                listing::ICON_CHECK_ALL,
                "Next: confirm the evaluation",
                html! { "An agent compared the result with the requirements." },
                go_to("evaluation", "Go to the evaluation"),
            ),
            _ => next(
                1,
                listing::ICON_CHECK_ALL,
                "Done",
                html! { "Nothing is left to do." },
                html! {},
            ),
        },
        Stage::Dropped if !tracing.open_tasks.is_empty() => decide(
            3,
            listing::ICON_INBOX,
            &format!(
                "Next: decide on {}",
                listing::count(tracing.open_tasks.len(), "open card", "open cards")
            ),
            html! { "They were not finished when this was dropped." },
            open_dialog(OPEN_CARDS, "primary", None, "Decide"),
        ),
        Stage::Dropped => next(
            6,
            listing::ICON_BAN,
            "Dropped",
            html! { "Nothing is left to do." },
            html! {},
        ),
    }
}

// ---- the proposed plan ----

fn size_label(size: Size) -> &'static str {
    match size {
        Size::Small => "Small",
        Size::Medium => "Medium",
        Size::Large => "Large",
    }
}

fn duplicate_line(data: &IdeaData, proposal: &Proposal, duplicate: &Duplicate) -> Markup {
    let key = &data.key;
    let tasks = &proposal.breakdown.tasks;
    let what = match &duplicate.task {
        Some(task) => match tasks.iter().position(|t| &t.key == task) {
            Some(n) => format!("Card {}", n + 1),
            None => format!("Card {task}"),
        },
        None => "This initiative".to_string(),
    };
    let how = match duplicate.matched {
        Match::SameTitle => "has the same title as".to_string(),
        Match::SimilarTitle => format!("shares the words {} with", duplicate.shared.join(", ")),
    };
    html! {
        li data-duplicate=(duplicate.target) {
            (what) " " (how) " "
            @match duplicate.kind {
                DuplicateKind::Card => (card_link(key, duplicate.id)),
                DuplicateKind::Initiative => {
                    "the initiative "
                    a href={ "/p/" (key) "/initiatives/" (duplicate.id) } { "#" (duplicate.id) }
                }
            }
            " \u{201c}" (duplicate.title) "\u{201d} (" (duplicate.state) ")"
        }
    }
}

/// A requirement of the idea by id, as a short line; a removed one by its id.
fn requirement_line(data: &IdeaData, id: i64) -> Markup {
    match data.idea.requirements.iter().find(|r| r.id == id) {
        Some(r) => html! { span.requirement-text { (r.text) } },
        None => html! { "Requirement " (id) " (removed)" },
    }
}

fn task_row(data: &IdeaData, proposal: &Proposal, n: usize, task: &Task) -> Markup {
    let breakdown = &proposal.breakdown;
    let after: Vec<String> = task
        .depends_on
        .iter()
        .map(
            |dep| match breakdown.tasks.iter().position(|t| &t.key == dep) {
                Some(at) => (at + 1).to_string(),
                None => dep.clone(),
            },
        )
        .collect();
    let covers: Vec<i64> = breakdown
        .coverage
        .iter()
        .filter(|c| c.tasks.contains(&task.key))
        .map(|c| c.requirement_id)
        .collect();
    html! {
        li data-task-key=(task.key) {
            details id={ "plan-" (n) } {
                summary {
                    span.ini-number { (n) }
                    span.val-what {
                        span.val-name { (task.title) }
                        @if !after.is_empty() { span.val-meta { "after " (after.join(", ")) } }
                    }
                    span.val-chip { (size_label(task.size)) }
                    (shell::icon(ICON_CHEVRON))
                }
                dl {
                    dt { "Goal" } dd.requirement-text { (task.goal) }
                    dt { "Done when" } dd.requirement-text { (task.done_when) }
                    @if !task.team.is_empty() { dt { "Team" } dd { (task.team) } }
                    dt { "Covers" }
                    dd {
                        @if covers.is_empty() { "No requirement" }
                        @for id in covers { div { (requirement_line(data, id)) } }
                    }
                }
            }
        }
    }
}

/// What the plan does to cards that exist already.
fn existing_cards(data: &IdeaData, proposal: &Proposal) -> Markup {
    let key = &data.key;
    let breakdown = &proposal.breakdown;
    // Coverage that names existing cards (`KEY-n`) rather than new tasks.
    let counted: Vec<(&str, i64)> = breakdown
        .coverage
        .iter()
        .flat_map(|c| c.tasks.iter().map(move |t| (t.as_str(), c.requirement_id)))
        .filter(|(t, _)| !breakdown.tasks.iter().any(|task| task.key == *t))
        .collect();
    html! {
        @if !breakdown.changes.is_empty() {
            h3 { "Changes to existing cards" }
            ul.ini-plan {
                @for change in &breakdown.changes {
                    li data-change=(change.card) {
                        details id={ "change-" (change.card) } {
                            summary {
                                (shell::icon(listing::ICON_EDIT))
                                span.val-what {
                                    (card_link(key, change.card))
                                    @if let Some(title) = &change.title {
                                        span.val-meta { "new title: " (title) }
                                    }
                                }
                                span {}
                                (shell::icon(ICON_CHEVRON))
                            }
                            dl {
                                dt { "Goal" } dd.requirement-text { (change.goal) }
                                dt { "Done when" } dd.requirement-text { (change.done_when) }
                            }
                        }
                    }
                }
            }
        }
        @if !counted.is_empty() {
            h3 { "Existing cards it counts on" }
            ul.ini-lines {
                @for (card, requirement) in &counted {
                    li { (card) " covers " (requirement_line(data, *requirement)) }
                }
            }
        }
        @if !breakdown.removals.is_empty() {
            h3 { "Cards it no longer needs" }
            ul.ini-lines {
                @for removal in &breakdown.removals {
                    li data-removal=(removal.card) {
                        (card_link(key, removal.card)) ": " span.requirement-text { (removal.reason) }
                    }
                }
            }
            p.hint { "Accepting asks for each of these to be removed; none is removed by it." }
        }
    }
}

/// The planner's newest proposal while it is not accepted.
pub(super) fn proposal_card(data: &IdeaData) -> Markup {
    let Some(proposal) = data.proposal.as_ref().filter(|p| p.accepted.is_none()) else {
        return html! {};
    };
    let idea = &data.idea.idea;
    let waiting = idea.stage == Stage::BreakdownProposed;
    let tasks = &proposal.breakdown.tasks;
    let title = if waiting {
        "Proposed plan"
    } else {
        "Last plan, sent back"
    };
    let mut about = format!(
        "By {}, from version {}",
        data.name(proposal.created_by),
        proposal.idea_version
    );
    if proposal.idea_version != idea.version {
        about.push_str(&format!("; it is at version {} now", idea.version));
    }
    html! {
        div #proposal data-proposal=(proposal.id) {
            (card("proposal-h", title, Some(tasks.len()), &about, html! {
                @if !data.discovery.is_empty() {
                    (open_dialog(REPORT, "ghost", Some(listing::ICON_DOCS), "What it found"))
                }
            }, html! {
                section.ini-proposal {
                    @if !proposal.problems.is_empty() {
                        div.alert {
                            (shell::icon(listing::ICON_WARN))
                            h3 { "What is wrong with it" }
                            section { ul { @for problem in &proposal.problems { li.requirement-text { (problem) } } } }
                        }
                    }
                    @if !proposal.duplicates.is_empty() {
                        div.alert {
                            (shell::icon(listing::ICON_WARN))
                            h3 { "Possibly there already" }
                            section {
                                ul { @for duplicate in &proposal.duplicates { (duplicate_line(data, proposal, duplicate)) } }
                                p { "Found by matching titles only." }
                            }
                        }
                    }
                    @if tasks.is_empty() {
                        p.hint { "No new cards." }
                    } @else {
                        ol.ini-plan {
                            @for (n, task) in tasks.iter().enumerate() {
                                (task_row(data, proposal, n + 1, task))
                            }
                        }
                    }
                    (existing_cards(data, proposal))
                }
                @if waiting {
                    footer {
                        @if data.may_approve {
                            span.ini-note { "Accepting also approves version " (proposal.idea_version) }
                            (open_dialog(REFUSE, "outline", None, "Send back\u{2026}"))
                            form method="post" action={ (data.base()) "/proposal/accept" }
                                data-busy="Working\u{2026}" {
                                (request_field())
                                input type="hidden" name="proposal_id" value=(proposal.id);
                                button.btn type="submit" { (shell::icon(ICON_CHECK)) "Accept plan" }
                            }
                        } @else {
                            span.ini-note {
                                "Only the owner or an approver of this project can accept it or send it back."
                            }
                        }
                    }
                }
            }))
        }
    }
}

fn refuse_dialog(data: &IdeaData) -> Markup {
    let Some(proposal) = data
        .proposal
        .as_ref()
        .filter(|p| p.accepted.is_none() && data.idea.idea.stage == Stage::BreakdownProposed)
    else {
        return html! {};
    };
    let reason = match &data.draft {
        Some(Draft::Refusal { reason }) => Some(reason.as_str()),
        _ => None,
    };
    listing::dialog(
        REFUSE,
        reason.is_some(),
        html! {
            form method="post" action={ (data.base()) "/proposal/refuse" } data-busy="Working\u{2026}" {
                (request_field())
                input type="hidden" name="proposal_id" value=(proposal.id);
                (listing::dialog_parts(REFUSE, "Send the plan back", "The planner tries again with your reason.", html! {
                    section {
                        div.field {
                            label for="refuse-reason" { (label_text("What should change", true)) }
                            textarea.textarea #refuse-reason name="reason" rows="4" required maxlength="20000" {
                                "\n" (reason.unwrap_or_default())
                            }
                        }
                    }
                    footer { (listing::cancel()) button.btn type="submit" { "Send back" } }
                }))
            }
        },
    )
}

// ---- what changed since planning ----

fn change_label(change: Change) -> &'static str {
    match change {
        Change::Added => "Added",
        Change::Changed => "Changed",
        Change::Removed => "Removed",
    }
}

fn task_state(state: TaskState) -> &'static str {
    match state {
        TaskState::Open => "not finished",
        TaskState::Finished => "finished",
        TaskState::OutOfPlan => "no longer in the plan",
    }
}

pub(super) fn difference_notice(data: &IdeaData) -> Markup {
    let Some(diff) = data.idea.tracing.difference.as_ref() else {
        return html! {};
    };
    html! {
        div.alert #difference {
            (shell::icon(listing::ICON_WARN))
            h2 { "Changed since it was planned" }
            section {
                p {
                    "The cards were made from version " (diff.from_version)
                    "; it is at version " (diff.to_version) " now. "
                    button.ini-link type="button" data-action="open-dialog" data-dialog=(DIFFERENCE)
                        aria-controls=(DIFFERENCE) { "See what changed" }
                }
            }
        }
    }
}

/// How the idea differs from the version its cards were planned from.
fn difference_window(data: &IdeaData, diff: &Difference) -> Markup {
    let key = &data.key;
    let about = format!(
        "The cards were made from version {}. The initiative is at version {}.",
        diff.from_version, diff.to_version
    );
    listing::glance(
        DIFFERENCE,
        "What changed since the plan",
        &about,
        html! {
            section.ini-report {
                @if diff.text_changed { p { "The title or the text changed." } }
                @if !diff.requirements.is_empty() {
                    ul.ini-changes {
                        @for change in &diff.requirements {
                            li data-change=(change.requirement_id) data-how=(change_label(change.change)) {
                                span.ini-how { (change_label(change.change)) }
                                div {
                                    p {
                                        (kind_mark(change.kind))
                                        @if let Some(kind) = change.was_kind.filter(|kind| *kind != change.kind) {
                                            " was " (kind_mark(kind))
                                        }
                                    }
                                    @if let Some(text) = &change.was_text {
                                        p.requirement-text { del { (text) } }
                                        p.requirement-text { ins { (change.text) } }
                                    } @else if change.change == Change::Removed {
                                        p.requirement-text { del { (change.text) } }
                                    } @else {
                                        p.requirement-text { ins { (change.text) } }
                                    }
                                }
                            }
                        }
                    }
                }
                @if !diff.affected.is_empty() {
                    div.ini-part {
                        h3 { "Cards this touches" }
                        ul.ini-touched {
                            @for card in &diff.affected {
                                li data-affected=(card.issue) {
                                    span { (card.title) }
                                    (card_link(key, card.number))
                                    span.meta { (task_state(card.state)) }
                                }
                            }
                        }
                    }
                }
            }
            footer {
                span.meta { "The planner answers with a further plan." }
                button.btn type="button" data-action="close-dialog" { "Done" }
            }
        },
    )
}

// ---- the planner's report ----

fn text_list(list: &[String]) -> Markup {
    html! {
        @if list.is_empty() {
            p.meta { "None given" }
        } @else {
            ul { @for entry in list { li.requirement-text { (entry) } } }
        }
    }
}

/// The entries of a list that needs attention, each behind its mark.
fn marked_list(list: &[String], hue: usize, icon: &str) -> Markup {
    html! {
        @if list.is_empty() {
            p.meta { "None given" }
        } @else {
            ul.ini-marked {
                @for entry in list {
                    li { (listing::tile(hue, icon)) span.requirement-text { (entry) } }
                }
            }
        }
    }
}

/// The planner's discovery report: the one of the current version, else the
/// newest, marked as written for an earlier version.
fn report_window(data: &IdeaData) -> Markup {
    let Some(found) = data.discovery.first() else {
        return html! {};
    };
    let report = &found.report;
    let version = data.idea.idea.version;
    let mut about = format!(
        "For version {} by {}",
        found.idea_version,
        data.name(found.created_by)
    );
    if found.idea_version != version {
        about.push_str(&format!("; version {version} has no report yet"));
    }
    let parts = [
        (
            "Already there",
            html! { p.requirement-text { (report.existing) } },
        ),
        (
            "Open questions",
            marked_list(&report.open_questions, 2, listing::ICON_QUESTION),
        ),
        ("Risks", marked_list(&report.risks, 3, listing::ICON_WARN)),
        ("Depends on", text_list(&report.dependencies)),
        ("Other ways", text_list(&report.alternatives)),
    ];
    listing::glance(
        REPORT,
        "What the planner found",
        &about,
        html! {
            section.ini-report data-discovery-version=(found.idea_version) {
                dl.ini-summary {
                    div { dt { "Rough size" } dd { (size_label(report.size)) } }
                    div { dt { "Can it be done" } dd.requirement-text { (report.feasibility) } }
                }
                @for (title, body) in parts {
                    div.ini-part { h3 { (title) } (body) }
                }
            }
            footer {
                @if data.discovery.len() > 1 {
                    span.meta {
                        (listing::count(data.discovery.len() - 1, "earlier report is", "earlier reports are"))
                        " kept in the API."
                    }
                }
                button.btn type="button" data-action="close-dialog" { "Done" }
            }
        },
    )
}

// ---- dropping ----

pub(super) fn may_drop(data: &IdeaData) -> bool {
    data.may_approve && !matches!(data.idea.idea.stage, Stage::Done | Stage::Dropped)
}

fn drop_dialog(data: &IdeaData) -> Markup {
    listing::dialog(
        DROP,
        false,
        html! {
            div {
                (listing::dialog_parts(DROP, "Drop this initiative?",
                    "It closes without being finished and cannot be reopened. Its text and cards stay.", html! {
                    footer {
                        (listing::cancel())
                        (decision_form(data, "dropped", "Drop", "destructive"))
                    }
                }))
            }
        },
    )
}

/// What happens to the unfinished cards of a dropped idea.
fn open_cards_dialog(data: &IdeaData) -> Markup {
    let open = &data.idea.tracing.open_tasks;
    let choices = [
        ("keep", "Keep them", "They stay where they are"),
        ("park", "Park them", "They move to the backlog"),
        ("remove", "Remove them", "Asks for each to be removed"),
    ];
    listing::dialog(
        OPEN_CARDS,
        false,
        html! {
            form method="post" action={ (data.base()) "/open-tasks" } data-busy="Working\u{2026}" {
                (request_field())
                (listing::dialog_parts(OPEN_CARDS, "Open cards",
                    "What happens to the cards that were not finished?", html! {
                    section {
                        fieldset.ini-choices {
                            legend.sr-only { "Cards" }
                            @for card in open {
                                label {
                                    input.input type="checkbox" name="tasks" value=(card.number) checked;
                                    span { (card.issue) " " (card.title) small { (card.column) } }
                                }
                            }
                        }
                        fieldset.ini-choices {
                            legend.sr-only { "What happens to the ticked cards" }
                            @for (value, words, about) in choices {
                                label {
                                    input.input type="radio" name="choice" value=(value) checked[value == "keep"];
                                    span { (words) small { (about) } }
                                }
                            }
                        }
                    }
                    footer { (listing::cancel()) button.btn type="submit" { "Apply" } }
                }))
            }
        },
    )
}

// ---- the evaluation ----

fn after_delivery_word(after: AfterDelivery) -> &'static str {
    match after {
        AfterDelivery::AwaitingEvaluation => "awaiting_evaluation",
        AfterDelivery::EvaluationProposed => "evaluation_proposed",
        AfterDelivery::Evaluated => "evaluated",
    }
}

fn verdict_label(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Met => "Met",
        Verdict::PartlyMet => "Partly met",
        Verdict::NotMet => "Not met",
    }
}

fn verdict_mark(verdict: Verdict) -> Markup {
    let icon = match verdict {
        Verdict::Met => ICON_CHECK,
        Verdict::PartlyMet => listing::ICON_WARN,
        Verdict::NotMet => ICON_X,
    };
    html! {
        span.ini-verdict data-verdict=(verdict.as_str()) { (shell::icon(icon)) (verdict_label(verdict)) }
    }
}

fn evaluation_about(data: &IdeaData, evaluation: &Evaluation) -> String {
    let by = data.name(evaluation.created_by);
    let version = evaluation.idea_version;
    match evaluation.status {
        EvaluationStatus::Proposed => format!("Proposed by {by}, for version {version}"),
        EvaluationStatus::Confirmed => match evaluation
            .confirmed_by
            .filter(|id| *id != evaluation.created_by)
        {
            Some(id) => format!(
                "Written by {by}, confirmed by {}, for version {version}",
                data.name(id)
            ),
            None => format!("Written by {by}, for version {version}"),
        },
    }
}

/// The evaluation of a delivered idea: the current note with its verdicts,
/// Confirm for a proposed one and the way to a new note.
pub(super) fn evaluation_card(data: &IdeaData) -> Markup {
    let tracing = &data.idea.tracing;
    let Some(after) = tracing.after_delivery else {
        return html! {};
    };
    let about = match &tracing.evaluation {
        Some(evaluation) => evaluation_about(data, evaluation),
        None => "How the result compares with the requirements".to_string(),
    };
    let proposed = tracing
        .evaluation
        .as_ref()
        .filter(|e| e.status == EvaluationStatus::Proposed && data.may_approve);
    html! {
        div #evaluation data-after-delivery=(after_delivery_word(after)) {
            (card("evaluation-h", "Evaluation", None, &about, html! {
                @if proposed.is_some() { span.badge data-variant="outline" { "to confirm" } }
            }, html! {
                section {
                    @if let Some(evaluation) = &tracing.evaluation {
                        p.requirement-text data-evaluation=(evaluation.id) { (evaluation.note) }
                        @if !evaluation.outcomes.is_empty() {
                            ul.val-rows.ini-verdicts {
                                @for outcome in &evaluation.outcomes {
                                    li {
                                        (verdict_mark(outcome.verdict))
                                        div.val-what {
                                            (requirement_line(data, outcome.requirement_id))
                                            @if !outcome.remark.is_empty() {
                                                span.val-meta.requirement-text { (outcome.remark) }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    } @else {
                        (quiet(listing::ICON_CHECK_ALL, html! {
                            strong { "Not evaluated yet" }
                            "Say how the result compares with each requirement."
                        }, html! {
                            @if data.may_approve { (open_dialog(EVALUATE, "outline", None, "Write it")) }
                        }))
                    }
                }
                @if tracing.evaluation.is_some() {
                    footer {
                        @if data.may_approve {
                            (open_dialog(EVALUATE, "outline", None, "Write a new one\u{2026}"))
                        } @else {
                            span.ini-note { (NOT_YOURS) }
                        }
                        @if let Some(evaluation) = proposed {
                            form method="post" action={ (data.base()) "/evaluation/confirm" }
                                data-busy="Working\u{2026}" {
                                (request_field())
                                input type="hidden" name="evaluation_id" value=(evaluation.id);
                                button.btn type="submit" { (shell::icon(ICON_CHECK)) "Confirm evaluation" }
                            }
                        }
                    }
                }
            }))
        }
    }
}

/// The note and a verdict per must or should requirement.
fn evaluate_dialog(data: &IdeaData) -> Markup {
    let draft = match &data.draft {
        Some(Draft::Evaluation { note }) => Some(note.as_str()),
        _ => None,
    };
    let verdicts: Vec<(String, Markup)> =
        std::iter::once((String::new(), html! { span { "Not judged" } }))
            .chain(
                [Verdict::Met, Verdict::PartlyMet, Verdict::NotMet]
                    .map(|v| (v.as_str().to_string(), verdict_mark(v))),
            )
            .collect();
    listing::dialog(
        EVALUATE,
        draft.is_some(),
        html! {
            form method="post" action={ (data.base()) "/evaluation" } data-busy="Saving\u{2026}" {
                (request_field())
                (listing::dialog_parts(EVALUATE, "Write the evaluation",
                    "It counts as confirmed and becomes the current one.", html! {
                    section {
                        div.field {
                            label for="evaluation-note" { (label_text("How the result compares", true)) }
                            textarea.textarea #evaluation-note name="note" rows="4" required maxlength="20000" {
                                "\n" (draft.unwrap_or_default())
                            }
                        }
                        @for requirement in data.idea.requirements.iter()
                            .filter(|r| r.kind != RequirementKind::Question) {
                            @let id = requirement.id;
                            div.ini-judge {
                                (picker_field(&format!("verdict-{id}"), &format!("verdict-{id}"),
                                    &requirement.text, &verdicts))
                                input.input type="text" name={ "remark-" (id) } maxlength="2000"
                                    placeholder="Remark (optional)" aria-label={ "Remark on " (requirement.text) };
                            }
                        }
                    }
                    footer { (listing::cancel()) button.btn type="submit" { "Save evaluation" } }
                }))
            }
        },
    )
}

/// The dialogs that the stage of the idea offers the reader.
pub(super) fn dialogs(data: &IdeaData) -> Markup {
    let tracing = &data.idea.tracing;
    html! {
        (report_window(data))
        @if let Some(diff) = &tracing.difference { (difference_window(data, diff)) }
        @if may_drop(data) { (drop_dialog(data)) }
        @if data.may_approve {
            (refuse_dialog(data))
            @if !tracing.open_tasks.is_empty() { (open_cards_dialog(data)) }
            @if tracing.after_delivery.is_some() { (evaluate_dialog(data)) }
        }
    }
}
