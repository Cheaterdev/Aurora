//! The ideas of a project on its board: each with its progress from plan to
//! check, what happens now and the one thing to do next, as a list with the
//! tasks folded under it or as cards in the columns. Above them stands the
//! open cycle.

use std::collections::{HashMap, HashSet};

use aurora_store::auth::Role;
use aurora_store::cycles::{Cycle, CycleState};
use aurora_store::issues::Issue;
use aurora_store::plans::{Overview, Plan, PlanChat, Task, TaskState};
use aurora_store::preferences::{Board, BoardView};
use aurora_store::projects::StateType;
use aurora_store::runs::Run;
use maud::{Markup, html};

use super::contexts::fresh_request_id;
use super::dashboard_view::mark;
use super::data::BoardData;
use super::plans_view::waits_word;
use super::time::when_tag;
use super::view::{cost_text, elapsed, state_icon};
use super::{listing, shell};

/// From more tasks than this on, the bar has no piece for each and the tasks
/// are shown in groups.
const MANY: usize = 12;
/// Rows shown of a group before the rest is left to the whole tree.
const GROUP: usize = 5;
/// Finished ideas, and cards of a finished column, shown at first.
pub(super) const RECENT: usize = 10;

const ICON_TICK_BOX: &str = "M4 4h16v16H4z M8 12l3 3 5-6";
const ICON_BOX: &str = "M4 4h16v16H4z";
pub(super) const ICON_ASK: &str = "M12 3a9 9 0 1 0 0 18 9 9 0 1 0 0-18z M12 8v5 M12 16.5h.01";
const ICON_FOLD: &str = "M6 9l6 6 6-6";

/// A person's next step with an idea.
pub(super) enum Act {
    /// Opens a section of a card's window.
    Open {
        words: &'static str,
        number: i64,
        part: String,
        primary: bool,
    },
    StartPlanning(i64),
}

/// What happens with an idea now.
struct Now {
    state: Option<TaskState>,
    words: String,
    act: Act,
}

/// An idea or an approved plan.
struct Top<'a> {
    card: &'a Plan,
    chat: Option<&'a PlanChat>,
    planner: Option<i64>,
}

/// What the plan of an idea wants from a person: the words, and the step.
pub(super) fn plan_waits(card: &Plan, chat: Option<&PlanChat>) -> Option<(String, Act)> {
    let open = |words: &'static str, part: String| Act::Open {
        words,
        number: card.number,
        part,
        primary: true,
    };
    if card.state_type.is_held() {
        if !card.tasks.is_empty() {
            let tasks = listing::count(card.tasks.len(), "task", "tasks");
            return Some((
                format!("The plan is ready: {tasks}"),
                open("Review the plan", "tree".into()),
            ));
        }
        return chat
            .filter(|chat| chat.from_team && !chat.answering)
            .map(|chat| {
                (
                    "The planner waits for your answer".into(),
                    open("Continue planning", format!("chat-{}", chat.id)),
                )
            });
    }
    let added = card.tasks.iter().filter(|task| task.proposed).count();
    (added > 0).then(|| {
        let tasks = listing::count(added, "new task waits", "new tasks wait");
        (
            format!("{tasks} for your approval"),
            open("Review the new tasks", "tree".into()),
        )
    })
}

/// A reason from the inbox starts in lower case, as part of a sentence.
pub(super) fn sentence(text: &str) -> String {
    let mut letters = text.chars();
    letters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(letters).collect()
    })
}

