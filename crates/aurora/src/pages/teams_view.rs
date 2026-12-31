//! Markup of the Teams tab (see `teams.rs`).

use aurora_store::auth::{Role, User};
use aurora_store::team_areas::HistoryLine;
use aurora_store::teams::{Duty, TeamSort};
use maud::{Markup, html};

use super::agent_team;
use super::forms::{field_error, flash};
use super::settings_parts::{self, avatar, card, open_button, quiet};
use super::team_areas;
use super::teams::{CONNECT, HISTORY, MEMBERS, OVERVIEW, PROJECTS, PageData, Row, window_id};
use super::window::{self, Entry, Section, Window};
use super::{listing, settings_view, shell};

/// More projects than this are only counted.
const ROW_PROJECTS: usize = 3;

fn kind_icon(row: &Row) -> &'static str {
    match row.team.sort {
        TeamSort::Agent => listing::ICON_BOT,
        TeamSort::Human => listing::ICON_PEOPLE,
    }
}

fn hue(row: &Row) -> usize {
    if row.team.enabled {
        listing::hue(row.team.user_id)
    } else {
        6
    }
}

/// The projects an agent team may work in, or those a team of people has an
/// area in.
fn projects(row: &Row) -> Vec<&str> {
    let mut keys: Vec<&str> = match &row.agent {
        Some(facts) => facts.agent.projects.iter().map(String::as_str).collect(),
        None => row.team.areas.iter().map(|a| a.project.as_str()).collect(),
    };
    keys.dedup();
    keys
}

/// Who does the team's work: the program, or the people.
fn who(row: &Row) -> String {
    match &row.agent {
        Some(facts) => facts
            .agent
            .private
            .as_ref()
            .map_or_else(String::new, |p| match &p.model {
                Some(model) => format!("{} \u{b7} {model}", p.command),
                None => p.command.clone(),
            }),
        None => row
            .team
            .members
            .iter()
            .map(|m| m.name.as_str())
            .collect::<Vec<_>>()
            .join(", "),
    }
}

/// Runs going, else waiting, else whether the team is on.
fn state_of(row: &Row) -> (&'static str, String) {
    if !row.team.enabled {
        return ("off", "Off".into());
    }
    match &row.agent {
        Some(facts) if facts.running > 0 => ("run", format!("{} running", facts.running)),
        Some(facts) if facts.waiting > 0 => ("wait", format!("{} waiting", facts.waiting)),
        Some(_) => ("on", "Idle".into()),
        None => (
            "on",
            listing::count(row.team.members.len(), "member", "members"),
        ),
    }
}

fn status(row: &Row) -> Markup {
    let (kind, word) = state_of(row);
    settings_parts::state(kind, &word)
}

fn team_row(row: &Row) -> Markup {
    let team = &row.team;
    let projects = projects(row);
    let window = window_id(team.user_id);
    html! {
        li data-team-id=(team.user_id) data-off[!team.enabled] {
            (listing::tile(hue(row), kind_icon(row)))
            div.val-what {
                span {
                    @if row.agent.is_some() {
                        a.val-open href={ "/settings/teams?team=" (team.user_id) } { (team.name) }
                    } @else {
                        button.val-open type="button" data-action="open-dialog" data-dialog=(window)
                            aria-controls=(window) { (team.name) }
                    }
                    @if team.duty == Duty::Role { " " span.badge data-variant="outline" { "Role team" } }
                    @if !team.enabled { " " span.badge data-variant="outline" { "Off" } }
                }
                span.val-meta {
                    (if team.description.is_empty() { "no description" } else { team.description.as_str() })
                }
            }
            span.val-fact.val-wide title=(who(row)) { (who(row)) }
            div.val-chips.val-wide {
                @for key in projects.iter().take(ROW_PROJECTS) { span.val-chip.mono { (key) } }
                @if projects.len() > ROW_PROJECTS {
                    span.val-chip title=(projects.join(", ")) { "+" (projects.len() - ROW_PROJECTS) }
                }
            }
            (status(row))
        }
    }
}

fn team_card(id: &str, title: &str, about: &str, rows: &[&Row], none: Markup) -> Markup {
    card(
        id,
        title,
        (!rows.is_empty()).then_some(rows.len()),
        about,
        html! {},
        html! {
            section {
                @if rows.is_empty() {
                    (none)
                } @else {
                    ul.val-rows.set-teams {
                        @for row in rows { (team_row(row)) }
                    }
                }
            }
        },
    )
}

