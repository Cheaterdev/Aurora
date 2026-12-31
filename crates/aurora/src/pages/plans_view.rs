//! Ideas and plans (see `aurora_store::plans`): their two blocks on the
//! dashboard, the dialog for a new idea, and a card's tree in its window.

use aurora_store::auth::Role;
use aurora_store::cycles::CycleState;
use aurora_store::plans::{Idea, Overview, Plan, Task, TaskState};
use aurora_store::projects::{Project, StateType};
use maud::{Markup, html};

use super::chats_view::{self, CardChats};
use super::dashboard_view::{card_head, mark, meter, quiet};
use super::data::IssueData;
use super::project_settings_view::head_text;
use super::time::when_tag;
use super::view::{cost_text, project_hue};
use super::{listing, shell};

const NEW_IDEA: &str = "new-idea";

/// Where a card's window opens, on its project's board.
fn window_of(project: &str, number: i64, section: &str) -> String {
    format!("/p/{project}#card-{number}/{section}")
}

fn tasks_word(n: usize) -> String {
    listing::count(n, "task", "tasks")
}

fn waits_word(n: usize) -> String {
    format!("{n} {} for you", if n == 1 { "waits" } else { "wait" })
}

/// How many tasks are done, at work, waiting for a person and not started.
fn counts(tasks: &[Task]) -> [usize; 4] {
    let mut counts = [0; 4];
    for task in tasks {
        let at = match task.state {
            TaskState::Done => 0,
            TaskState::Running | TaskState::InProgress => 1,
            TaskState::Waits => 2,
            TaskState::NotStarted => 3,
        };
        counts[at] += 1;
    }
    counts
}

fn progress_words(tasks: &[Task]) -> String {
    let [done, running, waits, open] = counts(tasks);
    if open == tasks.len() {
        return format!("{}, none started", tasks_word(open));
    }
    let mut words = vec![format!("{done} of {} done", tasks.len())];
    if running > 0 {
        words.push(format!("{running} running"));
    }
    if waits > 0 {
        words.push(waits_word(waits));
    }
    if open > 0 {
        words.push(format!("{open} not started"));
    }
    words.join(" \u{b7} ")
}

fn progress_meter(tasks: &[Task]) -> Markup {
    let [done, running, waits, _] = counts(tasks).map(|n| i64::try_from(n).unwrap_or(0));
    meter(
        &[
            (done, "dash-ok"),
            (running, "dash-time"),
            (waits, "dash-wait"),
        ],
        i64::try_from(tasks.len()).unwrap_or(0),
        &progress_words(tasks),
    )
}

fn first_waiting(tasks: &[Task]) -> Option<i64> {
    tasks
        .iter()
        .find(|task| task.state == TaskState::Waits)
        .map(|task| task.number)
}

/// The line under the dashboard's title; `None` while nothing is planned.
pub(super) fn summary(overview: &Overview) -> Option<String> {
    if overview.ideas.is_empty() && overview.plans.is_empty() {
        return None;
    }
    let waiting = overview
        .plans
        .iter()
        .filter(|plan| first_waiting(&plan.tasks).is_some())
        .count();
    let mut words = format!(
        "{} \u{b7} {}",
        listing::count(overview.ideas.len(), "idea", "ideas"),
        listing::count(overview.plans.len(), "plan", "plans"),
    );
    if waiting > 0 {
        words.push_str(&format!(", {}", waits_word(waiting)));
    }
    Some(words)
}

pub(super) fn new_idea_button() -> Markup {
    html! {
        button.btn data-variant="primary" type="button" data-action="open-dialog" data-dialog=(NEW_IDEA) {
            (shell::icon(listing::ICON_PLUS)) "New idea"
        }
    }
}

