//! Markup of the ideas pages (see `ideas.rs`). Every value is escaped by maud;
//! the free text of an idea goes through the Markdown renderer.

use aurora_store::idea_discovery::{Duplicate, DuplicateKind, Match};
use aurora_store::idea_evaluation::{AfterDelivery, EvaluationStatus, Verdict};
use aurora_store::idea_planning::{Proposal, Size};
use aurora_store::idea_replanning::{Change, Difference};
use aurora_store::idea_tracing::{Progress, TaskState};
use aurora_store::ideas::{
    AuthorKind, Idea, IdeaLink, LinkKind, Requirement, RequirementKind, RequirementStatus, Stage,
};
use maud::{Markup, html};

use super::contexts::fresh_request_id;
use super::forms::{flash, label_text};
use super::ideas::{Draft, IdeaData, ListData, is_planned, next_actor, open_questions, progress};
use super::listing;
use super::shell;
use super::view::{Frame, layout};
use crate::markdown;

const KINDS: [RequirementKind; 3] = [
    RequirementKind::Must,
    RequirementKind::Should,
    RequirementKind::Question,
];

const STATUSES: [RequirementStatus; 3] = [
    RequirementStatus::Open,
    RequirementStatus::Answered,
    RequirementStatus::Covered,
];

const LINK_KINDS: [LinkKind; 4] = [
    LinkKind::DependsOn,
    LinkKind::PartOf,
    LinkKind::ConflictsWith,
    LinkKind::Refines,
];

pub(super) fn stage_label(stage: Stage) -> &'static str {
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

fn kind_label(kind: RequirementKind) -> &'static str {
    match kind {
        RequirementKind::Must => "Must",
        RequirementKind::Should => "Should",
        RequirementKind::Question => "Question",
    }
}

fn status_label(status: RequirementStatus) -> &'static str {
    match status {
        RequirementStatus::Open => "Open",
        RequirementStatus::Answered => "Answered",
        RequirementStatus::Covered => "Covered",
    }
}

/// How the link reads from the idea at its start (`outward`) or at its end.
pub(super) fn link_label(kind: LinkKind, outward: bool) -> &'static str {
    match (kind, outward) {
        (LinkKind::DependsOn, true) => "Depends on",
        (LinkKind::DependsOn, false) => "Is needed by",
        (LinkKind::PartOf, true) => "Is part of",
        (LinkKind::PartOf, false) => "Contains",
        (LinkKind::ConflictsWith, _) => "Conflicts with",
        (LinkKind::Refines, true) => "Refines",
        (LinkKind::Refines, false) => "Is refined by",
    }
}

fn author(name: &str, kind: AuthorKind) -> Markup {
    html! {
        "by " (name)
        @if kind == AuthorKind::Assistant {
            " " span.chip.chip-assistant { "Assistant" }
        }
    }
}

fn progress_text(progress: Option<Progress>) -> String {
    match progress {
        None => "Not planned yet".to_string(),
        Some(p) => format!(
            "{} of {} must requirements covered by finished tasks \u{00b7} \
             {} of {} requirements have a task \u{00b7} {} of {} tasks finished",
            p.must_finished, p.must, p.covered, p.requirements, p.tasks_finished, p.tasks
        ),
    }
}

/// The cards that cover a requirement, each with where it stands.
fn covering_tasks(data: &IdeaData, requirement_id: i64) -> Markup {
    let key = &data.project.key;
    let tasks = data
        .idea
        .tracing
        .coverage
        .iter()
        .find(|c| c.requirement_id == requirement_id)
        .map_or(&[][..], |c| &c.tasks[..]);
    html! {
        @if tasks.is_empty() {
            p.rule-meta { "Covering tasks: none linked." }
        } @else {
            p.rule-meta { "Covering tasks:" }
            ul.covering-tasks {
                @for task in tasks {
                    li data-task=(task.issue) {
                        a href={ "/p/" (key) "/" (task.number) } { (task.issue) " " (task.title) }
                        " \u{2013} " (task.column) ", " (task_state(task.state))
                    }
                }
            }
        }
    }
}

fn request_field() -> Markup {
    html! { input type="hidden" name="request_id" value=(fresh_request_id()); }
}

/// The title and text fields, for a new idea and for an edit. The line break
/// before the text keeps a first line break of the text itself.
fn idea_fields(title: &str, body: &str) -> Markup {
    html! {
        div.field {
            label for="idea-title" { (label_text("Title", true)) }
            input #idea-title type="text" name="title" value=(title) required maxlength="200";
        }
        div.field {
            label for="idea-body" { (label_text("Text", false)) }
            textarea #idea-body name="body" rows="8" maxlength="100000" { "\n" (body) }
            p.hint { "Free text; Markdown works." }
        }
    }
}

const STAGES: [Stage; 9] = [
    Stage::Draft,
    Stage::Proposed,
    Stage::Approved,
    Stage::Planning,
    Stage::NeedsAnswers,
    Stage::BreakdownProposed,
    Stage::InDelivery,
    Stage::Done,
    Stage::Dropped,
];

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

fn stage_badge(stage: Stage) -> Markup {
    html! {
        span.badge data-variant="outline" {
            span.dot data-hue=(stage_hue(stage)) aria-hidden="true" {}
            (stage_label(stage))
        }
    }
}

const IDEA_ABOUT: &str =
    "Write it down as it is; the assistant helps turn it into requirements and tasks.";