impl Top<'_> {
    fn now(&self, data: &BoardData) -> Now {
        let card = self.card;
        let open = |words, number, part: &str, primary| Act::Open {
            words,
            number,
            part: part.to_string(),
            primary,
        };
        let say = |state, words: String, act| Now { state, words, act };
        let waiting = card
            .tasks
            .iter()
            .find(|task| task.state == TaskState::Waits)
            .map(|task| task.number)
            .or(card.waits.is_some().then_some(card.number));
        if !card.state_type.is_held()
            && let Some(number) = waiting
        {
            let why = data.ideas.waiting.get(&(card.project.clone(), number));
            return say(
                Some(TaskState::Waits),
                why.map_or_else(|| "Waits for you".into(), |why| sentence(why)),
                open("Answer", number, "task", true),
            );
        }
        if let Some((words, act)) = plan_waits(card, self.chat) {
            return say(Some(TaskState::Waits), words, act);
        }
        if card.state_type.is_held() {
            let chat = self.chat.map(|chat| format!("chat-{}", chat.id));
            return match (self.chat, chat, self.planner) {
                (Some(chat), Some(part), _) if chat.answering => say(
                    Some(TaskState::Running),
                    "The planner is answering".into(),
                    open("Open", card.number, &part, false),
                ),
                (Some(chat), Some(part), _) if chat.said.is_some() => say(
                    None,
                    "The planner has not answered".into(),
                    open("Continue planning", card.number, &part, false),
                ),
                (_, Some(part), _) => say(
                    None,
                    "Not planned yet".into(),
                    open("Continue planning", card.number, &part, false),
                ),
                (_, None, Some(planner)) => {
                    say(None, "Not planned yet".into(), Act::StartPlanning(planner))
                }
                (_, None, None) => say(
                    None,
                    "Not planned yet".into(),
                    open("Open", card.number, "task", false),
                ),
            };
        }
        let tree = open("Open", card.number, "tree", false);
        let working: Vec<&Run> = card
            .tasks
            .iter()
            .filter(|task| task.state == TaskState::Running)
            .filter_map(|task| run_of(data, task.number))
            .collect();
        let going = card.count(TaskState::InProgress);
        let tasks = listing::count(card.tasks.len(), "task", "tasks");
        match working.as_slice() {
            [one] => {
                let title = card.tasks.iter().find(|t| t.number == one.issue_number);
                let title = title.map_or("", |task| task.title.as_str());
                say(
                    Some(TaskState::Running),
                    format!("{} is working on \u{201c}{title}\u{201d}", one.agent),
                    tree,
                )
            }
            [_, _, ..] => say(
                Some(TaskState::Running),
                format!("Teams are working on {} tasks", working.len()),
                tree,
            ),
            [] if card.count(TaskState::Done) == card.tasks.len() => match card.check {
                Some(TaskState::Running) => say(
                    Some(TaskState::Running),
                    format!("All {tasks} done. The whole is being checked"),
                    tree,
                ),
                Some(TaskState::NotStarted) => say(
                    None,
                    format!("All {tasks} done. The check of the whole comes next"),
                    tree,
                ),
                _ => say(None, format!("All {tasks} done"), tree),
            },
            [] if going > 0 => say(
                None,
                format!("{} in progress", listing::count(going, "task", "tasks")),
                tree,
            ),
            [] if card.count(TaskState::Done) == 0 => {
                say(None, "Approved, not started yet".into(), tree)
            }
            [] => say(None, "Nothing is running".into(), tree),
        }
    }
}

fn run_of(data: &BoardData, number: i64) -> Option<&Run> {
    data.running.iter().find(|run| run.issue_number == number)
}

/// The open ideas: those of the open cycle first, then newest first.
fn tops(ideas: &Overview) -> Vec<Top<'_>> {
    let mut tops: Vec<Top<'_>> = ideas
        .ideas
        .iter()
        .map(|idea| Top {
            card: &idea.card,
            chat: idea.chat.as_ref(),
            planner: idea.planner,
        })
        .chain(ideas.plans.iter().map(|card| Top {
            card,
            chat: None,
            planner: None,
        }))
        .collect();
    tops.sort_by_key(|top| (top.card.cycle.is_none(), std::cmp::Reverse(top.card.number)));
    tops
}

/// How the board of this person draws its cards.
pub(super) struct Shape<'a> {
    data: &'a BoardData,
    tops: Vec<Top<'a>>,
    /// Finished ideas by number.
    finished: HashMap<i64, &'a Plan>,
    /// The idea a task belongs to, by the task's number.
    under: HashMap<i64, &'a Plan>,
    issues: HashMap<i64, &'a Issue>,
    /// The ideas are a list of their own, not cards.
    list: bool,
}

/// What a column draws for a card.
pub(super) enum Place<'a> {
    Idea(Markup),
    /// A finished idea, or a task with the idea it belongs to.
    Card(Option<&'a Plan>),
}

impl<'a> Shape<'a> {
    pub(super) fn of(data: &'a BoardData) -> Self {
        let ideas = &data.ideas;
        let tops = tops(ideas);
        let mut under = HashMap::new();
        for card in tops.iter().map(|top| top.card).chain(&ideas.finished) {
            for task in &card.tasks {
                under.insert(task.number, card);
            }
        }
        Shape {
            data,
            list: data.choice.view == BoardView::Detailed
                && (!tops.is_empty() || !ideas.finished.is_empty()),
            finished: ideas.finished.iter().map(|p| (p.number, p)).collect(),
            under,
            issues: data.issues.iter().map(|i| (i.number, i)).collect(),
            tops,
        }
    }