/// The two blocks at the top of the dashboard.
pub(super) fn blocks(overview: &Overview) -> Markup {
    if overview.ideas.is_empty() && overview.plans.is_empty() {
        return html! {
            div.empty.plans-empty {
                header {
                    (mark(2, listing::ICON_IDEA))
                    h2 { "Nothing planned yet" }
                    p { "Describe what you want built. You plan it in a chat, then approve the plan." }
                }
                section { (new_idea_button()) }
            }
        };
    }
    let ideas = i64::try_from(overview.ideas.len()).unwrap_or(0);
    let plans = i64::try_from(overview.plans.len()).unwrap_or(0);
    html! {
        section.card.dash-card aria-labelledby="ideas-h" {
            (card_head("ideas-h", "Ideas", (ideas > 0).then_some(ideas), html! {}))
            section {
                @if overview.ideas.is_empty() {
                    (quiet(listing::ICON_IDEA, html! { "No idea is being planned." }))
                } @else {
                    ul.plan-grid {
                        @for idea in &overview.ideas { (idea_card(idea)) }
                    }
                }
            }
        }
        section.card.dash-card aria-labelledby="plans-h" {
            (card_head("plans-h", "Plans and builds", (plans > 0).then_some(plans), html! {}))
            section {
                @if overview.plans.is_empty() {
                    (quiet(listing::ICON_TREE, html! { "No plan is approved or being built." }))
                } @else {
                    ul.plan-grid {
                        @for plan in &overview.plans { (plan_card(plan)) }
                    }
                }
            }
        }
    }
}

fn idea_card(idea: &Idea) -> Markup {
    let card = &idea.card;
    let chat = idea.chat.as_ref();
    let section = chat.map_or_else(|| "task".to_string(), |chat| format!("chat-{}", chat.id));
    let section = if card.tasks.is_empty() {
        section
    } else {
        "tree".to_string()
    };
    let href = window_of(&card.project, card.number, &section);
    html! {
        li.plan-card data-kind="idea" {
            div.plan-head {
                (mark(2, listing::ICON_IDEA))
                div {
                    h3 { a href=(href) { (card.title) } }
                    p.meta {
                        @if card.state_type == StateType::Proposal { "Proposal" } @else { "Idea" }
                        " \u{b7} " (card.project) "-" (card.number) " \u{b7} " (card.project_name)
                    }
                }
            }
            p {
                @if !card.tasks.is_empty() {
                    (tasks_word(card.tasks.len())) " proposed. The plan waits for your approval."
                } @else if chat.is_some_and(|chat| chat.answering) {
                    "The planner is answering."
                } @else if chat.is_some_and(|chat| chat.from_team) {
                    "The planner waits for your answer."
                } @else if chat.is_some_and(|chat| chat.said.is_some()) {
                    "The planner has not answered."
                } @else {
                    "Not planned yet."
                }
            }
            div.plan-foot {
                span.meta {
                    @if let Some(said) = chat.and_then(|chat| chat.said) {
                        "Last message " (when_tag(said))
                    } @else {
                        "Added " (when_tag(card.created))
                    }
                }
                @if !card.tasks.is_empty() {
                    a.btn data-variant="primary" data-size="sm" href=(href) { "Review the plan" }
                } @else if chat.is_some() {
                    a.btn data-variant="primary" data-size="sm" href=(href) { "Continue planning" }
                } @else if let Some(planner) = idea.planner {
                    button.btn data-variant="outline" data-size="sm" type="button"
                        data-action="start-planning" data-project=(card.project)
                        data-number=(card.number) data-agent=(planner) { "Start planning" }
                } @else {
                    a.btn data-variant="outline" data-size="sm" href=(href) { "Open" }
                }
            }
        }
    }
}