fn new_dialog(data: &PageData) -> Markup {
    let (name, description, agent) = data.typed.as_ref().map_or(("", "", true), |typed| {
        (typed.name.as_str(), typed.description.as_str(), typed.agent)
    });
    let error = data
        .typed
        .is_some()
        .then_some(data.error.as_deref())
        .flatten();
    listing::dialog(
        "new-team",
        data.typed.is_some(),
        html! {
            form method="post" action="/settings/teams/new" data-busy="Making\u{2026}" {
                input type="hidden" name="request_id" value=(data.request_id);
                (listing::dialog_parts("new-team", "New team",
                    "Everything can be changed later.", html! {
                    section {
                        fieldset.fieldset {
                            legend { "Who is in it" }
                            label.window-check {
                                input.input type="radio" name="sort" value="agent" checked[agent];
                                "An agent (Aurora starts its runs)"
                            }
                            label.window-check {
                                input.input type="radio" name="sort" value="people" checked[!agent];
                                "People (they work with their own agents)"
                            }
                        }
                        div.field {
                            label.label for="new-team-name" { "Name" }
                            input.input #new-team-name type="text" name="name" required maxlength="100"
                                value=(name) autocomplete="off" spellcheck="false"
                                aria-describedby=[error.map(|_| "new-team-name-error")]
                                aria-invalid=[error.map(|_| "true")];
                            (field_error("new-team-name", error))
                        }
                        div.field {
                            label.label for="new-team-description" { "What it owns or does" }
                            textarea.textarea #new-team-description name="description" rows="2" {
                                (description)
                            }
                        }
                    }
                    footer {
                        (listing::cancel())
                        button.btn type="submit" data-variant="primary" { "Create team" }
                    }
                }))
            }
        },
    )
}

fn section(name: &str, title: &str, about: &str, shown: &str, body: Markup) -> Markup {
    let section = Section {
        name,
        title,
        about: html! { (about) },
        tools: html! {},
        list: "Team",
    };
    window::section(&section, shown, body)
}

fn overview(data: &PageData, row: &Row, form: &str) -> Markup {
    let team = &row.team;
    let id = |field: &str| format!("{form}-{field}");
    if !data.owner {
        return html! {
            dl.window-facts {
                div { dt { "Name" } dd { (team.name) } }
                div { dt { "What it owns or does" } dd { (team.description) } }
                div { dt { "Sort" } dd { (if team.duty == Duty::Role { "Role team" } else { "Owner team" }) } }
                div { dt { "Takes work" } dd { (if team.enabled { "Yes" } else { "No" }) } }
            }
        };
    }
    html! {
        form.window-section #(form) method="post" action={ "/settings/teams/" (team.user_id) "/save" }
            data-busy="Saving\u{2026}" data-keep {
            input type="hidden" name="request_id" value=(data.request_id);
            div.field {
                label.label for=(id("name")) { "Name" }
                input.input id=(id("name")) type="text" name="name" required maxlength="100"
                    value=(team.name) autocomplete="off" spellcheck="false";
                p.hint { "Mentioned as @" (team.name) ". Every member is told." }
            }
            div.field {
                label.label for=(id("description")) { "What it owns or does" }
                textarea.textarea id=(id("description")) name="description" rows="2" {
                    (team.description)
                }
            }
            div.field {
                label.label for=(id("duty")) { "Sort" }
                select.select id=(id("duty")) name="duty" {
                    option value="owner" selected[team.duty == Duty::Owner] { "Owner team: holds an area" }
                    option value="role" selected[team.duty == Duty::Role] { "Role team: acts on anyone's work" }
                }
            }
            @if !team.personal {
                div.window-switches {
                    label {
                        span {
                            strong { "Takes work" }
                            span.meta { "Off: no new card can be given to it, and mentions leave it out." }
                        }
                        input.input type="checkbox" role="switch" name="enabled" value="on"
                            checked[team.enabled];
                    }
                }
            }
        }
        @if team.personal {
            p.meta { "The own team of one person. It stays as long as their account does." }
        } @else {
            @let dialog = format!("delete-team-{}", team.user_id);
            div.window-pinned {
                div {
                    strong { "Delete this team" }
                    span.meta {
                        @if row.open_cards > 0 {
                            "It has " (row.open_cards) " open "
                            (if row.open_cards == 1 { "card" } else { "cards" })
                            ". Give them to another team first."
                        } @else {
                            "Its finished cards keep its name."
                        }
                    }
                }
                button.btn data-variant="destructive" data-size="sm" type="button"
                    data-action="open-dialog" data-dialog=(dialog) aria-controls=(dialog)
                    disabled[row.open_cards > 0] { "Delete" }
            }
        }
    }
}

