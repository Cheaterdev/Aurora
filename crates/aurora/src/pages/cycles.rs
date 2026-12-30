//! The cycles of a project (`/p/{key}/cycles`) and one cycle
//! (`/p/{key}/cycles/{id}`). Every change goes from the script to the API,
//! which lets only an owner do it.

use aurora_store::auth::{self, Principal, Role, User};
use aurora_store::coordinator;
use aurora_store::cycle_check;
use aurora_store::cycles::{self, Cycle, CycleCard, CycleState};
use aurora_store::initiatives::{InitiativeStatus, Progress};
use aurora_store::issues::Issue;
use aurora_store::projects::{self, Column, IssueType, Label, Project, StateType};
use aurora_store::rusqlite::Connection;
use aurora_store::validation_gate::{self, Status};
use aurora_store::{Store, StoreError, events, now_millis};
use axum::extract::{Extension, Path, State};
use maud::{Markup, html};

use super::runs_view::ICON_CHECK;
use super::settings_parts::{card, quiet};
use super::team_picker::Teams;
use super::time::when_tag;
use super::view::{Frame, NewIssue, layout, new_issue_dialog, state_icon, status_icon};
use super::workflow_editor_view::ICON_BACK;
use super::{PageResult, data, listing, no_store, ok, shell};
use crate::markdown;

const NEW: &str = "new-cycle";
const EDIT: &str = "edit-cycle";
const HOW: &str = "cycle-how";
const ADD_CARDS: &str = "cycle-add-cards";

struct Card {
    card: CycleCard,
    validation: Status,
}

struct Entry {
    cycle: Cycle,
    cards: Vec<Card>,
}

struct ListData {
    user: User,
    project: Project,
    entries: Vec<Entry>,
    last_event: i64,
}

struct CycleData {
    user: User,
    project: Project,
    entry: Entry,
    /// The open cycle when it is another one: this one cannot be opened then.
    other_open: Option<Cycle>,
    /// Agents may start only cards of the open cycle.
    required: bool,
    /// What the dialogs offer a person who may change the cycle.
    offers: Option<Offers>,
    /// What keeps cards of the open cycle from starting; empty otherwise.
    held: String,
    /// The coordinator's switch and what waits; `None` for a closed cycle.
    coordinator: Option<coordinator::Overview>,
    last_event: i64,
}

struct Offers {
    cycles: Vec<Cycle>,
    issues: Vec<Issue>,
    columns: Vec<Column>,
    types: Vec<IssueType>,
    labels: Vec<Label>,
    teams: Teams,
}

impl Entry {
    /// Canceled cards are listed but not counted.
    fn counted(&self) -> impl Iterator<Item = &Card> {
        self.cards
            .iter()
            .filter(|c| c.card.state_type != StateType::Canceled)
    }

    fn progress(&self) -> Progress {
        let of = |state: StateType| {
            let n = self.counted().filter(|c| c.card.state_type == state);
            i64::try_from(n.count()).unwrap_or(i64::MAX)
        };
        let total = i64::try_from(self.counted().count()).unwrap_or(i64::MAX);
        Progress::from_counts(total, of(StateType::Completed), 0, of(StateType::Started))
    }

    fn validated(&self) -> usize {
        self.counted()
            .filter(|c| c.validation == Status::Passed)
            .count()
    }
}

fn entry(conn: &Connection, key: &str, cycle: Cycle) -> Result<Entry, StoreError> {
    let cards = cycles::cycle_cards(conn, cycle.id)?
        .into_iter()
        .map(|card| {
            let validation = validation_gate::for_issue(conn, key, card.number)?.state;
            Ok(Card { card, validation })
        })
        .collect::<Result<_, StoreError>>()?;
    Ok(Entry { cycle, cards })
}

fn load_list(conn: &Connection, principal: &Principal, key: &str) -> Result<ListData, StoreError> {
    let last_event = events::latest_event_id(conn)?;
    Ok(ListData {
        user: auth::get_user(conn, principal.user_id)?,
        project: projects::get_project(conn, key)?,
        entries: cycles::list_cycles(conn, key, None)?
            .into_iter()
            .map(|cycle| entry(conn, key, cycle))
            .collect::<Result<_, _>>()?,
        last_event,
    })
}