fn idea_row(key: &str, row: &super::ideas::Row) -> Markup {
    let idea = &row.idea;
    let (who, what) = next_actor(idea, row.offered_done, row.after_delivery);
    html! {
        article.item.idea-row data-variant="outline" role="listitem" data-idea=(idea.number)
            data-filter=(format!("#{} {}", idea.number, idea.title).to_lowercase())
            data-stage=(idea.stage.as_str()) data-next=(who.to_lowercase()) {
            figure { (listing::tile(stage_hue(idea.stage), listing::ICON_IDEA)) }
            section {
                h2 {
                    a href={ "/p/" (key) "/ideas/" (idea.number) } {
                        span.ident { "#" (idea.number) } " " (idea.title)
                    }
                    (stage_badge(idea.stage))
                }
                p.meta {
                    span { "Next: " strong { (who) } " \u{2013} " (what) }
                    span { (author(&row.author, idea.author_kind)) }
                }
            }
            aside {
                @if idea.planner_attention.is_some() {
                    span.badge data-variant="destructive" { "Planner needs attention" }
                }
                @if let Some(after) = row.after_delivery {
                    span.badge data-variant=(if after == AfterDelivery::Evaluated { "secondary" } else { "outline" }) {
                        (after_delivery_label(after))
                    }
                }
                @if row.open_questions > 0 {
                    span.badge data-variant=(if idea.stage == Stage::NeedsAnswers { "destructive" } else { "secondary" }) {
                        (listing::count(row.open_questions, "open question", "open questions"))
                    }
                }
                @match row.progress {
                    Some(p) if p.must > 0 => {
                        span.meta title=(progress_text(row.progress)) {
                            (p.must_finished) " of " (listing::count(p.must, "must", "musts"))
                        }
                        div.progress role="progressbar" aria-label="Must requirements finished"
                            aria-valuemin="0" aria-valuemax="100"
                            aria-valuenow=(p.must_finished * 100 / p.must)
                            data-value=(p.must_finished * 100 / p.must) { span {} }
                    }
                    Some(_) => { span.meta { "No must requirements" } }
                    None => { span.meta { "Not planned yet" } }
                }
            }
        }
    }
}

fn ideas_filter(data: &ListData) -> Markup {
    let mut waiting: Vec<&str> = Vec::new();
    for row in &data.rows {
        let who = next_actor(&row.idea, row.offered_done, row.after_delivery).0;
        if !waiting.contains(&who) {
            waiting.push(who);
        }
    }
    let waiting = waiting
        .into_iter()
        .map(|who| ("next", who.to_lowercase(), html! { (who) }))
        .collect();
    let stages = STAGES
        .iter()
        .filter(|stage| data.rows.iter().any(|row| row.idea.stage == **stage))
        .map(|stage| {
            (
                "stage",
                stage.as_str().to_string(),
                html! { span.dot data-hue=(stage_hue(*stage)) aria-hidden="true" {} (stage_label(*stage)) },
            )
        })
        .collect();
    listing::rules_menu(
        "idea-filter",
        "Stage",
        &[("Waiting for", waiting), ("Stage", stages)],
    )
}

fn new_idea_dialog(data: &ListData) -> Markup {
    let key = &data.project.key;
    let draft = match &data.draft {
        Some(Draft::Idea { title, body }) => Some((title.as_str(), body.as_str())),
        _ => None,
    };
    let (title, body) = draft.unwrap_or_default();
    listing::dialog(
        "new-idea",
        draft.is_some() || data.error.is_some(),
        html! {
            form method="post" action={ "/p/" (key) "/ideas" } data-busy="Saving\u{2026}" {
                (listing::dialog_parts("new-idea", "New idea",
                    "Write it down as it is; requirements and questions come later.", html! {
                    section {
                        (flash(None, data.error.as_deref()))
                        (request_field())
                        div.field {
                            label for="idea-title" { (label_text("Title", true)) }
                            input.input #idea-title type="text" name="title" value=(title) required
                                maxlength="200" placeholder="Offline mode" autocomplete="off";
                        }
                        div.field {
                            label for="idea-body" { (label_text("Text", false)) }
                            textarea.textarea #idea-body name="body" rows="6" maxlength="100000"
                                placeholder="What and why. Markdown works." { "\n" (body) }
                        }
                    }
                    footer {
                        (listing::cancel())
                        button.btn data-variant="primary" type="submit" { "Create idea" }
                    }
                }))
            }
        },
    )
}

pub fn list_page(data: &ListData) -> Markup {
    let key = &data.project.key;
    let mut frame = Frame::new("Ideas", "ideas");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    let count = data.rows.len();
    let questions: usize = data.rows.iter().map(|row| row.open_questions).sum();
    let summary = Some(html! {
        @if count == 0 {
            "No ideas yet."
        } @else {
            (listing::count(count, "idea", "ideas"))
            @if questions > 0 { " · " (listing::count(questions, "open question", "open questions")) }
        }
    });
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.ideas-page #list-page {
                (listing::head("Ideas", summary, html! {
                    @if count > 0 {
                        (listing::filter("Filter ideas", "Filter ideas by title or number"))
                        (ideas_filter(data))
                    }
                    a.btn data-variant="outline" href={ "/p/" (key) "/ideas/graph" } {
                        (shell::icon(listing::ICON_GRAPH)) "Idea graph"
                    }
                }))
                div.item-group.idea-list role="list" {
                    @for row in &data.rows { (idea_row(key, row)) }
                    (listing::new_row("new-idea", "New idea", IDEA_ABOUT))
                }
                (listing::none_found("idea", "Filter by title or number, or clear the ticks."))
                (new_idea_dialog(data))
            }
        },
    )
}