    /// Whether the columns are drawn: always, except beside the bare list.
    pub(super) fn columns(&self) -> bool {
        !self.list || self.data.choice.task_cards
    }

    /// Beside the list, a column for ideas alone would always be empty.
    pub(super) fn has_column(&self, state: StateType) -> bool {
        !(self.list && state.is_held())
    }

    /// Whether the project has an idea, open or finished.
    pub(super) fn any(&self) -> bool {
        !self.tops.is_empty() || !self.finished.is_empty()
    }

    fn top(&self, number: i64) -> Option<&Top<'a>> {
        self.tops.iter().find(|top| top.card.number == number)
    }

    /// The cards drawn in a column, ideas of the open cycle first.
    pub(super) fn cards(&self, column: i64) -> Vec<(&'a Issue, Place<'a>)> {
        let mut cards: Vec<_> = self
            .data
            .issues
            .iter()
            .filter(|issue| issue.column_id == column)
            .filter_map(|issue| Some((issue, self.place(issue)?)))
            .collect();
        cards.sort_by_key(|(issue, _)| {
            self.top(issue.number)
                .is_none_or(|top| top.card.cycle.is_none())
        });
        cards
    }

    fn place(&self, issue: &Issue) -> Option<Place<'a>> {
        if let Some(&plan) = self.finished.get(&issue.number) {
            return (!self.list).then_some(Place::Card(Some(plan)));
        }
        if let Some(top) = self.top(issue.number) {
            return (!self.list).then(|| Place::Idea(self.card(top, issue)));
        }
        let idea = self.under.get(&issue.number).copied();
        (idea.is_none() || self.data.choice.task_cards).then_some(Place::Card(idea))
    }

    /// Cards that belong to no idea; canceled ones only show in their column.
    fn loose(&self) -> Vec<&'a Issue> {
        let own: HashSet<i64> = self
            .tops
            .iter()
            .map(|top| top.card.number)
            .chain(self.finished.keys().copied())
            .collect();
        self.data
            .issues
            .iter()
            .filter(|issue| {
                !own.contains(&issue.number)
                    && !self.under.contains_key(&issue.number)
                    && self.state(issue) != Some(StateType::Canceled)
            })
            .collect()
    }

    fn state(&self, issue: &Issue) -> Option<StateType> {
        let column = |c: &&aurora_store::projects::Column| c.id == issue.column_id;
        self.data.columns.iter().find(column).map(|c| c.state_type)
    }

    /// "5 ideas, 3 need you · 112 tasks, 5 at work"; `None` without open ideas.
    pub(super) fn summary(&self) -> Option<String> {
        if self.tops.is_empty() {
            return None;
        }
        let need = self
            .tops
            .iter()
            .filter(|top| top.now(self.data).state == Some(TaskState::Waits))
            .count();
        let tasks: usize = self.tops.iter().map(|top| top.card.tasks.len()).sum();
        let busy: HashSet<i64> = self.data.running.iter().map(|r| r.issue_number).collect();
        let mut words = listing::count(self.tops.len(), "idea", "ideas");
        if need > 0 {
            words += &format!(", {need} {} you", if need == 1 { "needs" } else { "need" });
        }
        words += &format!(" \u{b7} {}", listing::count(tasks, "task", "tasks"));
        if !busy.is_empty() {
            words += &format!(", {} at work", busy.len());
        }
        if self.data.paused {
            words += " \u{b7} work is paused";
        }
        Some(words)
    }

    /// Everything above the columns.
    pub(super) fn above(&self) -> Markup {
        html! {
            (self.cycle_line())
            @if self.list {
                (self.ideas())
                @if !self.data.choice.task_cards { (self.loose_part()) }
            }
        }
    }

    /// The open cycle, or the one to start next.
    fn cycle_line(&self) -> Markup {
        let key = &self.data.project.key;
        let next = self.next_cycle();
        html! {
            @if let Some(open) = self.data.ideas.cycles.first() {
                section.ideas.surface-card.now-cycle aria-labelledby="cycle-h" {
                    span.dash-mark aria-hidden="true" { (shell::icon(listing::ICON_ROTATE)) }
                    div {
                        h2 #cycle-h { (open.name) " " span.badge data-variant="secondary" { "Current" } }
                        p.meta { (first_line(&open.objective)) }
                    }
                    div.idea-bar {
                        (meter(open.done, open.running, open.waits, open.total))
                        p.meta {
                            (open.done) " of " (listing::count(open.total, "card", "cards")) " done"
                            @if open.running > 0 { " \u{b7} " (open.running) " in progress" }
                            @if open.waits > 0 { " \u{b7} " (waits_word(open.waits)) }
                        }
                    }
                    a.btn data-variant="outline" data-size="sm"
                        href={ "/p/" (key) "/cycles/" (open.id) } { "Open" }
                }
            } @else if let Some((cycle, cards)) = next {
                section.ideas.surface-card.now-cycle aria-labelledby="cycle-h" {
                    span.dash-mark aria-hidden="true" { (shell::icon(listing::ICON_ROTATE)) }
                    div {
                        h2 #cycle-h {
                            a href={ "/p/" (key) "/cycles/" (cycle.id) } { (cycle.name) }
                            " " span.badge data-variant="secondary" {
                                @if cycle.state == CycleState::Paused { "Paused" } @else { "Next" }
                            }
                        }
                        p.meta { "No cycle is open" }
                    }
                    div.idea-bar { p.meta { (listing::count(cards, "card", "cards")) } }
                    @if self.data.user.role == Role::Owner {
                        button.btn data-variant="outline" data-size="sm" type="button"
                            data-action="cycle-state" data-id=(cycle.id) data-state="open"
                            data-name=(cycle.name) {
                            @if cycle.state == CycleState::Paused { "Open again" } @else { "Start cycle" }
                        }
                    }
                }
            }
        }
    }

    fn next_cycle(&self) -> Option<(&Cycle, usize)> {
        let of = |state| self.data.cycles.iter().find(|c| c.state == state);
        let cycle = of(CycleState::Paused).or_else(|| of(CycleState::Planned))?;
        let held = |i: &&Issue| i.cycle_id == Some(cycle.id);
        Some((cycle, self.data.issues.iter().filter(held).count()))
    }

    fn ideas(&self) -> Markup {
        let finished = &self.data.ideas.finished;
        html! {
            section.ideas.surface-card aria-labelledby="ideas-h" {
                header {
                    h2 #ideas-h { "Ideas" }
                    span.badge data-variant="secondary" { (self.tops.len()) }
                    @if !finished.is_empty() {
                        button.btn data-variant="ghost" data-size="sm" type="button"
                            data-action="fold" aria-expanded="false" aria-controls="ideas-finished" {
                            (finished.len()) " finished"
                        }
                    }
                }
                @if self.tops.is_empty() {
                    p.meta.idea-none { "No idea is open." }
                } @else {
                    ul.idea-list { @for top in &self.tops { (self.row(top)) } }
                }
                @if !finished.is_empty() {
                    div #ideas-finished data-long hidden {
                        ul.idea-list {
                            @for (at, plan) in finished.iter().enumerate() {
                                (self.finished_row(plan, at >= RECENT))
                            }
                        }
                        @if finished.len() > RECENT {
                            div.idea-foot { (older_button(finished.len() - RECENT, "more")) }
                        }
                    }
                }
            }
        }
    }

    fn row(&self, top: &Top<'_>) -> Markup {
        let card = top.card;
        let now = top.now(self.data);
        let fold = format!("idea-{}-tasks", card.number);
        let find = self.find(card.number, &card.title);
        html! {
            li.idea data-idea=(card.number) data-in-cycle[card.cycle.is_some()]
                data-text=(find.text) data-labels=(find.labels) data-team=(find.team)
                data-cycle=(find.cycle) {
                div.idea-row {
                    (mark(listing::hue(card.number), listing::ICON_IDEA))
                    div.idea-name {
                        h3 {
                            (self.opens(card.number, if card.tasks.is_empty() { "task" } else { "tree" },
                                html! { (card.title) }))
                            (cycle_badge(card))
                        }
                        (now_line(&now))
                        p.meta {
                            (card.project) "-" (card.number) " \u{b7} "
                            @if card.cost.runs_with_cost > 0 {
                                (cost_text(card.cost.cost_micros)) " so far"
                            } @else {
                                "Added " (when_tag(card.created))
                            }
                        }
                    }
                    (line(top))
                    div.idea-act { (self.act(card, &now.act)) }
                    @if card.tasks.is_empty() {
                        span {}
                    } @else {
                        button.btn.idea-fold data-variant="ghost" data-size="icon-sm" type="button"
                            data-action="fold" aria-expanded="false" aria-controls=(fold) title="Tasks" {
                            (shell::icon(ICON_FOLD))
                            span.sr-only { "Tasks of " (card.title) }
                        }
                    }
                }
                @if !card.tasks.is_empty() {
                    div.idea-tree id=(fold) hidden { (self.tasks(card)) }
                }
            }
        }
    }

    /// The idea as a card in its column.
    fn card(&self, top: &Top<'_>, issue: &Issue) -> Markup {
        let card = top.card;
        let now = top.now(self.data);
        let find = self.find(card.number, &card.title);
        let done = card.count(TaskState::Done);
        let primary = !matches!(now.act, Act::Open { primary: false, .. });
        html! {
            li.card draggable="true" data-idea=(card.number) data-in-cycle[card.cycle.is_some()]
                data-number=(card.number) data-column-id=(issue.column_id)
                data-text=(find.text) data-labels=(find.labels) data-team=(find.team)
                data-cycle=(find.cycle) {
                a.card-link href={ "/p/" (card.project) "/" (card.number) } draggable="false" {
                    span.ident { (issue.identifier) }
                    " "
                    span.card-title { (card.title) }
                }
                (cycle_badge(card))
                (now_line(&now))
                (line(top))
                @if !card.tasks.is_empty() {
                    details.idea-more id={ "idea-" (card.number) "-tasks" } {
                        summary { (shell::icon(ICON_FOLD)) "Tasks " (done) "/" (card.tasks.len()) }
                        (self.tasks(card))
                    }
                }
                @if primary { (self.act(card, &now.act)) }
            }
        }
    }

    fn act(&self, card: &Plan, act: &Act) -> Markup {
        let key = &card.project;
        html! {
            @match act {
                Act::Open { words, number, part, primary } => {
                    a.btn data-variant=(if *primary { "primary" } else { "outline" }) data-size="sm"
                        href={ "/p/" (key) "/" (number) } data-card=(number) data-part=(part) {
                        (words) span.sr-only { ": " (card.title) }
                    }
                }
                Act::StartPlanning(planner) => {
                    button.btn data-variant="outline" data-size="sm" type="button"
                        data-action="start-planning" data-project=(key) data-number=(card.number)
                        data-agent=(planner) {
                        "Start planning" span.sr-only { ": " (card.title) }
                    }
                }
            }
        }
    }

    /// A link that opens a card's window at one of its sections.
    fn opens(&self, number: i64, part: &str, words: Markup) -> Markup {
        html! {
            a href={ "/p/" (self.data.project.key) "/" (number) } data-card=(number) data-part=(part) {
                (words)
            }
        }
    }

    /// What the board's filter matches on.
    fn find(&self, number: i64, title: &str) -> Find {
        let issue = self.issues.get(&number);
        let id = |id: Option<i64>| id.map(|id| id.to_string()).unwrap_or_default();
        Find {
            text: format!("{}-{number} {title}", self.data.project.key).to_lowercase(),
            labels: issue.map_or_else(String::new, |issue| {
                let labels: Vec<_> = issue.labels.iter().map(i64::to_string).collect();
                labels.join(" ")
            }),
            team: id(issue.and_then(|issue| issue.assignee_id)),
            cycle: id(issue.and_then(|issue| issue.cycle_id)),
        }
    }

    /// The tasks under an idea: the tree, or groups when there are many.
    fn tasks(&self, card: &Plan) -> Markup {
        if card.tasks.len() <= MANY {
            return html! {
                ul.idea-tasks { @for task in &card.tasks { (self.task(card, task, true, false)) } }
            };
        }
        let of = |wanted: &dyn Fn(&Task) -> bool| -> Vec<&Task> {
            card.tasks.iter().filter(|task| wanted(task)).collect()
        };
        let open = |task: &Task| task.state == TaskState::NotStarted;
        let groups = [
            ("Waits for you", of(&|t| t.state == TaskState::Waits)),
            (
                "Working now",
                of(&|t| matches!(t.state, TaskState::Running | TaskState::InProgress)),
            ),
            ("Next", of(&|t| open(t) && t.waits_for.is_empty())),
        ];
        let folded = [
            (
                "later",
                "Later",
                of(&|t| open(t) && !t.waits_for.is_empty()),
            ),
            ("done", "Done", of(&|t| t.state == TaskState::Done)),
        ];
        html! {
            div data-long {
                @for (name, tasks) in groups.iter().filter(|(_, tasks)| !tasks.is_empty()) {
                    p.idea-group { (name) " \u{b7} " (tasks.len()) }
                    ul.idea-tasks {
                        @for (at, task) in tasks.iter().enumerate() {
                            (self.task(card, task, false, at >= GROUP))
                        }
                    }
                }
                @for (id, name, tasks) in folded.iter().filter(|(_, _, tasks)| !tasks.is_empty()) {
                    details.idea-more id={ "idea-" (card.number) "-" (id) } {
                        summary { (shell::icon(ICON_FOLD)) (name) " \u{b7} " (tasks.len()) }
                        ul.idea-tasks { @for task in tasks { (self.task(card, task, false, false)) } }
                    }
                }
                p.idea-all {
                    (self.opens(card.number, "tree", html! { "Open all " (card.tasks.len()) " tasks" }))
                }
            }
        }
    }

    fn task(&self, card: &Plan, task: &Task, nested: bool, older: bool) -> Markup {
        let depth = if nested { task.depth.min(4) } else { 1 };
        let words = match task.state {
            _ if task.proposed || card.state_type.is_held() => html! { "Proposed" },
            TaskState::Running => self.working(task.number),
            TaskState::InProgress => html! { "In progress" },
            TaskState::Waits => html! { "Waits for you" },
            TaskState::Done => html! { "Done" },
            TaskState::NotStarted if task.waits_for.is_empty() => html! { "Can start" },
            TaskState::NotStarted => {
                let after = task
                    .waits_for
                    .iter()
                    .map(|n| format!("{}-{n}", card.project));
                html! { "After " (after.collect::<Vec<_>>().join(", ")) }
            }
        };
        self.line_of(task.number, &task.title, task.state, depth, words, older)
    }

    fn working(&self, number: i64) -> Markup {
        html! {
            @if let Some(run) = run_of(self.data, number) {
                (run.agent) " is working \u{b7} " (elapsed(self.data.now, run.started.unwrap_or(run.created)))
            } @else {
                "Starting"
            }
        }
    }

    fn line_of(
        &self,
        number: i64,
        title: &str,
        state: TaskState,
        depth: usize,
        words: Markup,
        older: bool,
    ) -> Markup {
        let find = self.find(number, title);
        html! {
            li.idea-task data-s=(piece(state)) data-depth=(depth) data-older[older]
                data-text=(find.text) data-labels=(find.labels) data-team=(find.team)
                data-cycle=(find.cycle) {
                (task_mark(state))
                span.ident { (self.data.project.key) "-" (number) }
                (self.opens(number, "task", html! { (title) }))
                span.meta { (words) }
            }
        }
    }

    fn finished_row(&self, plan: &Plan, older: bool) -> Markup {
        let find = self.find(plan.number, &plan.title);
        html! {
            li.idea-done data-older[older] data-text=(find.text)
                data-labels=(find.labels) data-team=(find.team) data-cycle=(find.cycle) {
                (state_icon(StateType::Completed))
                (self.opens(plan.number, "tree", html! { (plan.title) }))
                span.meta { (plan.project) "-" (plan.number) " \u{b7} " (finished_words(plan)) }
            }
        }
    }

    /// The cards of no idea, beside the bare list of ideas.
    fn loose_part(&self) -> Markup {
        let loose = self.loose();
        let (done, open): (Vec<&Issue>, Vec<&Issue>) = loose
            .into_iter()
            .partition(|issue| self.state(issue) == Some(StateType::Completed));
        let add = [StateType::Backlog, StateType::Unstarted]
            .into_iter()
            .find_map(|state| self.data.columns.iter().find(|c| c.state_type == state));
        html! {
            section.ideas.surface-card {
                details.idea-loose #ideas-loose {
                    summary {
                        (shell::icon(ICON_FOLD))
                        h2 { "Tasks without an idea" }
                        span.badge data-variant="secondary" { (open.len()) }
                    }
                    @if !open.is_empty() {
                        ul.idea-tasks { @for issue in &open { (self.loose_line(issue)) } }
                    }
                    @if !done.is_empty() {
                        details.idea-more #ideas-loose-done {
                            summary { (shell::icon(ICON_FOLD)) "Done \u{b7} " (done.len()) }
                            ul.idea-tasks { @for issue in &done { (self.loose_line(issue)) } }
                        }
                    }
                    @if let Some(column) = add.filter(|_| !self.data.types.is_empty()) {
                        div.idea-foot {
                            button.btn data-variant="ghost" data-size="sm" type="button"
                                data-action="new-issue" data-column-id=(column.id) {
                                (shell::icon(listing::ICON_PLUS)) "Add a card"
                            }
                        }
                    }
                }
            }
        }
    }

    fn loose_line(&self, issue: &Issue) -> Markup {
        let key = (self.data.project.key.clone(), issue.number);
        let column = self.data.columns.iter().find(|c| c.id == issue.column_id);
        let named = html! { (column.map_or("", |c| c.name.as_str())) };
        let (state, words) = if column.is_some_and(|c| c.state_type == StateType::Completed) {
            (TaskState::Done, named)
        } else if run_of(self.data, issue.number).is_some() {
            (TaskState::Running, self.working(issue.number))
        } else if self.data.ideas.waiting.contains_key(&key) {
            (TaskState::Waits, html! { "Waits for you" })
        } else if column.is_some_and(|c| c.state_type == StateType::Started) {
            (TaskState::InProgress, named)
        } else {
            (TaskState::NotStarted, named)
        };
        self.line_of(issue.number, &issue.title, state, 1, words, false)
    }
}