fn load_cycle(
    conn: &Connection,
    principal: &Principal,
    key: &str,
    id: i64,
) -> Result<CycleData, StoreError> {
    let last_event = events::latest_event_id(conn)?;
    let project = projects::get_project(conn, key)?;
    let user = auth::get_user(conn, principal.user_id)?;
    let mut entry = entry(conn, key, cycles::get_cycle(conn, key, id)?)?;
    // What is worked on first, what is finished last; by number within each.
    entry.cards.sort_by_key(|c| match c.card.state_type {
        StateType::Started => 0,
        StateType::Unstarted => 1,
        StateType::Backlog => 2,
        StateType::Idea | StateType::Proposal => 3,
        StateType::Completed => 4,
        StateType::Canceled => 5,
    });
    let offers = if user.role == Role::Owner && entry.cycle.state != CycleState::Closed {
        Some(Offers {
            cycles: cycles::list_cycles(conn, key, None)?,
            issues: data::all_issues(conn, key)?,
            columns: projects::list_columns(conn, key)?,
            types: projects::list_issue_types(conn, key)?,
            labels: projects::list_labels(conn, key)?,
            teams: Teams::load(conn, key)?,
        })
    } else {
        None
    };
    let held = if entry.cycle.state == CycleState::Open {
        cycle_check::check(conn, key, id)?.text()
    } else {
        String::new()
    };
    let coordinator = (entry.cycle.state != CycleState::Closed)
        .then(|| coordinator::overview(conn, key, now_millis()))
        .transpose()?;
    Ok(CycleData {
        held,
        coordinator,
        user,
        other_open: cycles::list_cycles(conn, key, Some(CycleState::Open))?
            .into_iter()
            .find(|open| open.id != id),
        required: cycles::required(conn, project.id)?,
        project,
        entry,
        offers,
        last_event,
    })
}

pub(super) async fn list_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
) -> PageResult {
    let data = store.read(move |c| load_list(c, &principal, &key)).await?;
    Ok(no_store(ok(list(&data))))
}

pub(super) async fn cycle_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> PageResult {
    let data = store
        .read(move |c| load_cycle(c, &principal, &key, id))
        .await?;
    Ok(no_store(ok(one(&data))))
}

// ---- parts of both pages ----

fn state_word(state: CycleState) -> &'static str {
    match state {
        CycleState::Planned => "Planned",
        CycleState::Open => "Open",
        CycleState::Paused => "Paused",
        CycleState::Closed => "Closed",
    }
}

/// Drawn as an initiative's status is.
fn cycle_icon(state: CycleState) -> Markup {
    status_icon(match state {
        CycleState::Planned => InitiativeStatus::Planned,
        CycleState::Open => InitiativeStatus::Active,
        CycleState::Paused => InitiativeStatus::Paused,
        CycleState::Closed => InitiativeStatus::Completed,
    })
}

fn tile(cycle: &Cycle) -> Markup {
    listing::tile(listing::hue(cycle.id), listing::ICON_ROTATE)
}

fn cards_done(progress: &Progress) -> String {
    match progress.total {
        0 => "No cards yet".to_string(),
        1 => format!("{} of 1 card done", progress.done),
        total => format!("{} of {total} cards done", progress.done),
    }
}

fn frame<'a>(
    user: &'a User,
    project: &'a Project,
    last_event: i64,
    title: &'a str,
    page: &'static str,
) -> Frame<'a> {
    let mut frame = Frame::new(title, page);
    frame.user = Some(user);
    frame.project = Some(project);
    frame.last_event = Some(last_event);
    frame
}

fn state_button(cycle: &Cycle, to: CycleState, variant: &str, size: Option<&str>) -> Markup {
    let (icon, words) = match (cycle.state, to) {
        (_, CycleState::Paused) => (listing::ICON_PAUSE, "Pause"),
        (_, CycleState::Closed) => (ICON_CHECK, "Close cycle"),
        (CycleState::Paused, _) => (listing::ICON_PLAY, "Open again"),
        _ => (listing::ICON_PLAY, "Open cycle"),
    };
    html! {
        button.btn data-variant=(variant) data-size=[size] type="button" data-action="cycle-state"
            data-id=(cycle.id) data-state=(to.as_str()) data-name=(cycle.name) {
            (shell::icon(icon)) (words)
        }
    }
}