fn plan_card(plan: &Plan) -> Markup {
    let [done, _, _, open] = counts(&plan.tasks);
    let all_done = done == plan.tasks.len();
    let finished = plan.state_type == StateType::Completed;
    let added = plan.tasks.iter().any(|task| task.proposed);
    let not_started = open == plan.tasks.len();
    let approved = matches!(plan.state_type, StateType::Backlog | StateType::Unstarted);
    let tree = window_of(&plan.project, plan.number, "tree");
    html! {
        li.plan-card {
            div.plan-head {
                span.project-tile data-hue=(project_hue(&plan.project)) aria-hidden="true" {
                    (plan.project)
                }
                div {
                    h3 { a href=(tree) { (plan.title) } }
                    p.meta {
                        (plan.project) "-" (plan.number) " \u{b7} "
                        @if finished {
                            "done " (when_tag(plan.moved.unwrap_or(plan.created)))
                            @if plan.check == Some(TaskState::Done) { " \u{b7} checked as a whole" }
                        } @else {
                            (plan.cycle.as_deref().unwrap_or(&plan.column))
                            @if all_done { " \u{b7} all tasks done" }
                            @else if !not_started { " \u{b7} building" }
                            @else if approved { " \u{b7} approved" }
                        }
                    }
                }
            }
            (progress_meter(&plan.tasks))
            p.meta { (progress_words(&plan.tasks)) }
            div.plan-foot {
                span.meta {
                    @if plan.cost.runs == 0 {
                        "Added " (when_tag(plan.created))
                    } @else if plan.cost.runs_with_cost == 0 {
                        "Cost not reported"
                    } @else {
                        (cost_text(plan.cost.cost_micros))
                        @if !finished { " so far" }
                        @if plan.cost.runs_with_cost < plan.cost.runs { ", not all runs reported" }
                    }
                }
                @if let Some(waiting) = first_waiting(&plan.tasks) {
                    a.btn data-variant="primary" data-size="sm"
                        href=(window_of(&plan.project, waiting, "task")) { "Answer" }
                } @else if added {
                    a.btn data-variant="primary" data-size="sm" href=(tree) { "Review the new tasks" }
                } @else if approved && not_started && plan.cycle.is_none() {
                    a.btn data-variant="outline" data-size="sm" href=(tree) { "Add to a cycle" }
                } @else {
                    a.btn data-variant="outline" data-size="sm" href=(tree) { "Open" }
                }
            }
        }
    }
}

pub(super) fn new_idea_dialog(projects: &[Project]) -> Markup {
    html! {
        dialog.dialog id=(NEW_IDEA) aria-labelledby="new-idea-h" {
            div {
                header {
                    h2 #new-idea-h { "New idea" }
                    p { "Say what you want built. You plan it in a chat before anything is built." }
                }
                @if projects.is_empty() {
                    section { p { "An idea belongs to a project, and there is none yet." } }
                    footer {
                        button.btn type="button" data-variant="outline" data-action="close-dialog" {
                            "Cancel"
                        }
                        a.btn data-variant="primary" href="/" { "Create a project" }
                    }
                } @else {
                    form data-form="new-idea" {
                        section {
                            div.field {
                                label.label for="new-idea-project" { "Project" }
                                select.select #new-idea-project name="project" {
                                    @for project in projects {
                                        option value=(project.key) { (project.name) }
                                    }
                                }
                            }
                            div.field {
                                label.label for="new-idea-title" { "Title" }
                                input.input #new-idea-title name="title" required maxlength="300"
                                    autocomplete="off";
                            }
                            div.field {
                                label.label for="new-idea-description" {
                                    "What do you want? " span.optional { "(optional)" }
                                }
                                textarea.textarea #new-idea-description name="description" rows="4"
                                    maxlength="50000" {}
                            }
                            p.field-msg role="alert" {}
                        }
                        footer {
                            button.btn type="button" data-variant="outline" data-action="close-dialog" {
                                "Cancel"
                            }
                            button.btn type="submit" data-variant="primary" { "Add idea" }
                        }
                    }
                }
            }
        }
    }
}

/// A card that has a tree, or is an idea that may get one.
pub struct CardPlan {
    pub tasks: Vec<Task>,
    /// See [`aurora_store::plans::check`].
    pub check: Option<TaskState>,
    /// The plan that waits for approval, as this window shows it; see
    /// [`aurora_store::plan_approval::Pending::fingerprint`].
    pub shown: Option<String>,
}

fn state_of(data: &IssueData) -> Option<StateType> {
    let column = data.detail.issue.column_id;
    data.columns
        .iter()
        .find(|c| c.id == column)
        .map(|c| c.state_type)
}