struct Find {
    text: String,
    labels: String,
    team: String,
    cycle: String,
}

pub(super) fn first_line(text: &str) -> &str {
    text.trim().lines().next().unwrap_or_default()
}

/// Shows the rest of the `data-long` part it is in.
pub(super) fn older_button(n: usize, word: &str) -> Markup {
    html! {
        button.btn data-variant="ghost" data-size="sm" type="button" data-action="show-older" {
            "Show " (n) " " (word)
        }
    }
}

/// "4 tasks · 0.60 USD · yesterday".
pub(super) fn finished_words(plan: &Plan) -> Markup {
    html! {
        (listing::count(plan.tasks.len(), "task", "tasks"))
        @if plan.cost.runs_with_cost > 0 { " \u{b7} " (cost_text(plan.cost.cost_micros)) }
        " \u{b7} " (when_tag(plan.moved.unwrap_or(plan.created)))
    }
}

/// Which open cycle holds the idea, and how much of it.
fn cycle_badge(card: &Plan) -> Markup {
    let inside = card.tasks.iter().filter(|task| task.in_cycle).count();
    html! {
        @if let Some(cycle) = &card.cycle {
            span.badge.in-cycle data-variant="outline" {
                (shell::icon(listing::ICON_ROTATE))
                (cycle)
                @if inside > 0 && inside < card.tasks.len() {
                    " \u{b7} " (inside) " of " (listing::count(card.tasks.len(), "task", "tasks"))
                }
            }
        }
    }
}