fn fields(id: &str, cycle: Option<&Cycle>) -> Markup {
    let field = |name: &str| format!("{id}-{name}");
    let optional = html! { span.meta { "(optional)" } };
    html! {
        section {
            div.field {
                label for=(field("name")) { "Name" }
                input.input id=(field("name")) name="name" required autocomplete="off"
                    maxlength=(cycles::MAX_NAME_CHARS) value=[cycle.map(|c| c.name.as_str())];
            }
            div.field {
                label for=(field("objective")) { "Goal " (optional) }
                textarea.textarea id=(field("objective")) name="objective" rows="3"
                    placeholder="What this cycle is for." {
                    // The parser drops a line break right after the tag.
                    @if let Some(c) = cycle { "\n" (c.objective) }
                }
            }
            div.field {
                label for=(field("criteria")) { "Done when " (optional) }
                textarea.textarea id=(field("criteria")) name="criteria" rows="4"
                    placeholder="- One thing that must be true\n- Another one" {
                    @if let Some(c) = cycle { "\n" (c.criteria) }
                }
            }
            p.field-msg role="alert" {}
        }
    }
}

fn how_dialog() -> Markup {
    let steps = [
        (
            listing::ICON_EDIT,
            "Plan it",
            "Say what the cycle is for and how you know it is done, then choose its cards.",
        ),
        (
            listing::ICON_PLAY,
            "Open it",
            "One cycle of a project is open at a time. With the coordinator on, its ready cards \
             start by themselves. A switch in Project settings lets agents start only the cards \
             of the open cycle.",
        ),
        (
            listing::ICON_PAUSE,
            "Pause it when something else comes first",
            "Its cards stay in it, and you can open it again later.",
        ),
        (
            ICON_CHECK,
            "Close it",
            "Closing is final. The cycle stays here as it was.",
        ),
    ];
    listing::dialog(
        HOW,
        false,
        html! {
            div {
                (listing::dialog_parts(HOW, "How cycles work", "A set of cards with one goal", html! {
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

fn how_button() -> Markup {
    open_dialog(HOW, "ghost", Some(listing::ICON_INFO), "How it works")
}

// ---- the list ----

fn new_button() -> Markup {
    open_dialog(NEW, "primary", Some(listing::ICON_PLUS), "New cycle")
}

fn new_dialog() -> Markup {
    listing::dialog(
        NEW,
        false,
        html! {
            form data-form="new-cycle" {
                (listing::dialog_parts(NEW, "New cycle", "A set of cards with one goal", html! {
                    (fields(NEW, None))
                    footer {
                        (listing::cancel())
                        button.btn data-variant="primary" type="submit" { "Create cycle" }
                    }
                }))
            }
        },
    )
}

fn open_card(key: &str, entry: &Entry, owner: bool) -> Markup {
    let cycle = &entry.cycle;
    let progress = entry.progress();
    html! {
        section.card.dash-card.cycle-now aria-labelledby="cycle-now-h" {
            section {
                (tile(cycle))
                div {
                    h2 #cycle-now-h { a href={ "/p/" (key) "/cycles/" (cycle.id) } { (cycle.name) } }
                    p.cycle-state { (cycle_icon(cycle.state)) "Open \u{b7} " (cards_done(&progress)) }
                }
                @if owner { (state_button(cycle, CycleState::Paused, "outline", Some("sm"))) }
            }
            @if !cycle.objective.trim().is_empty() || progress.total > 0 {
                section {
                    @if !cycle.objective.trim().is_empty() {
                        div.markdown { (markdown::render(&cycle.objective)) }
                    }
                    @if progress.total > 0 {
                        (bar(&progress))
                        (legend(&progress, entry.validated()))
                    }
                }
            }
        }
    }
}

/// The first line of a text, for a row.
fn first_line(text: &str) -> &str {
    text.trim().lines().next().unwrap_or_default()
}

fn rows(key: &str, entries: &[&Entry]) -> Markup {
    html! {
        section {
            ul.cycle-rows {
                @for entry in entries {
                    @let cycle = &entry.cycle;
                    @let progress = entry.progress();
                    li {
                        (tile(cycle))
                        div {
                            a href={ "/p/" (key) "/cycles/" (cycle.id) } { (cycle.name) }
                            p { (first_line(&cycle.objective)) }
                        }
                        div.cycle-progress {
                            @if progress.total > 0 { (bar(&progress)) }
                            span { (cards_done(&progress)) }
                        }
                        span.cycle-state { (cycle_icon(cycle.state)) (state_word(cycle.state)) }
                    }
                }
            }
        }
    }
}

fn list(data: &ListData) -> Markup {
    let key = data.project.key.as_str();
    let owner = data.user.role == Role::Owner;
    let of = |states: &[CycleState]| -> Vec<&Entry> {
        data.entries
            .iter()
            .filter(|e| states.contains(&e.cycle.state))
            .collect()
    };
    let open = of(&[CycleState::Open]);
    let next = of(&[CycleState::Paused, CycleState::Planned]);
    let closed = of(&[CycleState::Closed]);
    let summary: Vec<String> = [
        (CycleState::Open, "open"),
        (CycleState::Paused, "paused"),
        (CycleState::Planned, "planned"),
        (CycleState::Closed, "closed"),
    ]
    .into_iter()
    .map(|(state, word)| (of(&[state]).len(), word))
    .filter(|(n, _)| *n > 0)
    .map(|(n, word)| format!("{n} {word}"))
    .collect();
    let next_title = if next.iter().any(|e| e.cycle.state == CycleState::Paused) {
        "Paused and planned"
    } else {
        "Planned"
    };
    layout(
        &frame(
            &data.user,
            &data.project,
            data.last_event,
            "Cycles",
            "cycles",
        ),
        html! {
            section.page.projects-page.list-page.cards-page.cycles-page {
                div #cycle-content {
                    (listing::head("Cycles", Some(html! {
                        @if summary.is_empty() { "No cycles yet" } @else { (summary.join(" \u{b7} ")) }
                    }), html! {
                        (how_button())
                        @if owner && !data.entries.is_empty() { (new_button()) }
                    }))
                    p.field-msg #page-msg role="alert" {}
                    @if data.entries.is_empty() {
                        div.empty {
                            header {
                                figure { (shell::icon(listing::ICON_ROTATE)) }
                                h2 { "No cycles yet" }
                                p { "A cycle is a set of cards with one goal. Open it when work on them may start." }
                            }
                            @if owner { section { (new_button()) } }
                        }
                    } @else {
                        div.val-stack {
                            @for entry in &open { (open_card(key, entry, owner)) }
                            @if open.is_empty() && !next.is_empty() {
                                (quiet(listing::ICON_ROTATE, html! {
                                    strong { "No cycle is open" }
                                    "Open the next one when work on its cards may start."
                                }, html! {}))
                            }
                            @if !next.is_empty() {
                                (card("cycles-next-h", next_title, Some(next.len()),
                                    "One cycle can be open at a time", html! {}, rows(key, &next)))
                            }
                            @if !closed.is_empty() {
                                (card("cycles-closed-h", "Closed", Some(closed.len()),
                                    "Finished work, kept as it was", html! {}, rows(key, &closed)))
                            }
                        }
                    }
                    @if owner { (new_dialog()) }
                    (how_dialog())
                }
            }
        },
    )
}

// ---- one cycle ----

fn track(state: CycleState) -> Markup {
    let at = match state {
        CycleState::Planned => 0,
        CycleState::Open | CycleState::Paused => 1,
        CycleState::Closed => 2,
    };
    let icon = match state {
        CycleState::Planned => listing::ICON_EDIT,
        CycleState::Open => listing::ICON_PLAY,
        CycleState::Paused => listing::ICON_PAUSE,
        CycleState::Closed => ICON_CHECK,
    };
    let here = match state {
        CycleState::Paused => "off",
        CycleState::Closed => "was",
        _ => "now",
    };
    let stages = [CycleState::Planned, CycleState::Open, CycleState::Closed];
    html! {
        ol.ini-track.cycle-track aria-label="State" {
            @for (n, stage) in stages.into_iter().enumerate() {
                li data-state=(if n < at { "was" } else if n == at { here } else { "later" })
                    aria-current=[(n == at).then_some("step")] {
                    span.ini-dot aria-hidden="true" {
                        @if n == at { (shell::icon(icon)) } @else if n < at { (shell::icon(ICON_CHECK)) }
                    }
                    @if n == at { strong { (state_word(state)) } } @else { (state_word(stage)) }
                }
            }
        }
    }
}

fn next_step(data: &CycleData, progress: &Progress) -> Next {
    let cycle = &data.entry.cycle;
    let key = data.project.key.as_str();
    let left = progress.total - progress.done;
    let owner = data.offers.is_some();
    match cycle.state {
        CycleState::Closed => Next {
            hue: 1,
            icon: ICON_CHECK,
            title: "This cycle is closed".to_string(),
            text: html! { "It stays as it was. New work goes in another cycle." },
            action: html! {},
        },
        CycleState::Open if progress.total > 0 && left == 0 => Next {
            hue: 1,
            icon: ICON_CHECK,
            title: "Next: close the cycle".to_string(),
            text: html! { "All its cards are done. Check it against \u{201c}Done when\u{201d} first." },
            action: html! {
                @if owner {
                    (state_button(cycle, CycleState::Paused, "outline", None))
                    (state_button(cycle, CycleState::Closed, "primary", None))
                }
            },
        },
        CycleState::Open => Next {
            hue: 0,
            icon: listing::ICON_PLAY,
            title: if progress.total == 0 {
                "Next: add its cards"
            } else {
                "Next: finish the cards"
            }
            .to_string(),
            text: html! {
                @if progress.total == 0 { "The cycle is open but has nothing to work on." }
                @else { (progress.started) " in progress, " (progress.open) " not started." }
            },
            action: html! {
                @if owner { (state_button(cycle, CycleState::Paused, "outline", None)) }
            },
        },
        CycleState::Planned | CycleState::Paused => {
            let paused = cycle.state == CycleState::Paused;
            let (icon, title) = if paused {
                (listing::ICON_PAUSE, "Next: open it again to go on")
            } else {
                (listing::ICON_EDIT, "Next: open it when work may start")
            };
            Next {
                hue: 0,
                icon,
                title: title.to_string(),
                text: html! {
                    @if let Some(other) = &data.other_open {
                        a href={ "/p/" (key) "/cycles/" (other.id) } { (other.name) }
                        " is open. Pause or close it first."
                    } @else if progress.total == 0 {
                        "It has no cards yet."
                    } @else if left == 0 {
                        "All its cards are done."
                    } @else {
                        (progress.started) " in progress, " (progress.open) " not started."
                    }
                },
                action: html! {
                    @if owner && data.other_open.is_none() {
                        (state_button(cycle, CycleState::Open, "primary", None))
                    } @else if owner {
                        button.btn data-variant="primary" type="button" disabled {
                            (shell::icon(listing::ICON_PLAY))
                            @if paused { "Open again" } @else { "Open cycle" }
                        }
                    }
                },
            }
        }
    }
}

fn coordinator_button(state: &str, variant: &str, icon: &str, words: &str) -> Markup {
    html! {
        button.btn data-variant=(variant) data-size="sm" type="button"
            data-action="coordinator-state" data-state=(state) { (shell::icon(icon)) (words) }
    }
}

/// While the coordinator is not on, says that this cycle starts nothing by
/// itself; while it is, what it started and what waits.
fn coordinator_box(data: &CycleData) -> Markup {
    let Some(overview) = &data.coordinator else {
        return html! {};
    };
    let owner = data.user.role == Role::Owner;
    let key = data.project.key.as_str();
    let open = data.entry.cycle.state == CycleState::Open;
    let (why, action) = match overview.state {
        coordinator::State::On => {
            return card(
                "cycle-coordinator-h",
                "Coordinator",
                None,
                "",
                html! {
                    @if owner {
                        (coordinator_button("paused", "outline", listing::ICON_PAUSE, "Pause"))
                    }
                },
                html! {
                    section #cycle-coordinator {
                        p {
                            "It is on. " (overview.started_today) " of " (overview.daily_limit)
                            " starts used today."
                            @if !open { " It takes this cycle's cards once the cycle is open." }
                        }
                        @if open && !overview.waiting.is_empty() {
                            ul.val-rows.ini-issues aria-label="Cards that wait" {
                                @for card in &overview.waiting {
                                    li {
                                        (shell::icon(listing::ICON_PAUSE))
                                        span.ident { (key) "-" (card.number) }
                                        a.val-open href={ "/p/" (key) "/" (card.number) } { (card.title) }
                                        span.meta { "Waits: " (card.why) }
                                    }
                                }
                            }
                        }
                    }
                },
            );
        }
        coordinator::State::Off => (
            "The coordinator is off. Switch it on and it starts the ready cards of the open cycle \
             in order; until then you start each card yourself.",
            coordinator_button(
                "on",
                "primary",
                listing::ICON_PLAY,
                "Switch on the coordinator",
            ),
        ),
        coordinator::State::Paused => (
            "The coordinator is paused. What it had not started yet waits. Resume it to go on.",
            coordinator_button(
                "on",
                "primary",
                listing::ICON_PLAY,
                "Resume the coordinator",
            ),
        ),
    };
    html! {
        div.alert #cycle-coordinator role="status" {
            (shell::icon(listing::ICON_PAUSE))
            h2 { "Nothing starts by itself" }
            section {
                p { (why) }
                @if owner { (action) } @else { p { "Only the owner can change this." } }
            }
        }
    }
}

fn stage_card(data: &CycleData, progress: &Progress) -> Markup {
    let next = next_step(data, progress);
    html! {
        section.card.dash-card #cycle-stage aria-label="State" {
            section { (track(data.entry.cycle.state)) }
            section.ini-next {
                (listing::tile(next.hue, next.icon))
                div { strong { (next.title) } p { (next.text) } }
                div.ini-acts { (next.action) }
            }
        }
    }
}

fn edit_button(words: &str) -> Markup {
    html! {
        button.btn data-variant="outline" data-size="sm" type="button" data-action="open-dialog"
            data-dialog=(EDIT) aria-controls=(EDIT) { (shell::icon(listing::ICON_EDIT)) (words) }
    }
}

fn goal_card(data: &CycleData) -> Markup {
    let cycle = &data.entry.cycle;
    let (goal, criteria) = (cycle.objective.trim(), cycle.criteria.trim());
    let owner = data.offers.is_some();
    let empty = goal.is_empty() && criteria.is_empty();
    card(
        "cycle-goal-h",
        "Goal",
        None,
        "",
        html! { @if owner && !empty { (edit_button("Edit")) } },
        html! {
            section.cycle-goal {
                @if empty {
                    (quiet(listing::ICON_EDIT, html! {
                        strong { "No goal yet" }
                        "Say what this cycle is for and how you know it is done."
                    }, html! { @if owner { (edit_button("Write it")) } }))
                } @else {
                    @if !goal.is_empty() { div.markdown { (markdown::render(&cycle.objective)) } }
                    @if !criteria.is_empty() {
                        h3 { "Done when" }
                        div.markdown { (markdown::render(&cycle.criteria)) }
                    }
                }
            }
        },
    )
}

fn validation_badge(status: Status) -> Markup {
    let word = match status {
        Status::NotRequired => return html! {},
        Status::Pending => "Not validated yet",
        Status::Passed => "Validated",
        Status::Failed => "Validation failed",
        Status::Inconclusive => "Validation inconclusive",
    };
    html! {
        span.badge data-variant=(if status == Status::Failed { "destructive" } else { "outline" }) {
            @if status == Status::Passed { (shell::icon(ICON_CHECK)) }
            (word)
        }
    }
}

/// The cards that are not in this cycle.
fn other_cards<'a>(cycle: &Cycle, offers: &'a Offers) -> Vec<&'a Issue> {
    let own = cycle.id;
    offers
        .issues
        .iter()
        .filter(|issue| issue.cycle_id != Some(own))
        .collect()
}

fn card_buttons(cycle: &Cycle, offers: &Offers) -> Markup {
    // A card in the idea or proposal state cannot join a cycle.
    let column = offers
        .columns
        .iter()
        .find(|c| !c.state_type.is_held())
        .filter(|_| !offers.types.is_empty());
    html! {
        @if let Some(column) = column {
            button.btn data-variant="outline" data-size="sm" type="button" data-action="new-issue"
                data-column-id=(column.id) aria-controls="new-issue" {
                (shell::icon(listing::ICON_PLUS)) "New card"
            }
        }
        @if !other_cards(cycle, offers).is_empty() {
            button.btn data-variant="outline" data-size="sm" type="button" data-action="open-dialog"
                data-dialog=(ADD_CARDS) aria-controls=(ADD_CARDS) { "Add existing" }
        }
    }
}

fn cards_card(data: &CycleData, progress: &Progress) -> Markup {
    let key = data.project.key.as_str();
    let cards = &data.entry.cards;
    let about = if cards.is_empty() {
        String::new()
    } else {
        format!("{} of {} done", progress.done, progress.total)
    };
    html! {
        div #cycle-progress {
            (card("cycle-cards-h", "Cards", (!cards.is_empty()).then_some(cards.len()), &about, html! {
                @if let Some(offers) = &data.offers { (card_buttons(&data.entry.cycle, offers)) }
            }, html! {
                section {
                    @if cards.is_empty() {
                        (quiet(listing::ICON_LOG, html! {
                            strong { "No cards yet" }
                            @if data.offers.is_some() { "Create one here, or add cards that exist already." }
                            @else { "The owner chooses the cards of a cycle." }
                        }, html! {}))
                    } @else {
                        @if progress.total > 0 {
                            (bar(progress))
                            (legend(progress, data.entry.validated()))
                        }
                        ul.val-rows.ini-issues {
                            @for Card { card, validation } in cards {
                                li {
                                    (state_icon(card.state_type))
                                    span.ident { (key) "-" (card.number) }
                                    a.val-open href={ "/p/" (key) "/" (card.number) } { (card.title) }
                                    span.ini-marks {
                                        (validation_badge(*validation))
                                        @if card.archived { span.badge data-variant="outline" { "Archived" } }
                                        span.badge data-variant="secondary" data-state=(card.state_type.as_str()) {
                                            (card.column)
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }))
        }
    }
}

fn details_card(data: &CycleData) -> Markup {
    let cycle = &data.entry.cycle;
    card(
        "cycle-details-h",
        "Details",
        None,
        "",
        html! {},
        html! {
            section {
                dl.ini-details {
                    div {
                        dt { "State" }
                        dd.cycle-state { (cycle_icon(cycle.state)) (state_word(cycle.state)) }
                    }
                    @if data.required && cycle.state != CycleState::Closed {
                        div {
                            dt { "Agents" }
                            dd {
                                @if cycle.state == CycleState::Open { "May start its cards" }
                                @else { "Wait until it is open" }
                            }
                        }
                    }
                    div { dt { "Created" } dd { (when_tag(cycle.created)) } }
                }
            }
        },
    )
}

fn edit_dialog(data: &CycleData) -> Markup {
    listing::dialog(
        EDIT,
        false,
        html! {
            form data-form="cycle-edit" {
                (listing::dialog_parts(EDIT, "Edit cycle", "What it is for and how you know it is done", html! {
                    (fields(EDIT, Some(&data.entry.cycle)))
                    footer { (listing::cancel()) button.btn type="submit" { "Save" } }
                }))
            }
        },
    )
}

fn add_cards_dialog(cycle: &Cycle, offers: &Offers) -> Markup {
    let held = |id: i64| offers.cycles.iter().find(|other| other.id == id);
    pick_dialog(
        ADD_CARDS,
        "cycle-add-cards",
        "Add cards",
        "A card is in one cycle at a time: adding it moves it here.",
        "cards",
        html! {
            @for issue in other_cards(cycle, offers) {
                label data-filter=(format!("{} {}", issue.identifier, issue.title).to_lowercase()) {
                    input type="checkbox" name="issue" value=(issue.number);
                    span.ident { (issue.identifier) }
                    span.name { (issue.title) }
                    @if let Some(other) = issue.cycle_id.and_then(held) {
                        span.linked { "in " (other.name) }
                    }
                }
            }
        },
    )
}

fn head(data: &CycleData, progress: &Progress) -> Markup {
    let cycle = &data.entry.cycle;
    let validated = data.entry.validated();
    html! {
        div.page-head {
            div.ini-head {
                (tile(cycle))
                div.page-title {
                    h1 { (cycle.name) }
                    p.meta {
                        (cards_done(progress))
                        @if validated > 0 { " \u{b7} " (validated) " validated" }
                    }
                }
            }
            div.page-tools {
                (how_button())
                @if data.offers.is_some() {
                    (listing::menu("cycle-menu", &cycle.name, html! {
                        button role="menuitem" type="button" data-action="open-dialog" data-dialog=(EDIT) {
                            (shell::icon(listing::ICON_EDIT)) "Edit name and goal"
                        }
                        hr role="separator";
                        button.danger-item role="menuitem" type="button" data-action="cycle-state"
                            data-id=(cycle.id) data-state=(CycleState::Closed.as_str())
                            data-name=(cycle.name) {
                            (shell::icon(listing::ICON_BAN)) "Close cycle\u{2026}"
                        }
                    }))
                }
            }
        }
    }
}

fn one(data: &CycleData) -> Markup {
    let key = data.project.key.as_str();
    let cycle = &data.entry.cycle;
    let progress = data.entry.progress();
    layout(
        &frame(
            &data.user,
            &data.project,
            data.last_event,
            &cycle.name,
            "cycle",
        ),
        html! {
            section.page.projects-page.list-page.cards-page.initiative-page {
                a.wf-back href={ "/p/" (key) "/cycles" } { (shell::icon(ICON_BACK)) "Cycles" }
                div #cycle-content data-cycle-id=(cycle.id) {
                    (head(data, &progress))
                    p.field-msg.error[!data.held.is_empty()] #page-msg role="alert" {
                        @if !data.held.is_empty() {
                            "Cards with these problems are not started. " (data.held)
                        }
                    }
                    div.val-stack {
                        (stage_card(data, &progress))
                        (coordinator_box(data))
                        div.ini-columns {
                            div.val-stack {
                                (goal_card(data))
                                (cards_card(data, &progress))
                            }
                            aside.val-stack aria-label="Details" { (details_card(data)) }
                        }
                    }
                    @if let Some(offers) = &data.offers {
                        (edit_dialog(data))
                        @if !offers.types.is_empty() {
                            (new_issue_dialog(&NewIssue {
                                project: &data.project,
                                columns: &offers.columns,
                                types: &offers.types,
                                labels: &offers.labels,
                                teams: &offers.teams,
                            }))
                        }
                        @if !other_cards(cycle, offers).is_empty() { (add_cards_dialog(cycle, offers)) }
                    }
                    (how_dialog())
                }
            }
        },
    )
}

/// The line under the stages: who does what next.
struct Next {
    hue: usize,
    icon: &'static str,
    title: String,
    text: Markup,
    action: Markup,
}

fn open_dialog(dialog: &str, variant: &str, icon: Option<&str>, words: &str) -> Markup {
    html! {
        button.btn data-variant=(variant) type="button" data-action="open-dialog"
            data-dialog=(dialog) aria-controls=(dialog) {
            @if let Some(icon) = icon { (shell::icon(icon)) }
            (words)
        }
    }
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
fn bar(progress: &Progress) -> Markup {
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
fn legend(progress: &Progress, validated: usize) -> Markup {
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

/// A dialog with a filter over tickable lines; the script adds what is ticked.
fn pick_dialog(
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
