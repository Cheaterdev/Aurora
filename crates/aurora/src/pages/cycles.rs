//! The cycles of a project (`/p/{key}/cycles`) and one cycle
//! (`/p/{key}/cycles/{id}`). Creating a cycle and changing its state go from the
//! script to the API, which lets only an owner do it.

use aurora_store::auth::{self, Principal, Role, User};
use aurora_store::cycles::{self, Cycle, CycleCard, CycleState};
use aurora_store::projects::{self, Project, StateType};
use aurora_store::rusqlite::Connection;
use aurora_store::validation_gate::{self, Status};
use aurora_store::{Store, StoreError, events};
use axum::extract::{Extension, Path, State};
use maud::{Markup, html};

use super::view::{Frame, layout};
use super::workflow_editor_view::ICON_BACK;
use super::{PageResult, listing, no_store, ok, shell};

struct Card {
    card: CycleCard,
    validation: Status,
}

struct Entry {
    cycle: Cycle,
    cards: Vec<Card>,
}

struct Data {
    user: User,
    project: Project,
    entries: Vec<Entry>,
    last_event: i64,
}

/// Canceled cards are listed but not counted.
struct Counts {
    cards: usize,
    implemented: usize,
    validated: usize,
}

fn counts(cards: &[Card]) -> Counts {
    let counted: Vec<&Card> = cards
        .iter()
        .filter(|c| c.card.state_type != StateType::Canceled)
        .collect();
    Counts {
        cards: counted.len(),
        implemented: counted
            .iter()
            .filter(|c| c.card.state_type == StateType::Completed)
            .count(),
        validated: counted
            .iter()
            .filter(|c| c.validation == Status::Passed)
            .count(),
    }
}

fn counts_text(cards: &[Card]) -> String {
    let c = counts(cards);
    format!(
        "{} · {} implemented · {} validated",
        listing::count(c.cards, "card", "cards"),
        c.implemented,
        c.validated
    )
}

/// All the cycles, or the one asked for.
fn load(
    conn: &Connection,
    principal: &Principal,
    key: &str,
    id: Option<i64>,
) -> Result<Data, StoreError> {
    let last_event = events::latest_event_id(conn)?;
    let project = projects::get_project(conn, key)?;
    let found = match id {
        Some(id) => vec![cycles::get_cycle(conn, key, id)?],
        None => cycles::list_cycles(conn, key, None)?,
    };
    let entries = found
        .into_iter()
        .map(|cycle| {
            let cards = cycles::cycle_cards(conn, cycle.id)?
                .into_iter()
                .map(|card| {
                    let validation = validation_gate::for_issue(conn, key, card.number)?.state;
                    Ok(Card { card, validation })
                })
                .collect::<Result<_, StoreError>>()?;
            Ok(Entry { cycle, cards })
        })
        .collect::<Result<_, StoreError>>()?;
    Ok(Data {
        user: auth::get_user(conn, principal.user_id)?,
        project,
        entries,
        last_event,
    })
}

pub(super) async fn list_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
) -> PageResult {
    let data = store.read(move |c| load(c, &principal, &key, None)).await?;
    Ok(no_store(ok(list(&data))))
}

pub(super) async fn cycle_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> PageResult {
    let data = store
        .read(move |c| load(c, &principal, &key, Some(id)))
        .await?;
    Ok(no_store(ok(one(&data))))
}

fn state_word(state: CycleState) -> &'static str {
    match state {
        CycleState::Planned => "Planned",
        CycleState::Open => "Open",
        CycleState::Paused => "Paused",
        CycleState::Closed => "Closed",
    }
}

fn frame<'a>(data: &'a Data, title: &'a str, page: &'static str) -> Frame<'a> {
    let mut frame = Frame::new(title, page);
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    frame.last_event = Some(data.last_event);
    frame
}

fn new_button() -> Markup {
    html! {
        button.btn data-variant="primary" type="button" data-action="open-dialog"
            data-dialog="new-cycle" aria-controls="new-cycle" { "+ New cycle" }
    }
}

fn new_dialog() -> Markup {
    listing::dialog(
        "new-cycle",
        false,
        html! {
            form data-form="new-cycle" {
                (listing::dialog_parts("new-cycle", "New cycle",
                    "A scope of work: what it is for and how you know it is done.",
                    html! {
                    section {
                        div.field {
                            label for="cycle-name" { "Name" }
                            input.input #cycle-name name="name" required
                                maxlength=(cycles::MAX_NAME_CHARS) autocomplete="off";
                        }
                        div.field {
                            label for="cycle-objective" { "Objective " span.meta { "(optional)" } }
                            textarea.textarea #cycle-objective name="objective" rows="3" {}
                        }
                        div.field {
                            label for="cycle-criteria" { "Completion criteria " span.meta { "(optional)" } }
                            textarea.textarea #cycle-criteria name="criteria" rows="3" {}
                        }
                        p.field-msg role="alert" {}
                    }
                    footer {
                        (listing::cancel())
                        button.btn data-variant="primary" type="submit" { "Create cycle" }
                    }
                }))
            }
        },
    )
}