/// The column's name, or the cycle that holds the card.
fn standing(data: &IssueData) -> &str {
    let issue = &data.detail.issue;
    let cycle = data.cycles.iter().find(|c| Some(c.id) == issue.cycle_id);
    match cycle {
        Some(cycle) => &cycle.name,
        None => data
            .columns
            .iter()
            .find(|c| c.id == issue.column_id)
            .map_or("", |c| c.name.as_str()),
    }
}

fn words(data: &IssueData, plan: &CardPlan) -> String {
    let added = plan.tasks.iter().filter(|task| task.proposed).count();
    if added > 0 && !state_of(data).is_some_and(StateType::is_held) {
        return format!(
            "{added} new {} for your approval",
            if added == 1 {
                "task waits"
            } else {
                "tasks wait"
            }
        );
    }
    match state_of(data) {
        Some(StateType::Idea) if plan.tasks.is_empty() => {
            "Nothing under an idea can be started".to_string()
        }
        Some(state) if state.is_held() => format!("{} proposed", tasks_word(plan.tasks.len())),
        _ => progress_words(&plan.tasks),
    }
}

/// The person's approval of the plan that `shown` names. `added`: only tasks
/// added after an earlier approval wait.
pub(super) fn approve_button(shown: &str, added: bool) -> Markup {
    html! {
        button.btn data-variant="primary" data-size="sm" type="button"
            data-action="approve-plan" data-shown=(shown) {
            @if added { "Approve the new tasks" } @else { "Approve the plan" }
        }
    }
}

/// The one thing to do next with the card.
fn action(data: &IssueData, plan: &CardPlan, chats: Option<&CardChats>) -> Markup {
    let issue = &data.detail.issue;
    let state = state_of(data);
    let person = data.user.kind == "human";
    if issue.archived || !person {
        return html! {};
    }
    let held = state.is_some_and(StateType::is_held);
    if held && plan.tasks.is_empty() {
        return html! { @if let Some(chats) = chats { (chats_view::plan_button(chats)) } };
    }
    if let Some(shown) = &plan.shown {
        return approve_button(shown, !held);
    }
    if let Some(waiting) = first_waiting(&plan.tasks) {
        return html! {
            a.btn data-variant="primary" data-size="sm"
                href={ "/p/" (data.project.key) "/" (waiting) } { "Answer" }
        };
    }
    let waits_for_a_cycle = matches!(state, Some(StateType::Backlog | StateType::Unstarted))
        && issue.cycle_id.is_none()
        && !plan.tasks.is_empty()
        && plan.tasks.iter().all(|t| t.state == TaskState::NotStarted);
    if !waits_for_a_cycle {
        return html! {};
    }
    // The card's cycle field is the owner's, and only there with a cycle open.
    let open = data.cycles.iter().any(|c| c.state != CycleState::Closed);
    html! {
        @if !open {
            a.btn data-variant="primary" data-size="sm" data-leave
                href={ "/p/" (data.project.key) "/cycles" } { "Add to a cycle" }
        } @else if data.user.role == Role::Owner {
            button.btn data-variant="primary" data-size="sm" type="button"
                data-action="pick-cycle" { "Add to a cycle" }
        }
    }
}

/// Under the card's title, in its Details.
pub(super) fn card_summary(data: &IssueData, plan: &CardPlan, chats: Option<&CardChats>) -> Markup {
    html! {
        div.plan-summary data-plan="summary" {
            p.card-badges {
                span.badge data-variant="outline" { (standing(data)) }
                span.meta { (words(data, plan)) }
            }
            (action(data, plan, chats))
        }
    }
}

fn state_word(state: TaskState, idea: bool) -> &'static str {
    match state {
        _ if idea => "Proposed",
        TaskState::NotStarted => "Not started",
        TaskState::Running => "Running",
        TaskState::InProgress => "In progress",
        TaskState::Waits => "Waits for you",
        TaskState::Done => "Done",
    }
}