pub fn idea_page(data: &IdeaData) -> Markup {
    let key = &data.project.key;
    let idea = &data.idea.idea;
    let title = format!("Idea #{} {}", idea.number, idea.title);
    let mut frame = Frame::new(&title, "idea");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    let tracing = &data.idea.tracing;
    let (who, what) = next_actor(idea, tracing.offered_done, tracing.after_delivery);
    let name = |id: i64| data.names.get(&id).map_or("", String::as_str);
    layout(
        &frame,
        html! {
            section.page.idea-page {
                p {
                    a href={ "/p/" (key) "/ideas" } { "All ideas" }
                    " \u{00b7} "
                    a href={ "/p/" (key) "/ideas/graph" } { "Idea graph" }
                }
                h1 { "#" (idea.number) " " (idea.title) }
                (flash(data.notice, data.error.as_deref()))
                p {
                    span.chip.idea-stage { (stage_label(idea.stage)) }
                    @if let Some(after) = tracing.after_delivery {
                        " " span.chip.idea-evaluation data-after-delivery=(after_delivery_word(after)) {
                            (after_delivery_label(after))
                        }
                    }
                    " Version " (idea.version)
                    @if let Some(approved) = idea.approved_version {
                        " \u{00b7} Approved version " (approved)
                    }
                }
                p { "Next: " strong { (who) } " \u{2013} " (what) }
                p.rule-meta { (author(name(idea.author_id), idea.author_kind)) }
                p.rule-meta { "Progress: " (progress_text(progress(&data.idea))) }
                @if data.idea.tracing.offered_done {
                    p.notice {
                        "Offered as done: finished tasks cover what this idea requires. "
                        "It stays open until a person confirms it."
                    }
                }
                (attention_section(data))
                (text_section(data))
                (question_section(data))
                (discovery_section(data))
                (proposal_section(data))
                (difference_section(data))
                (open_tasks_section(data))
                (evaluation_section(data))
                (requirement_section(data))
                (link_section(data))
                (decision_section(data))
            }
        },
    )
}

fn attention_label(outcome: &str) -> &'static str {
    match outcome {
        "failed" => "failed",
        "interrupted" => "was interrupted",
        "canceled" => "was canceled",
        _ => "ended without asking or proposing",
    }
}

/// The planner's last run ended without asking or proposing while the idea
/// waits: what happened, a link to the run and, for an approver, Plan again.
fn attention_section(data: &IdeaData) -> Markup {
    let Some(attention) = &data.idea.idea.planner_attention else {
        return html! {};
    };
    let key = &data.project.key;
    let number = data.idea.idea.number;
    html! {
        section.surface-card #planner-attention aria-labelledby="planner-attention-h" {
            h2 #planner-attention-h { "Planner needs attention" }
            p.notice {
                "The planner's "
                a href={ "/p/" (key) "/runs/" (attention.run_id) } { "run " (attention.run_id) }
                " " (attention_label(&attention.outcome)) ": " (attention.reason) ". "
                "It is not started again by itself."
            }
            @if data.may_approve {
                form.agent-form method="post"
                    action={ "/p/" (key) "/ideas/" (number) "/plan-again" }
                    data-busy="Working\u{2026}" {
                    (request_field())
                    div.row { button.btn data-variant="primary" type="submit" { "Plan again" } }
                }
            } @else {
                p.hint { "Only the owner or an approver of this project can plan it again." }
            }
        }
    }
}

/// A decision button. It carries the version on the page, so a decision about
/// text that has changed since is refused.
fn decision_form(data: &IdeaData, stage: &str, label: &str, variant: &str) -> Markup {
    let idea = &data.idea.idea;
    html! {
        form.agent-form method="post"
            action={ "/p/" (data.project.key) "/ideas/" (idea.number) "/decide" }
            data-busy="Working\u{2026}" {
            (request_field())
            input type="hidden" name="stage" value=(stage);
            input type="hidden" name="version" value=(idea.version);
            div.row { button.btn data-variant=(variant) type="submit" { (label) } }
        }
    }
}

/// Approve, drop and confirm done, each only in the stages that allow it.
fn decision_section(data: &IdeaData) -> Markup {
    let idea = &data.idea.idea;
    let edited = idea.stage == Stage::Approved && idea.approved_version != Some(idea.version);
    let approvable = edited || matches!(idea.stage, Stage::Draft | Stage::Proposed);
    let droppable = !matches!(idea.stage, Stage::Done | Stage::Dropped);
    let confirmable = data.idea.tracing.offered_done;
    if !droppable {
        return html! {};
    }
    let questions = open_questions(&data.idea).count();
    html! {
        section.surface-card #decision aria-labelledby="decision-h" {
            h2 #decision-h { "Decision" }
            @if !data.may_approve {
                p.hint {
                    "Only the owner or an approver of this project can approve, drop or confirm this idea done."
                }
            } @else {
                @if approvable {
                    p {
                        "Approving records version " (idea.version) " as the approved one: "
                        "it says that this title, text and list of requirements are what should be built. "
                        "A later edit needs a new approval."
                    }
                    @if let Some(approved) = idea.approved_version.filter(|_| edited) {
                        p.notice {
                            "Version " (approved) " is approved. The idea has been edited since."
                        }
                    }
                    @if questions > 0 {
                        p.notice {
                            "Open questions: " (questions) ". Approving does not answer them."
                        }
                    }
                    (decision_form(data, "approved", &format!("Approve version {}", idea.version),
                        "primary"))
                }
                @if confirmable {
                    p {
                        "Confirming done says the idea has been delivered as intended and closes it. "
                        "This cannot be undone."
                    }
                    (decision_form(data, "done", "Confirm done", "primary"))
                } @else if idea.stage == Stage::InDelivery {
                    p.hint {
                        "Confirming done becomes possible once finished tasks cover every must "
                        "requirement."
                    }
                }
                details {
                    summary { "Drop this idea" }
                    p {
                        "Dropping closes the idea without finishing it. It stays listed with its text "
                        "and requirements, tasks are not changed, and it cannot be reopened."
                    }
                    (decision_form(data, "dropped", "Drop idea", "destructive"))
                }
            }
        }
    }
}