fn now_line(now: &Now) -> Markup {
    html! {
        p.idea-now.meta[now.state != Some(TaskState::Waits)] data-s=[now.state.map(piece)] title=(now.words) {
            @match now.state {
                Some(TaskState::Waits) => { (shell::icon(ICON_ASK)) }
                Some(TaskState::Running) => { span.work-spin aria-hidden="true" {} }
                _ => {}
            }
            span { (now.words) }
        }
    }
}

fn task_mark(state: TaskState) -> Markup {
    match state {
        TaskState::Running => html! { span.work-spin aria-hidden="true" {} },
        TaskState::Waits | TaskState::InProgress => state_icon(StateType::Started),
        TaskState::Done => state_icon(StateType::Completed),
        TaskState::NotStarted => state_icon(StateType::Backlog),
    }
}

/// The colour of a part of the bar.
fn piece(state: TaskState) -> &'static str {
    match state {
        TaskState::NotStarted => "open",
        TaskState::Running | TaskState::InProgress => "run",
        TaskState::Waits => "wait",
        TaskState::Done => "done",
    }
}

/// Plan, build and check as one bar.
fn line(top: &Top<'_>) -> Markup {
    let card = top.card;
    let held = card.state_type.is_held();
    let done = card.count(TaskState::Done);
    let plan = if !held {
        TaskState::Done
    } else if plan_waits(card, top.chat).is_some() {
        TaskState::Waits
    } else if top.chat.is_some_and(|chat| chat.answering) {
        TaskState::Running
    } else {
        TaskState::NotStarted
    };
    let at = if held {
        0
    } else if done < card.tasks.len() || card.check.is_none() {
        1
    } else {
        2
    };
    let step = |n: i32| (at == n).then_some("step");
    let part = |state| html! { i data-s=(piece(state)) {} };
    html! {
        ol.idea-line {
            li aria-current=[step(0)] { span.idea-parts { (part(plan)) } "Plan" }
            li.build aria-current=[step(1)] {
                span.idea-parts {
                    @if held {
                        (part(TaskState::NotStarted))
                    } @else if card.tasks.len() > MANY {
                        (meter(done, card.count(TaskState::Running) + card.count(TaskState::InProgress),
                            card.count(TaskState::Waits), card.tasks.len()))
                    } @else {
                        @for task in &card.tasks { (part(task.state)) }
                    }
                }
                span {
                    "Build"
                    @if !held { " \u{b7} " (done) " of " (card.tasks.len()) }
                }
            }
            // One task, or completed without a check: no such step.
            @if let Some(check) = card.check {
                li aria-current=[step(2)] { span.idea-parts { (part(check)) } "Check" }
            }
        }
    }
}