/// The last row of a top card's tree.
fn check_row(project: &str, number: i64, state: TaskState, idea: bool) -> Markup {
    html! {
        li {
            div.tree-row {
                a href={ "/p/" (project) "/" (number) } { "Check the whole feature" }
                span.meta { "runs after the last task" }
                span.chip data-s=(state_word(state, idea)) { (state_word(state, idea)) }
            }
        }
    }
}

/// The rows of one level, each with what is under it, and `last` after them.
fn branch(project: &str, tasks: &[Task], idea: bool, last: Markup) -> Markup {
    let level = tasks.first().map_or(0, |task| task.depth);
    let starts: Vec<usize> = (0..tasks.len())
        .filter(|&at| tasks[at].depth == level)
        .collect();
    html! {
        ul {
            @for (n, &at) in starts.iter().enumerate() {
                @let task = &tasks[at];
                @let under = &tasks[at + 1..starts.get(n + 1).copied().unwrap_or(tasks.len())];
                li {
                    div.tree-row {
                        a href={ "/p/" (project) "/" (task.number) } {
                            span.ident { (project) "-" (task.number) } " " (task.title)
                        }
                        @if !task.waits_for.is_empty() {
                            span.meta {
                                "waits for "
                                @for (i, number) in task.waits_for.iter().enumerate() {
                                    @if i > 0 { ", " }
                                    (project) "-" (number)
                                }
                            }
                        }
                        span.chip data-s=(state_word(task.state, idea || task.proposed)) {
                            (state_word(task.state, idea || task.proposed))
                        }
                    }
                    @if !under.is_empty() { (branch(project, under, idea, html! {})) }
                }
            }
            (last)
        }
    }
}

/// The inside of the card window's Tasks section.
pub(super) fn tree_part(data: &IssueData, plan: &CardPlan, chats: Option<&CardChats>) -> Markup {
    let idea = state_of(data).is_some_and(StateType::is_held);
    let started = plan
        .tasks
        .iter()
        .any(|task| task.state != TaskState::NotStarted);
    html! {
        div data-plan="tree" {
            (head_text("Tasks", html! { (words(data, plan)) }, action(data, plan, chats)))
            @if !idea && started { (progress_meter(&plan.tasks)) }
            @if plan.tasks.is_empty() {
                (quiet(listing::ICON_TREE, html! {
                    strong { "No tasks yet" }
                    " The planner makes them in the planning chat, when the open questions are settled."
                }))
            } @else {
                @let number = data.detail.issue.number;
                div.tree {
                    (branch(&data.project.key, &plan.tasks, idea, html! {
                        @if let Some(state) = plan.check {
                            (check_row(&data.project.key, number, state, idea))
                        }
                    }))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(number: i64, depth: usize, state: TaskState) -> Task {
        Task {
            number,
            title: format!("Task {number}"),
            depth,
            state,
            waits_for: Vec::new(),
            proposed: false,
        }
    }

    #[test]
    fn progress_is_said_in_words_and_leaves_out_what_is_nothing() {
        let none = [task(1, 1, TaskState::NotStarted)];
        assert_eq!(progress_words(&none), "1 task, none started");
        let some = [
            task(1, 1, TaskState::Done),
            task(2, 1, TaskState::Running),
            task(3, 1, TaskState::Waits),
        ];
        assert_eq!(
            progress_words(&some),
            "1 of 3 done \u{b7} 1 running \u{b7} 1 waits for you"
        );
    }

    #[test]
    fn a_tree_nests_what_is_under_a_task() {
        let tasks = [
            task(2, 1, TaskState::Done),
            task(3, 2, TaskState::Done),
            task(4, 1, TaskState::NotStarted),
        ];
        let html = branch("AA", &tasks, false, html! {}).into_string();
        assert_eq!(html.matches("<ul>").count(), 2, "{html}");
        let at = |text: &str| html.find(text).unwrap_or_else(|| panic!("{text}: {html}"));
        assert!(at("AA-3") < at("</ul>"), "{html}");
        assert!(at("</ul>") < at("AA-4"), "{html}");
    }
}