fn text_section(data: &IdeaData) -> Markup {
    let key = &data.project.key;
    let idea = &data.idea.idea;
    let draft = match &data.draft {
        Some(Draft::Idea { title, body }) => Some((title.as_str(), body.as_str())),
        _ => None,
    };
    let (title, body) = draft.unwrap_or((&idea.title, &idea.body));
    html! {
        section.surface-card aria-labelledby="text-h" {
            h2 #text-h { "Text" }
            @if idea.body.trim().is_empty() {
                p.empty { "No text yet." }
            } @else {
                div.markdown { (markdown::render(&idea.body)) }
            }
            @if data.may_edit {
                details open[draft.is_some()] {
                    summary { "Edit title and text" }
                    form.agent-form method="post"
                        action={ "/p/" (key) "/ideas/" (idea.number) "/save" }
                        data-busy="Saving\u{2026}" {
                        (request_field())
                        (idea_fields(title, body))
                        div.row { button.btn data-variant="primary" type="submit" { "Save idea" } }
                    }
                }
            }
        }
    }
}

fn question_section(data: &IdeaData) -> Markup {
    let key = &data.project.key;
    let number = data.idea.idea.number;
    let questions: Vec<&Requirement> = open_questions(&data.idea).collect();
    html! {
        section.surface-card #open-questions aria-labelledby="questions-h" {
            h2 #questions-h { "Open questions (" (questions.len()) ")" }
            @if questions.is_empty() {
                p.empty { "No open questions." }
            } @else {
                @if !data.may_edit {
                    p.hint { "Only a person can answer the questions of an idea past proposed." }
                }
                ol.rule-list.question-list {
                    @for question in questions {
                        li.rule-card.surface-list data-question=(question.id) {
                            p.requirement-text { (question.text) }
                            @if data.may_edit {
                                @let draft = match &data.draft {
                                    Some(Draft::Answer { id, text }) if *id == question.id => text.as_str(),
                                    _ => "",
                                };
                                form.agent-form method="post"
                                    action={ "/p/" (key) "/ideas/" (number) "/requirements/" (question.id) "/answer" }
                                    data-busy="Saving\u{2026}" {
                                    (request_field())
                                    div.field {
                                        label for={ "answer-" (question.id) } { (label_text("Answer", false)) }
                                        textarea id={ "answer-" (question.id) } name="answer" rows="3"
                                            maxlength="20000" { "\n" (draft) }
                                        p.hint {
                                            "The answer is added below the question, which is marked answered. "
                                            "Leave it empty to only mark it answered."
                                        }
                                    }
                                    div.row { button.btn data-variant="primary" type="submit" { "Answer question" } }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn size_label(size: Size) -> &'static str {
    match size {
        Size::Small => "Small",
        Size::Medium => "Medium",
        Size::Large => "Large",
    }
}

fn text_list(list: &[String]) -> Markup {
    html! {
        @if list.is_empty() {
            "None given"
        } @else {
            ul { @for entry in list { li.requirement-text { (entry) } } }
        }
    }
}

/// The planner's discovery report on the idea: the one of its current version,
/// else the newest, marked as written for an earlier version.
fn discovery_section(data: &IdeaData) -> Markup {
    let Some(found) = data.discovery.first() else {
        return html! {};
    };
    let idea = &data.idea.idea;
    let report = &found.report;
    let writer = data.names.get(&found.created_by).map_or("", String::as_str);
    html! {
        section.surface-card #discovery aria-labelledby="discovery-h" data-discovery-version=(found.idea_version) {
            h2 #discovery-h { "Discovery report" }
            p.rule-meta {
                "For version " (found.idea_version) " by " (writer)
                @if found.idea_version != idea.version {
                    " \u{00b7} the idea is at version " (idea.version) " now, which has no report yet"
                }
            }
            dl.proposal-task {
                dt { "Already exists" } dd.requirement-text { (report.existing) }
                dt { "Feasibility" } dd.requirement-text { (report.feasibility) }
                dt { "Dependencies" } dd { (text_list(&report.dependencies)) }
                dt { "Alternatives" } dd { (text_list(&report.alternatives)) }
                dt { "Risks" } dd { (text_list(&report.risks)) }
                dt { "Open questions" } dd { (text_list(&report.open_questions)) }
                dt { "Rough size" } dd { (size_label(report.size)) }
            }
            @if data.discovery.len() > 1 {
                p.hint { (data.discovery.len() - 1) " earlier report(s) are kept and can be read over the API." }
            }
        }
    }
}

fn duplicate_line(data: &IdeaData, proposal: &Proposal, duplicate: &Duplicate) -> Markup {
    let key = &data.project.key;
    let what = match &duplicate.task {
        Some(task) => proposal
            .breakdown
            .tasks
            .iter()
            .find(|t| &t.key == task)
            .map_or(task.clone(), |t| {
                format!("Task \u{201c}{}\u{201d}", t.title)
            }),
        None => "The initiative of this idea".to_string(),
    };
    let how = match duplicate.matched {
        Match::SameTitle => "has the same title as".to_string(),
        Match::SimilarTitle => format!("shares the words {} with", duplicate.shared.join(", ")),
    };
    html! {
        li data-duplicate=(duplicate.target) {
            (what) " " (how) " "
            @match duplicate.kind {
                DuplicateKind::Card => {
                    "the card " (card_link(key, duplicate.id)) " \u{201c}" (duplicate.title) "\u{201d}"
                }
                DuplicateKind::Initiative => {
                    "the initiative \u{201c}" (duplicate.title) "\u{201d}"
                }
            }
            " (" (duplicate.state) ")"
        }
    }
}

/// A requirement of the idea by id, as a short line; a removed one by its id.
fn requirement_line(data: &IdeaData, id: i64) -> Markup {
    match data.idea.requirements.iter().find(|r| r.id == id) {
        Some(r) => {
            html! { span.chip { (kind_label(r.kind)) } " " span.requirement-text { (r.text) } }
        }
        None => html! { "Requirement " (id) " (removed)" },
    }
}

/// A card of the project, `KEY-n`, as a link.
fn card_link(key: &str, number: i64) -> Markup {
    html! { a href={ "/p/" (key) "/" (number) } { (key) "-" (number) } }
}

/// The planner's newest proposal while it is not accepted: its tasks with their
/// dependencies, done-when and the requirements they cover, what it changes on
/// existing cards, what the check found, and accept and refuse.
fn proposal_section(data: &IdeaData) -> Markup {
    let Some(proposal) = data.proposal.as_ref().filter(|p| p.accepted.is_none()) else {
        return html! {};
    };
    let idea = &data.idea.idea;
    let key = &data.project.key;
    let waiting = idea.stage == Stage::BreakdownProposed;
    let breakdown = &proposal.breakdown;
    let proposer = data
        .names
        .get(&proposal.created_by)
        .map_or("", String::as_str);
    let title_of = |task_key: &str| {
        breakdown
            .tasks
            .iter()
            .find(|t| t.key == task_key)
            .map_or(task_key.to_string(), |t| t.title.clone())
    };
    // Coverage that names existing cards (`KEY-n`) rather than new tasks.
    let existing: Vec<(&str, i64)> = breakdown
        .coverage
        .iter()
        .flat_map(|c| c.tasks.iter().map(move |t| (t.as_str(), c.requirement_id)))
        .filter(|(t, _)| !breakdown.tasks.iter().any(|task| task.key == *t))
        .collect();
    html! {
        section.surface-card #proposal aria-labelledby="proposal-h" data-proposal=(proposal.id) {
            h2 #proposal-h {
                @if waiting { "Proposed breakdown" } @else { "Last proposal, sent back" }
            }
            p.rule-meta {
                "Made from version " (proposal.idea_version) " by " (proposer)
                @if proposal.idea_version != idea.version {
                    " \u{00b7} the idea is at version " (idea.version) " now"
                }
            }
            @if !proposal.problems.is_empty() {
                div.notice.proposal-problems {
                    p { strong { "What is wrong with it:" } }
                    ul { @for problem in &proposal.problems { li.requirement-text { (problem) } } }
                }
            }
            @if !proposal.duplicates.is_empty() {
                div.notice.proposal-duplicates {
                    p { strong { "Possible duplicates of existing work:" } }
                    ul { @for duplicate in &proposal.duplicates { (duplicate_line(data, proposal, duplicate)) } }
                    p.hint { "Found by matching titles only. Check them before you accept." }
                }
            }
            @if breakdown.tasks.is_empty() {
                p.empty { "No new tasks." }
            } @else {
                h3 { "New tasks (" (breakdown.tasks.len()) ")" }
                ol.rule-list.proposal-tasks {
                    @for task in &breakdown.tasks {
                        li.rule-card.surface-list data-task-key=(task.key) {
                            p {
                                strong { (task.title) } " "
                                span.chip { (size_label(task.size)) }
                            }
                            dl.proposal-task {
                                dt { "Goal" } dd.requirement-text { (task.goal) }
                                dt { "Done when" } dd.requirement-text { (task.done_when) }
                                dt { "Depends on" }
                                dd {
                                    @if task.depends_on.is_empty() { "Nothing" }
                                    @for (i, dep) in task.depends_on.iter().enumerate() {
                                        @if i > 0 { ", " }
                                        (title_of(dep))
                                    }
                                }
                                dt { "Covers" }
                                dd {
                                    @let covers: Vec<i64> = breakdown.coverage.iter()
                                        .filter(|c| c.tasks.contains(&task.key))
                                        .map(|c| c.requirement_id).collect();
                                    @if covers.is_empty() { "No requirement" }
                                    ul { @for id in covers { li { (requirement_line(data, id)) } } }
                                }
                            }
                        }
                    }
                }
            }
            @if !existing.is_empty() {
                h3 { "Existing cards it counts on" }
                ul {
                    @for (card, requirement) in &existing {
                        li { (card) " covers " (requirement_line(data, *requirement)) }
                    }
                }
            }
            @if !breakdown.changes.is_empty() {
                h3 { "Changes to existing cards" }
                ul.rule-list {
                    @for change in &breakdown.changes {
                        li.rule-card.surface-list data-change=(change.card) {
                            p {
                                (card_link(key, change.card))
                                @if let Some(title) = &change.title { " new title: " strong { (title) } }
                            }
                            dl.proposal-task {
                                dt { "Goal" } dd.requirement-text { (change.goal) }
                                dt { "Done when" } dd.requirement-text { (change.done_when) }
                            }
                        }
                    }
                }
            }
            @if !breakdown.removals.is_empty() {
                h3 { "Cards it no longer needs" }
                ul {
                    @for removal in &breakdown.removals {
                        li data-removal=(removal.card) {
                            (card_link(key, removal.card)) ": " span.requirement-text { (removal.reason) }
                        }
                    }
                }
                p.hint { "Accepting asks for each of these to be removed; none is removed by it." }
            }
            @if waiting {
                (proposal_decision(data, proposal))
            }
        }
    }
}

fn proposal_decision(data: &IdeaData, proposal: &Proposal) -> Markup {
    let base = format!(
        "/p/{}/ideas/{}/proposal",
        data.project.key, data.idea.idea.number
    );
    let new = proposal.breakdown.tasks.len();
    let reason = match &data.draft {
        Some(Draft::Refusal { reason }) => Some(reason.as_str()),
        _ => None,
    };
    html! {
        @if !data.may_approve {
            p.hint { "Only the owner or an approver of this project can accept or refuse the proposal." }
        } @else {
            p {
                "Accepting makes " (listing::count(new, "card", "cards"))
                " under one initiative named after the idea and approves version "
                (proposal.idea_version) "."
            }
            form.agent-form method="post" action={ (base) "/accept" } data-busy="Working\u{2026}" {
                (request_field())
                input type="hidden" name="proposal_id" value=(proposal.id);
                div.row { button.btn data-variant="primary" type="submit" { "Accept proposal" } }
            }
            details open[reason.is_some()] {
                summary { "Refuse with a reason" }
                form.agent-form method="post" action={ (base) "/refuse" } data-busy="Working\u{2026}" {
                    (request_field())
                    input type="hidden" name="proposal_id" value=(proposal.id);
                    div.field {
                        label for="refuse-reason" { (label_text("Reason", true)) }
                        textarea #refuse-reason name="reason" rows="3" required maxlength="20000" {
                            "\n" (reason.unwrap_or_default())
                        }
                        p.hint { "The idea goes back to the planner with this reason." }
                    }
                    div.row { button.btn data-variant="destructive" type="submit" { "Refuse proposal" } }
                }
            }
        }
    }
}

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

/// How the idea differs from the version its cards were planned from.
fn difference_section(data: &IdeaData) -> Markup {
    let Some(diff): Option<&Difference> = data.idea.tracing.difference.as_ref() else {
        return html! {};
    };
    let key = &data.project.key;
    html! {
        section.surface-card #difference aria-labelledby="difference-h" {
            h2 #difference-h { "Changed since the planned version" }
            p {
                "The cards were planned from version " (diff.from_version)
                "; the idea is at version " (diff.to_version) " now."
            }
            @if diff.text_changed {
                p { "The title or the text changed." }
            }
            @if !diff.requirements.is_empty() {
                ul.rule-list.difference-list {
                    @for change in &diff.requirements {
                        li.rule-card.surface-list data-change=(change.requirement_id) {
                            p { strong { (change_label(change.change)) } " " span.chip { (kind_label(change.kind)) } }
                            @if let (Some(kind), Some(text)) = (change.was_kind, &change.was_text) {
                                p { "Was " span.chip { (kind_label(kind)) } }
                                p.requirement-text.was { del { (text) } }
                                p { "Now" }
                                p.requirement-text { ins { (change.text) } }
                            } @else if change.change == Change::Removed {
                                p.requirement-text { del { (change.text) } }
                            } @else {
                                p.requirement-text { (change.text) }
                            }
                        }
                    }
                }
            }
            @if !diff.affected.is_empty() {
                h3 { "Cards that cover a changed or removed requirement" }
                ul {
                    @for card in &diff.affected {
                        li data-affected=(card.issue) {
                            (card_link(key, card.number)) " " (card.title) " \u{2013} " (task_state(card.state))
                        }
                    }
                }
            }
            p.hint { "The planner answers this with a further proposal, which shows above once it is made." }
        }
    }
}

/// What happens to the unfinished cards of a dropped idea.
fn open_tasks_section(data: &IdeaData) -> Markup {
    let open = &data.idea.tracing.open_tasks;
    if data.idea.idea.stage != Stage::Dropped || open.is_empty() {
        return html! {};
    }
    let key = &data.project.key;
    let number = data.idea.idea.number;
    html! {
        section.surface-card #open-tasks aria-labelledby="open-tasks-h" {
            h2 #open-tasks-h { "Open cards of the dropped idea" }
            p { "These cards are not finished, and nobody has said yet what happens to them." }
            @if !data.may_approve {
                ul {
                    @for card in open {
                        li { (card_link(key, card.number)) " " (card.title) " \u{2013} " (card.column) }
                    }
                }
                p.hint { "Only the owner or an approver of this project can decide on them." }
            } @else {
                form.agent-form method="post" action={ "/p/" (key) "/ideas/" (number) "/open-tasks" }
                    data-busy="Working\u{2026}" {
                    (request_field())
                    fieldset {
                        legend { "Cards" }
                        @for card in open {
                            label.open-task {
                                input.input type="checkbox" name="tasks" value=(card.number) checked;
                                (key) "-" (card.number) " " (card.title) " \u{2013} " (card.column)
                            }
                        }
                    }
                    fieldset {
                        legend { "What happens to the ticked cards" }
                        label { input.input type="radio" name="choice" value="keep" required; "Keep them as they are" }
                        label { input.input type="radio" name="choice" value="park" required; "Park them in a backlog column" }
                        label { input.input type="radio" name="choice" value="remove" required; "Ask for them to be removed" }
                    }
                    div.row { button.btn data-variant="primary" type="submit" { "Apply to the ticked cards" } }
                }
            }
        }
    }
}

fn after_delivery_label(after: AfterDelivery) -> &'static str {
    match after {
        AfterDelivery::AwaitingEvaluation => "Awaiting evaluation",
        AfterDelivery::EvaluationProposed => "Evaluation proposed",
        AfterDelivery::Evaluated => "Evaluated",
    }
}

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