/// A smooth bar of 1000 units. A part that needs a person or is at work stays
/// wide enough to be seen.
pub(super) fn meter(done: usize, running: usize, waits: usize, total: usize) -> Markup {
    let [done_w, run_w, wait_w] = widths(done, running, waits, total);
    html! {
        svg.idea-meter viewBox="0 0 1000 8" preserveAspectRatio="none" role="img"
            aria-label=(format!("{done} of {total} done")) {
            rect.track width="1000" height="8" {}
            rect.done width=(done_w) height="8" {}
            rect.run x=(done_w) width=(run_w) height="8" {}
            rect.wait x=(done_w + run_w) width=(wait_w) height="8" {}
        }
    }
}

fn widths(done: usize, running: usize, waits: usize, total: usize) -> [usize; 3] {
    let share = |n: usize| n * 1000 / total.max(1);
    let seen = |n: usize| if n == 0 { 0 } else { share(n).max(30) };
    let (run, wait) = (seen(running), seen(waits));
    [
        share(done).min(1000_usize.saturating_sub(run + wait)),
        run,
        wait,
    ]
}

/// How this person's boards are drawn. The forms work without the script.
/// Without an idea there is nothing to choose; the script shows the form when
/// the first one is there.
pub(super) fn choices(project: &str, choice: Board, ideas: bool) -> Markup {
    let view = |view: BoardView, name: &str, icon: &str| {
        let on = choice.view == view;
        html! {
            button.btn data-variant=(if on { "secondary" } else { "outline" }) data-size="icon"
                type="submit" name="view" value=(view.as_str()) aria-pressed=(on.to_string()) title=(name) {
                (shell::icon(icon))
                span.sr-only { (name) }
            }
        }
    };
    let tasks = choice.task_cards;
    html! {
        form.board-choice method="post" action="/board-choice" hidden[!ideas] {
            input type="hidden" name="project" value=(project);
            input type="hidden" name="request_id" value=(fresh_request_id());
            div.button-group role="group" aria-label="How ideas are shown" {
                (view(BoardView::Detailed, "Detailed: ideas in a list of their own", super::view::ICON_LIST))
                (view(BoardView::Compact, "Compact: ideas as cards", super::view::ICON_GRID))
            }
            button.btn data-variant=(if tasks { "secondary" } else { "outline" }) type="submit"
                name="tasks" value=(if tasks { "0" } else { "1" }) aria-pressed=(tasks.to_string())
                title="Show every task as a card of its own" {
                (shell::icon(if tasks { ICON_TICK_BOX } else { ICON_BOX }))
                "Task cards"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_waits_stays_visible_and_the_bar_never_overflows() {
        assert_eq!(widths(0, 0, 0, 0), [0, 0, 0]);
        assert_eq!(widths(5, 0, 0, 10), [500, 0, 0]);
        // One of a thousand is still 3 of 100 wide.
        assert_eq!(widths(998, 1, 1, 1000), [940, 30, 30]);
    }

    #[test]
    fn a_reason_becomes_a_sentence() {
        assert_eq!(sentence("the run ended"), "The run ended");
        assert_eq!(sentence(""), "");
    }
}