fn delete_dialog(data: &PageData, row: &Row) -> Markup {
    let id = format!("delete-team-{}", row.team.user_id);
    html! {
        dialog.dialog.confirm-dialog id=(id) aria-labelledby={ (id) "-title" }
            aria-describedby={ (id) "-about" } {
            form method="post" action={ "/settings/teams/" (row.team.user_id) "/delete" }
                data-busy="Deleting\u{2026}" {
                input type="hidden" name="request_id" value=(data.request_id);
                (listing::dialog_parts(&id, &format!("Delete \u{201c}{}\u{201d}?", row.team.name),
                    "Its members leave it and its areas are left without a team. This cannot be undone.",
                    html! {
                    footer {
                        (listing::cancel())
                        button.btn data-variant="destructive" type="submit" { "Delete team" }
                    }
                }))
            }
        }
    }
}

fn person(data: &PageData, id: i64) -> Option<&User> {
    data.people.iter().find(|user| user.id == id)
}

fn members(data: &PageData, row: &Row) -> Markup {
    let team = &row.team;
    let editable = data.owner && !team.personal;
    let dialog = format!("add-person-{}", team.user_id);
    html! {
        @if team.members.is_empty() {
            div.dash-quiet {
                (listing::tile(6, listing::ICON_PEOPLE))
                p { strong { "Nobody is in it yet" } "Add the people who do its cards." }
            }
        } @else {
            ul.window-rows.rows-people {
                @for member in &team.members {
                    @let user = person(data, member.user_id);
                    li data-user-id=(member.user_id) {
                        @if let Some(user) = user { (avatar(user)) } @else { span {} }
                        div {
                            span.row-name { (member.name) }
                            span.meta {
                                (match user.map(|u| u.role) { Some(Role::Owner) => "Owner", _ => "Member" })
                                @if user.is_some_and(|u| u.disabled) { " \u{b7} disabled" }
                            }
                        }
                        @if editable {
                            form method="post" data-busy="Removing\u{2026}"
                                action={ "/settings/teams/" (team.user_id) "/members/" (member.user_id) "/remove" } {
                                input type="hidden" name="request_id" value=(data.request_id);
                                button.btn data-variant="ghost" data-size="icon-sm" type="submit" {
                                    (shell::icon(listing::ICON_CLOSE))
                                    span.sr-only { "Remove " (member.name) }
                                }
                            }
                        }
                    }
                }
            }
        }
        @if team.personal {
            p.meta { "A person's own team has that person and no one else." }
        }
        @if editable {
            div { (open_button(&dialog, "Add a person")) }
        }
    }
}

/// Who can still be added.
fn addable<'a>(data: &'a PageData, row: &Row) -> Vec<&'a User> {
    data.people
        .iter()
        .filter(|user| !user.disabled)
        .filter(|user| row.team.members.iter().all(|m| m.user_id != user.id))
        .collect()
}

fn add_dialog(data: &PageData, row: &Row) -> Markup {
    let id = format!("add-person-{}", row.team.user_id);
    let people = addable(data, row);
    listing::dialog(
        &id,
        false,
        html! {
            form method="post" action={ "/settings/teams/" (row.team.user_id) "/members" }
                data-busy="Adding\u{2026}" {
                input type="hidden" name="request_id" value=(data.request_id);
                (listing::dialog_parts(&id, "Add a person", "Agents cannot be members.", html! {
                    section {
                        @if people.is_empty() {
                            p { "Everybody with an account is in this team." }
                        } @else {
                            div.field {
                                label.label for={ (id) "-person" } { "Person" }
                                select.select id={ (id) "-person" } name="person" {
                                    @for user in &people { option value=(user.id) { (user.name) } }
                                }
                            }
                        }
                    }
                    footer {
                        (listing::cancel())
                        button.btn type="submit" data-variant="primary" disabled[people.is_empty()] {
                            "Add"
                        }
                    }
                }))
            }
        },
    )
}

/// The History section of a team of either sort.
pub(super) fn history(lines: &[HistoryLine]) -> Markup {
    html! {
        @if lines.is_empty() {
            p.meta { "Nothing was changed yet." }
        } @else {
            ul.window-rows.rows-team {
                @for line in lines {
                    li {
                        (listing::tile(6, listing::ICON_LOG))
                        div {
                            span.row-name { (line.what) }
                            @if let Some(by) = &line.by { span.meta { "by " (by) } }
                        }
                        span.meta { (super::time::when_tag(line.at)) }
                    }
                }
            }
        }
    }
}