/// The evaluation of a delivered idea: where it stands, the current note with
/// its verdicts, Confirm for a proposed one and the form for a new note.
fn evaluation_section(data: &IdeaData) -> Markup {
    let tracing = &data.idea.tracing;
    let Some(after) = tracing.after_delivery else {
        return html! {};
    };
    let name = |id: i64| data.names.get(&id).map_or("", String::as_str);
    let base = format!(
        "/p/{}/ideas/{}/evaluation",
        data.project.key, data.idea.idea.number
    );
    html! {
        section.surface-card #evaluation aria-labelledby="evaluation-h" data-after-delivery=(after_delivery_word(after)) {
            h2 #evaluation-h { "Evaluation" }
            @match after {
                AfterDelivery::AwaitingEvaluation => p.notice {
                    "This idea is delivered. Nobody has compared the outcome with the "
                    "requirements yet."
                },
                AfterDelivery::EvaluationProposed => p.notice {
                    "An agent proposed the evaluation below. It counts once a person confirms it."
                },
                AfterDelivery::Evaluated => {},
            }
            @if let Some(evaluation) = &tracing.evaluation {
                p.rule-meta {
                    @match evaluation.status {
                        EvaluationStatus::Proposed => {
                            "Proposed by " (name(evaluation.created_by))
                        }
                        EvaluationStatus::Confirmed => {
                            "Written by " (name(evaluation.created_by))
                            @if let Some(by) = evaluation.confirmed_by.filter(|by| *by != evaluation.created_by) {
                                ", confirmed by " (name(by))
                            }
                        }
                    }
                    " \u{00b7} version " (evaluation.idea_version)
                }
                div.requirement-text data-evaluation=(evaluation.id) { (evaluation.note) }
                @if !evaluation.outcomes.is_empty() {
                    ul.evaluation-outcomes {
                        @for outcome in &evaluation.outcomes {
                            li data-verdict=(outcome.verdict.as_str()) {
                                strong { (verdict_label(outcome.verdict)) } ": "
                                (requirement_line(data, outcome.requirement_id))
                                @if !outcome.remark.is_empty() {
                                    " \u{2013} " span.requirement-text { (outcome.remark) }
                                }
                            }
                        }
                    }
                }
                @if evaluation.status == EvaluationStatus::Proposed && data.may_approve {
                    form.agent-form method="post" action={ (base) "/confirm" } data-busy="Working\u{2026}" {
                        (request_field())
                        input type="hidden" name="evaluation_id" value=(evaluation.id);
                        div.row { button.btn data-variant="primary" type="submit" { "Confirm evaluation" } }
                    }
                }
            }
            @if data.may_approve {
                (evaluation_form(data, &base, after == AfterDelivery::AwaitingEvaluation))
            } @else {
                p.hint { "Only the owner or an approver of this project can write or confirm the evaluation." }
            }
        }
    }
}

