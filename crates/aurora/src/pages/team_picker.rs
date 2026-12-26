//! How a card shows its team, and the one picker a card is given to a team
//! with. A person is never offered: they are reached through their teams.

use std::collections::BTreeSet;

use aurora_store::rusqlite::Connection;
use aurora_store::teams::{self, Team, TeamSort};
use aurora_store::{StoreError, agents};
use maud::{Markup, html};

use super::view::ICON_CHEVRON;
use super::{listing, shell};

/// Every team, and which of them a picker of one project offers.
#[derive(Default)]
pub(super) struct Teams {
    all: Vec<Team>,
    /// The user ids of the teams that can be given a card.
    offered: BTreeSet<i64>,
}

impl Teams {
    /// Of `project`: the enabled teams, an agent team only when the project is
    /// open to it.
    pub(super) fn load(conn: &Connection, project: &str) -> Result<Teams, StoreError> {
        let all = teams::list(conn)?;
        let mut offered = BTreeSet::new();
        for team in all.iter().filter(|team| team.enabled) {
            let open = match team.sort {
                TeamSort::Human => true,
                TeamSort::Agent => agents::agent_access(conn, team.user_id)?
                    .is_some_and(|access| access.projects.iter().any(|p| p == project)),
            };
            if open {
                offered.insert(team.user_id);
            }
        }
        Ok(Teams { all, offered })
    }

    /// The enabled teams of people: who can answer for something that waits
    /// for a person.
    pub(super) fn of_people(conn: &Connection) -> Result<Teams, StoreError> {
        let all = teams::list(conn)?;
        let offered = all
            .iter()
            .filter(|team| team.enabled && team.sort == TeamSort::Human)
            .map(|team| team.user_id)
            .collect();
        Ok(Teams { all, offered })
    }

    pub(super) fn get(&self, user_id: i64) -> Option<&Team> {
        self.all.iter().find(|team| team.user_id == user_id)
    }

    /// The team of an agent in the registry.
    pub(super) fn of_agent(&self, agent_id: i64) -> Option<&Team> {
        self.all.iter().find(|team| team.agent_id == Some(agent_id))
    }

    pub(super) fn offers(&self, user_id: i64) -> bool {
        self.offered.contains(&user_id)
    }

    /// The team of people with this user id.
    pub(super) fn people(&self, user_id: Option<i64>) -> Option<&Team> {
        self.get(user_id?)
            .filter(|team| team.sort == TeamSort::Human)
    }

    /// The teams the person is a member of.
    pub(super) fn of_member(&self, person: i64) -> Vec<i64> {
        self.all
            .iter()
            .filter(|team| team.members.iter().any(|m| m.user_id == person))
            .map(|team| team.user_id)
            .collect()
    }

    /// Those to list where cards can be told apart by team: the offered ones
    /// and any other that is in `holding`.
    pub(super) fn listed(&self, holding: &BTreeSet<i64>) -> Vec<&Team> {
        self.all
            .iter()
            .filter(|team| self.offers(team.user_id) || holding.contains(&team.user_id))
            .collect()
    }
}

fn icon(team: &Team) -> &'static str {
    match team.sort {
        TeamSort::Agent => listing::ICON_BOT,
        TeamSort::Human => listing::ICON_PEOPLE,
    }
}

/// The small tile of a team.
pub(super) fn tile(team: &Team) -> Markup {
    let hue = if team.enabled {
        listing::hue(team.user_id)
    } else {
        6
    };
    html! { span.team-mark { (listing::tile(hue, icon(team))) } }
}

/// "agent team" or "human team".
pub(super) fn sort_word(team: &Team) -> &'static str {
    match team.sort {
        TeamSort::Agent => "agent team",
        TeamSort::Human => "human team",
    }
}

/// The team's tile and name.
pub(super) fn chip(team: &Team) -> Markup {
    html! {
        span.team-chip title={ (team.name) " (" (sort_word(team)) ")" } {
            (tile(team))
            span.sr-only { "Team: " }
            span.team-chip-name { (team.name) }
        }
    }
}