/// The window of one team of people, and the dialogs opened from it.
fn team_window(data: &PageData, row: &Row) -> Markup {
    let team = &row.team;
    let id = window_id(team.user_id);
    let form = format!("{id}-form");
    let open = data.open.as_ref().filter(|(open, _)| *open == team.user_id);
    let shown = open.map_or(OVERVIEW, |(_, section)| section.as_str());
    let error = data
        .typed
        .is_none()
        .then_some(data.error.as_deref())
        .flatten();
    let message = open.map(|_| flash(data.notice, error));
    let list = html! {
        (window::group("Team", &[
            Entry::new(OVERVIEW, "Overview", listing::ICON_INFO),
            Entry::new(MEMBERS, "Members", listing::ICON_PEOPLE).counting(team.members.len()),
            Entry::new(HISTORY, "History", listing::ICON_LOG),
        ], shown))
        (window::group("Work", &[
            Entry::new(PROJECTS, "Projects", listing::ICON_FOLDERS).counting(row.projects.rows.len()),
            Entry::new(CONNECT, "Members' agents", listing::ICON_PLAY),
        ], shown))
    };
    let sections = html! {
        (section(OVERVIEW, "Overview", "Who it is and what it is for.", shown, html! {
            @if shown == OVERVIEW { @if let Some(message) = &message { (message) } }
            (overview(data, row, &form))
        }))
        (section(MEMBERS, "Members", "People only. Each acts with their own rights.", shown, html! {
            @if shown == MEMBERS { @if let Some(message) = &message { (message) } }
            (members(data, row))
        }))
        (section(HISTORY, "History", "The newest first.", shown, history(&row.history)))
        (team_areas::sections(data, team, &row.projects, shown, message.as_ref()))
        (section(CONNECT, "Members' agents", "How a member's own AI agent does this team's cards.", shown, html! {
            p {
                "Aurora starts no run for this team. A member connects their AI agent to Aurora over "
                "MCP with their own account and asks it to do a card. It reads the brief, moves the "
                "card, and leaves a handoff comment in their name."
            }
            div {
                a.btn data-variant="outline" data-size="sm" href="/settings/mcp" { "Connect an assistant" }
            }
        }))
    };
    html! {
        (window::window(&Window {
            id: &id,
            label: &format!("Team {}", team.name),
            size: None,
            open: open.is_some(),
            about: window::about(
                listing::tile(hue(row), listing::ICON_PEOPLE),
                &team.name,
                html! { "Human team" @if !team.enabled { " \u{b7} off" } },
            ),
            list,
            sections,
            form: data.owner.then_some(form.as_str()),
        }))
        (team_areas::dialogs(data, team, &row.projects))
        @if data.owner {
            @if !team.personal {
                (delete_dialog(data, row))
                (add_dialog(data, row))
            }
        }
    }
}

/// The window of the agent team the address names.
fn agent_window(data: &PageData) -> Markup {
    let Some((open, section)) = &data.open else {
        return html! {};
    };
    let (Some(agent), Some(row)) = (
        &data.agent,
        data.rows.iter().find(|row| row.team.user_id == *open),
    ) else {
        return html! {};
    };
    agent_team::window(&agent_team::Shown {
        page: data,
        team: &row.team,
        projects: &row.projects,
        history: &row.history,
        data: agent,
        duty: row.team.duty,
        hue: hue(row),
        state: state_of(row).1,
        section,
        notice: data.notice,
        error: data
            .typed
            .is_none()
            .then_some(data.error.as_deref())
            .flatten(),
    })
}

fn housekeeping_row(hue: usize, icon: &str, name: Markup, command: &str, note: Markup) -> Markup {
    html! {
        li {
            (listing::tile(hue, icon))
            div.val-what {
                span.val-name { (name) }
                @if !command.is_empty() { span.val-command title=(command) { (command) } }
            }
            span.val-fact { (note) }
        }
    }
}