/// The note and a verdict per must or should requirement, open while the
/// idea has no note yet or a refused note is shown again.
fn evaluation_form(data: &IdeaData, action: &str, first: bool) -> Markup {
    let draft = match &data.draft {
        Some(Draft::Evaluation { note }) => Some(note.as_str()),
        _ => None,
    };
    let judged = data
        .idea
        .requirements
        .iter()
        .filter(|r| r.kind != RequirementKind::Question);
    html! {
        details open[first || draft.is_some()] {
            summary { @if first { "Write the evaluation" } @else { "Write a new evaluation" } }
            form.agent-form method="post" action=(action) data-busy="Working\u{2026}" {
                (request_field())
                div.field {
                    label for="evaluation-note" { (label_text("How the outcome compares with the requirements", true)) }
                    textarea #evaluation-note name="note" rows="5" required maxlength="20000" {
                        "\n" (draft.unwrap_or_default())
                    }
                }
                @for requirement in judged {
                    @let verdict = format!("verdict-{}", requirement.id);
                    @let remark = format!("remark-{}", requirement.id);
                    fieldset.field {
                        legend { (requirement_line(data, requirement.id)) }
                        select id=(verdict) name=(verdict) aria-label="Verdict" {
                            option value="" { "Not judged" }
                            @for v in [Verdict::Met, Verdict::PartlyMet, Verdict::NotMet] {
                                option value=(v.as_str()) { (verdict_label(v)) }
                            }
                        }
                        input type="text" id=(remark) name=(remark) maxlength="2000"
                            placeholder="Remark (optional)" aria-label="Remark";
                    }
                }
                p.hint { "Your note is confirmed when you save it. It becomes the current evaluation." }
                div.row { button.btn data-variant="primary" type="submit" { "Save evaluation" } }
            }
        }
    }
}