/// What a picker line says under the team's name.
fn about(team: &Team) -> String {
    let members = team
        .members
        .iter()
        .map(|m| m.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    [members.as_str(), team.description.as_str()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" \u{b7} ")
}

fn option(team: &Team, chosen: bool) -> Markup {
    let about = about(team);
    html! {
        div role="menuitemradio" aria-checked=(chosen.to_string()) data-value=(team.user_id)
            data-find=(format!("{} {about}", team.name).to_lowercase()) {
            (tile(team))
            span.team-words {
                span { (team.name) }
                @if !about.is_empty() { small { (about) } }
            }
        }
    }
}

/// What a [`picker`] is for and starts on.
pub(super) struct Pick<'a> {
    pub id: &'a str,
    /// The name its value is sent under.
    pub name: &'a str,
    /// The card field it saves when changed, on a card.
    pub field: Option<&'a str>,
    /// The holder now, and its name for one that is not a team any more.
    pub current: Option<(i64, &'a str)>,
    /// What choosing nothing is called.
    pub none: &'a str,
}

/// A field's control: the library's dropdown with the teams in groups, a box
/// to find one, and a hidden input with the chosen team's user id. Its label
/// has the id `{id}-label`.
pub(super) fn picker(teams: &Teams, pick: &Pick<'_>) -> Markup {
    let id = pick.id;
    let current = pick.current.map(|(id, _)| id);
    let held = current.and_then(|id| teams.get(id));
    let value = current.map(|id| id.to_string()).unwrap_or_default();
    let shown = |team: &&Team| teams.offers(team.user_id) || Some(team.user_id) == current;
    let group = |title: &str, key: &str, wanted: &dyn Fn(&Team) -> bool| {
        let found: Vec<&Team> = teams
            .all
            .iter()
            .filter(shown)
            .filter(|team| wanted(team))
            .collect();
        html! {
            @if !found.is_empty() {
                div role="group" aria-labelledby={ (id) "-" (key) } {
                    div role="heading" id={ (id) "-" (key) } { (title) }
                    @for team in found { (option(team, Some(team.user_id) == current)) }
                }
            }
        }
    };
    let nothing = html! { span.avatar.avatar-sm.avatar-none aria-hidden="true" {} (pick.none) };
    html! {
        div.dropdown-menu.picker.team-picker #(id) data-default=(value) {
            button.btn data-variant="outline" type="button" id={ (id) "-trigger" } aria-haspopup="menu"
                aria-controls={ (id) "-menu" } aria-expanded="false"
                aria-labelledby={ (id) "-label " (id) "-trigger" } {
                span.chosen {
                    @if let Some(team) = held {
                        (tile(team)) span.team-words { span { (team.name) } }
                    } @else if let Some((_, name)) = pick.current {
                        span { (name) }
                    } @else {
                        (nothing)
                    }
                }
                (shell::icon(ICON_CHEVRON))
            }
            div id={ (id) "-popover" } data-popover aria-hidden="true" data-align="start" {
                input.input.team-find type="search" placeholder="Find a team" aria-label="Find a team"
                    autocomplete="off";
                div role="menu" id={ (id) "-menu" } aria-labelledby={ (id) "-label" } {
                    // A holder that is no team stays chosen until another is picked.
                    @if let (Some((other, name)), None) = (pick.current, held) {
                        div role="menuitemradio" aria-checked="true" data-value=(other)
                            data-find=(name.to_lowercase()) { span { (name) } }
                    }
                    (group("Agent teams", "agents", &|t| t.sort == TeamSort::Agent))
                    (group("Human teams", "people", &|t| t.sort == TeamSort::Human && !t.personal))
                    (group("One person", "solo", &|t| t.personal))
                    div role="menuitemradio" aria-checked=(current.is_none().to_string()) data-value=""
                        data-find="" { (nothing) }
                }
                p.meta.team-none hidden { "No team matches. A person is found through their team." }
            }
            input type="hidden" name=(pick.name) value=(value) data-field=[pick.field];
        }
    }
}