/// One kept working copy: what it holds, its size and, when nothing would be
/// lost, the button that removes it.
fn copy_row(copy: &crate::housekeeping::KeptCopy) -> Markup {
    let holds = copy.holds.as_ref();
    html! {
        li {
            (listing::tile(2, listing::ICON_BROOM))
            div.val-what {
                span.val-name { "Working copy of run " (copy.run) }
                @let branch = copy.branch.as_deref().unwrap_or("no branch");
                span.val-command title=(branch) { (branch) }
                @if let Some(holds) = holds {
                    span.meta { (holds.summary()) }
                    @if !holds.files.is_empty() {
                        details.val-more {
                            summary { "Uncommitted files" }
                            pre.val-output { (holds.files.join("\n")) }
                        }
                    }
                }
            }
            span.val-fact {
                (copy.state.as_str())
                @if !copy.folder_exists { ", folder missing" }
                @if let Some(bytes) = copy.size_bytes {
                    ", " (crate::housekeeping::size_text(bytes))
                }
            }
            @if holds.is_some_and(|h| h.removable) {
                form.card-action method="post"
                    action={ "/settings/teams/copies/" (copy.run) "/remove" }
                    data-busy="Removing\u{2026}" {
                    button.btn data-variant="outline" type="submit"
                        aria-label={ "Remove the working copy of run " (copy.run) } { "Remove" }
                }
            }
        }
    }
}

/// Kept working copies and what start-up reconciliation leaves for the owner
/// to decide; nothing when there is none.
fn housekeeping_card(report: &crate::housekeeping::Report, notice: Option<&str>) -> Markup {
    let copies = report.unknown_working_copies.len() + report.kept_working_copies.len();
    let found = copies + report.leftover_processes.len();
    if found == 0 {
        return html! {};
    }
    card(
        "housekeeping",
        "Housekeeping",
        Some(found),
        "Working copies kept after runs, and what a crash left behind",
        html! {},
        html! {
            section {
                @if let Some(notice) = notice {
                    div.alert data-variant="destructive" role="alert" { h2 { (notice) } }
                }
                ul.val-rows.set-notes {
                    @for copy in &report.kept_working_copies {
                        (copy_row(copy))
                    }
                    @for copy in &report.unknown_working_copies {
                        (housekeeping_row(6, listing::ICON_FOLDERS,
                            html! { "A " (copy.kind) " Aurora does not know" }, &copy.name,
                            html! { "look inside before removing it" }))
                    }
                    @for left in &report.leftover_processes {
                        (housekeeping_row(6, listing::ICON_TERMINAL,
                            html! { "Process of run " (left.run) }, "", html! { (left.note) }))
                    }
                }
                @if copies > 0 {
                    details.val-more.set-more {
                        summary { "Remove a working copy by hand" }
                        pre.val-output {
                            "git -C <repository> worktree remove <worktree folder>      # add --force for a dirty one\n"
                            "git -C <repository> branch -D aurora/<KEY>-<n>-run<id>\n"
                            "git -C <repository> worktree prune                          # if the folder was deleted by hand"
                        }
                    }
                }
            }
        },
    )
}

pub(super) fn page(data: &PageData) -> Markup {
    let of = |wanted: fn(&Row) -> bool| data.rows.iter().filter(|r| wanted(r)).collect::<Vec<_>>();
    let agents = of(|r| r.team.sort == TeamSort::Agent);
    let humans = of(|r| r.team.sort == TeamSort::Human && !r.team.personal);
    let solo = of(|r| r.team.personal);
    let summary = format!(
        "{} \u{b7} {}",
        listing::count(agents.len(), "agent team", "agent teams"),
        listing::count(humans.len(), "human team", "human teams"),
    );
    // A refusal that belongs to no open window.
    let loose = data.open.is_none();
    let error = data
        .typed
        .is_none()
        .then_some(data.error.as_deref())
        .flatten();
    settings_view::tab_page(
        "Teams \u{b7} Settings",
        "settings",
        &data.user,
        "teams",
        html! {
            (settings_view::tab_head("Teams", Some(html! { (summary) }), html! {
                @if data.owner { (open_button("new-team", "New team")) }
            }))
            @if loose { (flash(data.notice, error)) }
            div.val-stack {
                (team_card("agent-teams", "Agent teams", "Aurora starts their runs.", &agents,
                    agent_team::none_yet()))
                (team_card("human-teams", "Human teams",
                    "Their members do the cards with their own AI agent. Aurora starts nothing.",
                    &humans, quiet(listing::ICON_PEOPLE, html! { "No human team yet." }, html! {})))
                (team_card("solo-teams", "One person",
                    "Every account has a team of one. They are made by themselves and can be renamed.",
                    &solo, quiet(listing::ICON_PEOPLE, html! { "No account has a team of its own." }, html! {})))
                @if !agents.is_empty() { (super::team_usage::card(&data.usage)) }
            }
            @if let Some(report) = &data.housekeeping {
                (housekeeping_card(report, data.housekeeping_notice.as_deref()))
            }
            @for row in data.rows.iter().filter(|r| r.team.sort == TeamSort::Human) {
                (team_window(data, row))
            }
            (agent_window(data))
            @if data.owner { (new_dialog(data)) }
        },
    )
}