fn kind_select(id: &str, chosen: RequirementKind) -> Markup {
    html! {
        div.field {
            label for=(id) { "Kind" }
            select id=(id) name="kind" {
                @for kind in KINDS {
                    option value=(kind.as_str()) selected[kind == chosen] { (kind_label(kind)) }
                }
            }
        }
    }
}

/// A one-button form, so it works without the script.
fn button_form(action: &str, field: Option<(&str, &str)>, label: &str, variant: &str) -> Markup {
    html! {
        form.switch-form method="post" action=(action) data-busy="Working\u{2026}" {
            (request_field())
            @if let Some((name, value)) = field {
                input type="hidden" name=(name) value=(value);
            }
            button.btn data-variant=(variant) type="submit" { (label) }
        }
    }
}

fn requirement_card(data: &IdeaData, index: usize, requirement: &Requirement) -> Markup {
    let idea = &data.idea.idea;
    let id = requirement.id;
    let base = format!(
        "/p/{}/ideas/{}/requirements/{id}",
        data.project.key, idea.number
    );
    let draft = match &data.draft {
        Some(Draft::Requirement {
            id: Some(of),
            text,
            kind,
            status,
        }) if *of == id => Some((text.as_str(), *kind, *status)),
        _ => None,
    };
    let (text, kind, status) = draft.unwrap_or((
        requirement.text.as_str(),
        requirement.kind,
        requirement.status,
    ));
    let name = data
        .names
        .get(&requirement.author_id)
        .map_or("", String::as_str);
    let last = index + 1 == data.idea.requirements.len();
    html! {
        li.rule-card.requirement.surface-list id={ "req-" (id) } data-kind=(requirement.kind.as_str())
            data-status=(requirement.status.as_str()) {
            p {
                span.chip { (kind_label(requirement.kind)) }
                " "
                span.chip { (status_label(requirement.status)) }
            }
            p.requirement-text { (requirement.text) }
            p.rule-meta { (author(name, requirement.author_kind)) }
            @if is_planned(&data.idea) && requirement.kind != RequirementKind::Question {
                (covering_tasks(data, requirement.id))
            }
            @if data.may_edit {
                div.row {
                    @if requirement.status == RequirementStatus::Open {
                        (button_form(&format!("{base}/status"), Some(("status", "answered")),
                            "Mark answered", "outline"))
                    } @else {
                        (button_form(&format!("{base}/status"), Some(("status", "open")),
                            "Open again", "outline"))
                    }
                    @if index > 0 {
                        (button_form(&format!("{base}/move"), Some(("direction", "up")),
                            "Move up", "outline"))
                    }
                    @if !last {
                        (button_form(&format!("{base}/move"), Some(("direction", "down")),
                            "Move down", "outline"))
                    }
                }
                details open[draft.is_some()] {
                    summary { "Edit" }
                    form.agent-form method="post" action={ (base) "/save" } data-busy="Saving\u{2026}" {
                        (request_field())
                        div.field {
                            label for={ "req-text-" (id) } { (label_text("Requirement", true)) }
                            textarea id={ "req-text-" (id) } name="text" rows="3" required
                                maxlength="20000" { "\n" (text) }
                        }
                        (kind_select(&format!("req-kind-{id}"), kind))
                        div.field {
                            label for={ "req-status-" (id) } { "Status" }
                            select id={ "req-status-" (id) } name="status" {
                                @for option in STATUSES {
                                    option value=(option.as_str()) selected[option == status] {
                                        (status_label(option))
                                    }
                                }
                            }
                        }
                        div.row { button.btn data-variant="primary" type="submit" { "Save requirement" } }
                    }
                    (button_form(&format!("{base}/remove"), None, "Remove requirement", "destructive"))
                }
            }
        }
    }
}