fn list(data: &Data) -> Markup {
    let key = data.project.key.as_str();
    let owner = data.user.role == Role::Owner;
    let open = data
        .entries
        .iter()
        .find(|e| e.cycle.state == CycleState::Open);
    let summary = html! {
        @if data.entries.is_empty() {
            "No cycles yet."
        } @else {
            (listing::count(data.entries.len(), "cycle", "cycles"))
            @match open {
                Some(entry) => { " · " (entry.cycle.name) " is open" }
                None => { " · none is open" }
            }
        }
    };
    layout(
        &frame(data, "Cycles", "cycles"),
        html! {
            section.page.cycles-page {
                (listing::head("Cycles", Some(summary), html! {
                    @if owner && !data.entries.is_empty() { (new_button()) }
                }))
                @if data.entries.is_empty() {
                    div.empty {
                        header {
                            figure { (shell::icon(listing::ICON_ROTATE)) }
                            h2 { "No cycles yet" }
                            p { "A cycle is a set of cards with an objective, opened when work on it may start." }
                        }
                        @if owner { section { (new_button()) } }
                    }
                } @else {
                    section.card {
                        section {
                            ul.cycle-rows {
                                @for entry in &data.entries {
                                    li {
                                        (listing::tile(listing::hue(entry.cycle.id), listing::ICON_ROTATE))
                                        div {
                                            h2 {
                                                a href={ "/p/" (key) "/cycles/" (entry.cycle.id) } {
                                                    (entry.cycle.name)
                                                }
                                            }
                                            p.meta { (counts_text(&entry.cards)) }
                                        }
                                        span.chip data-state=(entry.cycle.state.as_str()) {
                                            (state_word(entry.cycle.state))
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                @if owner { (new_dialog()) }
            }
        },
    )
}

fn state_button(cycle: &Cycle, to: CycleState, label: &str) -> Markup {
    html! {
        button.btn data-variant="primary" type="button" data-action="cycle-state"
            data-id=(cycle.id) data-state=(to.as_str()) { (label) }
    }
}

/// The primary action, and closing behind "more": it cannot be undone.
fn actions(cycle: &Cycle) -> Markup {
    html! {
        @if cycle.state != CycleState::Closed {
            (listing::menu("cycle-menu", &cycle.name, html! {
                button.danger-item role="menuitem" type="button" data-action="cycle-state"
                    data-id=(cycle.id) data-state=(CycleState::Closed.as_str())
                    data-name=(cycle.name) {
                    (shell::icon(listing::ICON_BAN)) "Close cycle"
                }
            }))
        }
        @match cycle.state {
            CycleState::Planned => { (state_button(cycle, CycleState::Open, "Open")) }
            CycleState::Open => { (state_button(cycle, CycleState::Paused, "Pause")) }
            CycleState::Paused => { (state_button(cycle, CycleState::Open, "Open again")) }
            CycleState::Closed => {}
        }
    }
}

fn text_card(id: &str, title: &str, text: &str, none: &str) -> Markup {
    html! {
        section.card aria-labelledby=(id) {
            header { h2 id=(id) { (title) } }
            section {
                @if text.trim().is_empty() {
                    p.meta { (none) }
                } @else {
                    div.markdown { (crate::markdown::render(text)) }
                }
            }
        }
    }
}

fn validation_word(status: Status) -> Option<&'static str> {
    match status {
        Status::NotRequired => None,
        Status::Pending => Some("validation pending"),
        Status::Passed => Some("validated"),
        Status::Failed => Some("validation failed"),
        Status::Inconclusive => Some("validation inconclusive"),
    }
}

fn one(data: &Data) -> Markup {
    let key = data.project.key.as_str();
    let owner = data.user.role == Role::Owner;
    // `load` fails on a cycle that is not there, so there is exactly one.
    let content = data.entries.iter().map(|entry| {
        let cycle = &entry.cycle;
        html! {
            (listing::head(&cycle.name, Some(html! {
                (state_word(cycle.state)) " · " (counts_text(&entry.cards))
            }), html! {
                @if owner { (actions(cycle)) }
            }))
            p.field-msg #page-msg role="alert" {}
            (text_card("cycle-objective-h", "Objective", &cycle.objective, "No objective."))
            (text_card("cycle-criteria-h", "Completion criteria", &cycle.criteria,
                "No completion criteria."))
            section.card aria-labelledby="cycle-cards-h" {
                header { h2 #cycle-cards-h { "Cards" } }
                section {
                    @if entry.cards.is_empty() {
                        p.meta { "No cards yet. Choose this cycle on a card." }
                    } @else {
                        ul.cycle-rows {
                            @for Card { card, validation } in &entry.cards {
                                li {
                                    span.key { (key) "-" (card.number) }
                                    div {
                                        a href={ "/p/" (key) "/" (card.number) } { (card.title) }
                                        @if let Some(word) = validation_word(*validation) {
                                            p.meta { (word) }
                                        }
                                    }
                                    span.chip {
                                        (card.column)
                                        @if card.archived { ", archived" }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    });
    let title = data
        .entries
        .first()
        .map_or("Cycle", |e| e.cycle.name.as_str());
    layout(
        &frame(data, title, "cycle"),
        html! {
            section.page.cycles-page {
                a.wf-back href={ "/p/" (key) "/cycles" } { (shell::icon(ICON_BACK)) "Cycles" }
                @for part in content { (part) }
            }
        },
    )
}