fn requirement_section(data: &IdeaData) -> Markup {
    let key = &data.project.key;
    let idea = &data.idea.idea;
    let draft = match &data.draft {
        Some(Draft::Requirement {
            id: None,
            text,
            kind,
            ..
        }) => Some((text.as_str(), *kind)),
        _ => None,
    };
    let (text, kind) = draft.unwrap_or(("", RequirementKind::Must));
    html! {
        section.surface-card aria-labelledby="requirements-h" {
            h2 #requirements-h { "Requirements" }
            @if !is_planned(&data.idea) {
                p.hint { "The tasks that cover each requirement show here once the idea is planned." }
            }
            @if data.idea.requirements.is_empty() {
                p.empty { "No requirements yet." }
            } @else {
                ol.rule-list.requirement-list {
                    @for (index, requirement) in data.idea.requirements.iter().enumerate() {
                        (requirement_card(data, index, requirement))
                    }
                }
            }
            @if data.may_edit {
                form #add-requirement.agent-form method="post"
                    action={ "/p/" (key) "/ideas/" (idea.number) "/requirements" }
                    data-busy="Saving\u{2026}" {
                    (request_field())
                    div.field {
                        label for="new-requirement" { (label_text("New requirement", true)) }
                        textarea #new-requirement name="text" rows="3" required maxlength="20000" {
                            "\n" (text)
                        }
                    }
                    (kind_select("new-requirement-kind", kind))
                    div.row { button.btn data-variant="primary" type="submit" { "Add requirement" } }
                }
            }
        }
    }
}

fn link_row(data: &IdeaData, link: &IdeaLink) -> Markup {
    let key = &data.project.key;
    let number = data.idea.idea.number;
    let outward = link.from == number;
    let other = if outward { link.to } else { link.from };
    let found: Option<&Idea> = data.all.iter().find(|idea| idea.number == other);
    html! {
        li.rule-card.surface-list data-link=(link.id) {
            p {
                (link_label(link.kind, outward)) " "
                a href={ "/p/" (key) "/ideas/" (other) } {
                    "#" (other)
                    @if let Some(idea) = found { " " (idea.title) }
                }
                @if let Some(idea) = found {
                    " " span.chip.idea-stage { (stage_label(idea.stage)) }
                }
            }
            @if data.may_edit {
                (button_form(&format!("/p/{key}/ideas/{number}/links/{}/remove", link.id), None,
                    "Remove link", "outline"))
            }
        }
    }
}

fn link_section(data: &IdeaData) -> Markup {
    let key = &data.project.key;
    let number = data.idea.idea.number;
    let others: Vec<&Idea> = data.all.iter().filter(|i| i.number != number).collect();
    html! {
        section.surface-card #links aria-labelledby="links-h" {
            h2 #links-h { "Links to other ideas" }
            @if data.idea.links.is_empty() {
                p.empty { "No links yet." }
            } @else {
                ul.rule-list {
                    @for link in &data.idea.links { (link_row(data, link)) }
                }
            }
            @if data.may_edit && !others.is_empty() {
                form.agent-form method="post" action={ "/p/" (key) "/ideas/" (number) "/links" }
                    data-busy="Saving\u{2026}" {
                    (request_field())
                    div.field {
                        label for="link-kind" { "This idea" }
                        select #link-kind name="kind" {
                            @for kind in LINK_KINDS {
                                option value=(kind.as_str()) { (link_label(kind, true)) }
                            }
                        }
                    }
                    div.field {
                        label for="link-to" { "Other idea" }
                        select #link-to name="to" {
                            @for other in &others {
                                option value=(other.number) { "#" (other.number) " " (other.title) }
                            }
                        }
                    }
                    div.row { button.btn data-variant="primary" type="submit" { "Link ideas" } }
                }
            }
        }
    }
}
