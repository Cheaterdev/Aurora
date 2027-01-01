//! Markup of the project settings (see `project_settings.rs`): the page with
//! the list of sections, the parts every section is made of, and
//! the sections that are only a form or a list. Teams and webhooks have
//! files of their own.

use aurora_store::coordinator::{MAX_DAILY_LIMIT, State};
use aurora_store::ideas::Approver;
use aurora_store::notes::NotesInfo;
use aurora_store::projects::{
    Column, IssueCounts, IssueType, Label, MAX_BRANCH_CHARS, MAX_REPO_PATH_CHARS,
    MAX_REPO_URL_CHARS, MAX_RULES_CHARS, StateType,
};
use maud::{Markup, html};

use super::project_settings::{Approvers, Integration, Save, Section, Shell, Shown, Switches};
use super::time::when_tag;
use super::view::{Frame, layout};
use super::{listing, shell};

pub(super) const ICON_CHEVRON: &str = "M9 6l6 6-6 6";
pub(super) const ICON_BACK: &str = "M19 12H5 M11 6l-6 6 6 6";
pub(super) const ICON_SLIDERS: &str =
    "M4 6h9 M17 6h3 M15 4v4 M4 12h3 M11 12h9 M9 10v4 M4 18h11 M19 18h1 M17 16v4";
const ICON_COLUMNS: &str = "M4 4h4v16H4z M10 4h4v11h-4z M16 4h4v7h-4z";
const ICON_TYPE: &str = "M12 4a8 8 0 1 0 0 16 8 8 0 1 0 0-16z M12 10a2 2 0 1 0 0 4 2 2 0 1 0 0-4z";
const ICON_TAG: &str = "M3 12V4h8l10 10-8 7z M7.5 8h.01";
const ICON_PIN: &str = "M9 4h6 M10 4v6l-3 4h10l-3-4V4 M12 14v7";
const ICON_MERGE: &str = "M6 2.5a2.5 2.5 0 1 0 0 5 2.5 2.5 0 1 0 0-5z M6 16.5a2.5 2.5 0 1 0 0 5 2.5 2.5 0 1 0 0-5z M18 10.500a2.500 2.500 0 1 0 0 5 2.500 2.500 0 1 0 0-5z M6 7.500v9 M6 7.500c0 4 4 5.500 9.500 5.500";
const ICON_GRIP: &str = "M9 6h.01 M15 6h.01 M9 12h.01 M15 12h.01 M9 18h.01 M15 18h.01";
const ICON_LOCK: &str = "M6 11h12v9H6z M9 11V8a3 3 0 0 1 6 0v3";
const ICON_UP: &str = "M12 19V5 M6 11l6-6 6 6";
const ICON_DOWN: &str = "M12 5v14 M6 13l6 6 6-6";

struct Entry {
    name: &'static str,
    title: &'static str,
    icon: &'static str,
    count: Option<usize>,
}

/// The sections this person has, in groups.
fn groups(shell: &Shell) -> Vec<(&'static str, Vec<Entry>)> {
    let entry = |name, title, icon, count| Entry {
        name,
        title,
        icon,
        count,
    };
    let mut agents = Vec::new();
    let mut code = Vec::new();
    if shell.owner {
        agents.push(entry("notes", "Coordinator notes", ICON_PIN, None));
        code.push(entry(
            "repository",
            "Repository",
            listing::ICON_BRANCH,
            None,
        ));
        code.push(entry("integration", "Integration", ICON_MERGE, None));
    }
    let mut access = vec![entry(
        "approvers",
        "Approvers",
        listing::ICON_HAND,
        Some(shell.approvers),
    )];
    if let Some(count) = shell.webhooks {
        access.push(entry(
            "webhooks",
            "Webhooks",
            listing::ICON_HOOK,
            Some(count),
        ));
    }
    let mut all = vec![
        (
            "Project",
            vec![
                entry("general", "General", ICON_SLIDERS, None),
                entry("teams", "Teams", listing::ICON_PEOPLE, Some(shell.teams)),
                entry("columns", "Columns", ICON_COLUMNS, Some(shell.columns)),
                entry("types", "Card types", ICON_TYPE, Some(shell.types)),
                entry("labels", "Labels", ICON_TAG, Some(shell.labels)),
            ],
        ),
        ("Agents", agents),
        ("Code", code),
        ("Access", access),
    ];
    all.retain(|(_, entries)| !entries.is_empty());
    all
}

/// The line under the title of the page.
fn about(shell: &Shell) -> String {
    format!(
        "{} \u{b7} {} \u{b7} {}",
        shell.project.name,
        listing::count(shell.teams, "team", "teams"),
        listing::count(shell.columns, "column", "columns"),
    )
}

/// The whole page around `settings`.
pub(super) fn page(shell: &Shell, settings: &Markup) -> Markup {
    let title = format!("Project settings: {}", shell.project.name);
    let mut frame = Frame::new(&title, "project-settings");
    frame.user = Some(&shell.user);
    frame.project = Some(&shell.project);
    layout(
        &frame,
        html! {
            section.page.projects-page {
                (listing::head("Project settings", Some(html! { (about(shell)) }), html! {}))
                (settings)
            }
        },
    )
}

/// The list of sections and the picked one; the script swaps it whole.
pub(super) fn settings(shell: &Shell, shown: &Shown) -> Markup {
    let key = &shell.project.key;
    let base = format!("/p/{key}/settings");
    html! {
        div.set-page #project-settings data-project=(key) data-address=(shown.address)
            data-about=(about(shell)) data-picked[shown.address != base] {
            nav.set-nav aria-label="Project settings sections" {
                @for (group, entries) in groups(shell) {
                    div.window-group {
                        p { (group) }
                        @for entry in entries {
                            a href={ (base) "/" (entry.name) }
                                aria-current=[(entry.name == shown.section).then_some("page")] {
                                (shell::icon(entry.icon))
                                span { (entry.title) }
                                @if let Some(count) = entry.count.filter(|count| *count > 0) {
                                    span.meta { (count) }
                                }
                                (shell::icon(ICON_CHEVRON))
                            }
                        }
                    }
                }
            }
            div.set-body.window.surface-card {
                div.window-body tabindex="-1" { (shown.body) }
                @if let Some(save) = &shown.save { (save_bar(save)) }
            }
            (super::window::leave_dialog("settings-leave", "leave-settings"))
            (ask_dialog())
            (rename_dialog())
        }
    }
}

/// The bar under the body. Its button sends `#window-form`, wherever that is.
fn save_bar(save: &Save) -> Markup {
    let (word, new) = match save {
        Save::Changes => ("Save", false),
        Save::New(word) => (*word, true),
    };
    html! {
        div.window-bar data-new[new] {
            p.field-msg data-message-for="window-form" role="alert" {}
            @if !new {
                span.meta { "Not saved yet" }
                button.btn type="button" data-variant="outline" data-action="discard-settings" { "Discard" }
            }
            button.btn type="submit" form="window-form" data-variant="primary" { (word) }
        }
    }
}

/// Asks before something is deleted; the script puts in the words that the
/// button pressed carries.
fn ask_dialog() -> Markup {
    listing::dialog(
        "settings-ask",
        false,
        html! {
            form data-form="settings-delete" {
                (listing::dialog_parts("settings-ask", "Delete it?", "", html! {
                    section { p.field-msg role="alert" {} }
                    footer {
                        (listing::cancel())
                        button.btn type="submit" data-variant="destructive" { "Delete" }
                    }
                }))
            }
        },
    )
}

/// Renames a column, a type or a label. The button that opens it carries the
/// path in the API and the name; a label's also the colour.
fn rename_dialog() -> Markup {
    listing::dialog(
        "settings-rename",
        false,
        html! {
            form data-form="settings-rename" {
                (listing::dialog_parts("settings-rename", "Rename", "Cards that use it follow.", html! {
                    section {
                        div.add-row {
                            label.swatch title="Colour" {
                                span.sr-only { "Colour" }
                                input name="color" type="color" value="#808080";
                            }
                            label.sr-only for="rename-name" { "Name" }
                            input.input #rename-name name="name" required maxlength="100" autocomplete="off";
                        }
                        p.field-msg role="alert" {}
                    }
                    footer {
                        (listing::cancel())
                        button.btn type="submit" data-variant="primary" { "Save" }
                    }
                }))
            }
        },
    )
}

// ---- the parts of a section ----

/// The title, a sentence and the tools of a section. On a phone a link back to
/// the list of sections stands above it.
pub(super) fn head(key: &str, title: &str, about: &str, tools: Markup) -> Markup {
    html! {
        a.window-back.phone-only href={ "/p/" (key) "/settings" } { (shell::icon(ICON_BACK)) "Project settings" }
        (head_text(title, html! { (about) }, tools))
    }
}

/// The head of one thing inside a section, with the way back to the section.
pub(super) fn sub_head(back: &str, section: &str, title: &str, about: Markup) -> Markup {
    html! {
        a.window-back href=(back) { (shell::icon(ICON_BACK)) (section) }
        (head_text(title, about, html! {}))
    }
}

pub(super) fn head_text(title: &str, about: Markup, tools: Markup) -> Markup {
    html! {
        div.window-head {
            div {
                h2 { (title) }
                p.meta { (about) }
            }
            (tools)
        }
    }
}

/// A titled part of a section.
pub(super) fn block(title: &str, about: &str, body: Markup) -> Markup {
    html! {
        section.window-block {
            h3 { (title) }
            p.meta { (about) }
            (body)
        }
    }
}

/// Nothing here yet.
pub(super) fn quiet(icon: &str, title: &str, text: &str, action: Markup) -> Markup {
    html! {
        div.dash-quiet {
            (listing::tile(6, icon))
            p { strong { (title) } (text) }
            (action)
        }
    }
}

/// The link of a row that leads further in; it covers the row.
pub(super) fn row_link(href: &str, name: &str) -> Markup {
    html! { a.row-link href=(href) { (name) } }
}

pub(super) fn row_arrow() -> Markup {
    shell::icon(ICON_CHEVRON)
}

fn issues(count: i64, none: &str) -> String {
    match count {
        0 => none.to_string(),
        1 => "1 card".to_string(),
        n => format!("{n} cards"),
    }
}

/// The item that opens the question before `path` is deleted.
pub(super) struct Delete<'a> {
    pub path: String,
    pub name: &'a str,
    pub text: String,
    /// The settings address to show afterwards, when it is another one.
    pub next: Option<String>,
}

impl Delete<'_> {
    /// `menu` draws it as an item of a menu, else as a button.
    pub fn button(&self, label: &str, menu: bool) -> Markup {
        html! {
            button.danger-item[menu].btn[!menu].danger[!menu] type="button" role=[menu.then_some("menuitem")]
                data-variant=[(!menu).then_some("outline")] data-size=[(!menu).then_some("sm")]
                data-action="ask-settings-delete" data-path=(self.path)
                data-title={ "Delete \u{201c}" (self.name) "\u{201d}?" } data-text=(self.text)
                data-next=[&self.next] {
                (shell::icon(listing::ICON_TRASH)) (label)
            }
        }
    }
}

/// The menu of a column, type or label. `used` says why it cannot be deleted.
fn row_menu(
    id: &str,
    path: &str,
    name: &str,
    color: Option<&str>,
    used: bool,
    text: &str,
    more: Markup,
) -> Markup {
    listing::menu(
        id,
        name,
        html! {
            button type="button" role="menuitem" data-action="rename-setting" data-dialog="settings-rename"
                data-form-action=(path) data-fill-name=(name) data-fill-color=[color] {
                (shell::icon(listing::ICON_EDIT))
                @if color.is_some() { "Rename or recolour" } @else { "Rename" }
            }
            (more)
            hr role="separator";
            @if used {
                button type="button" role="menuitem" aria-disabled="true" {
                    (shell::icon(listing::ICON_TRASH)) "Delete: in use"
                }
            } @else {
                (Delete { path: path.to_string(), name, text: text.to_string(), next: None }.button("Delete", true))
            }
        },
    )
}

// ---- the sections ----

pub(super) fn section(shell: &Shell, section: &Section) -> Shown {
    let (name, body, save) = match section {
        Section::General(switches) => ("general", general(shell, *switches), Some(Save::Changes)),
        Section::Columns(columns, counts) => {
            ("columns", columns_body(shell, columns, counts), None)
        }
        Section::Types(types, counts) => ("types", types_body(shell, types, counts), None),
        Section::Labels(labels, counts) => ("labels", labels_body(shell, labels, counts), None),
        Section::Notes(notes, documents) => {
            let titles: Vec<(i64, &str)> = documents
                .iter()
                .map(|doc| (doc.id, doc.title.as_str()))
                .collect();
            let save = (!titles.is_empty()).then_some(Save::Changes);
            ("notes", notes_body(shell, notes, &titles), save)
        }
        Section::Repository => ("repository", repository(shell), Some(Save::Changes)),
        Section::Integration(settings) => ("integration", integration(shell, settings), None),
        Section::Approvers(data) => ("approvers", approvers(shell, data), None),
    };
    Shown {
        section: name,
        address: format!("/p/{}/settings/{name}", shell.project.key),
        body,
        save,
    }
}

/// `switches` are the owner's; `None` for everyone else.
fn general(shell: &Shell, switches: Option<Switches>) -> Markup {
    let project = &shell.project;
    html! {
        (head(&project.key, "General", "What this project is called and what every agent in it must follow.", html! {}))
        form.window-form #window-form data-form="project-general" data-keep {
            div.field {
                label.label for="project-title" { "Name" }
                input.input #project-title name="name" required maxlength="100" autocomplete="off"
                    value=(project.name);
            }
            div.field {
                span.label { "Key" }
                p.window-fixed {
                    span.badge.mono data-variant="outline" { (shell::icon(ICON_LOCK)) (project.key) }
                    span.meta { "Every card starts with it, so it never changes." }
                }
            }
            (block("Rules for agents", "Given to every agent with every card of this project.", html! {
                textarea.textarea #project-rules name="rules" rows="8" maxlength=(MAX_RULES_CHARS)
                    aria-label="Rules for agents" placeholder="One rule per line, such as: run the tests before you finish." {
                    (project.rules)
                }
            }))
        }
        @if let Some(Switches { open_cycle_only, coordinator }) = switches {
            div.window-switches {
                label {
                    span {
                        strong { "Coordinator" }
                        span.meta {
                            "Starts the ready cards of the open cycle by itself, in order. \
                             Approved plans start either way. "
                            @if coordinator.state == State::Paused {
                                "Work is paused: resume it on the board. "
                            }
                            "Saves at once."
                        }
                    }
                    input.input type="checkbox" role="switch" name="on" data-setting="/coordinator"
                        checked[coordinator.switched_on()];
                }
                label {
                    span {
                        strong { "Coordinator starts per day" }
                        span.meta { "The most cards it starts in one day (UTC). Saves at once." }
                    }
                    input.input type="number" name="daily_limit" min="0" max=(MAX_DAILY_LIMIT)
                        data-setting="/coordinator" value=(coordinator.daily_limit);
                }
                label {
                    span {
                        strong { "Agents work only on the open cycle" }
                        span.meta {
                            "A run of any other card waits in the queue. Runs already going are left alone. Saves at once."
                        }
                    }
                    input.input type="checkbox" role="switch" name="required" data-setting="/cycle-requirement"
                        checked[open_cycle_only];
                }
            }
        }
    }
}

fn state_word(state: StateType) -> &'static str {
    match state {
        StateType::Idea => "Idea",
        StateType::Proposal => "Proposal",
        StateType::Backlog => "Backlog",
        StateType::Unstarted => "Not started",
        StateType::Started => "Started",
        StateType::Completed => "Completed",
        StateType::Canceled => "Canceled",
    }
}

const STATES: [StateType; 7] = [
    StateType::Idea,
    StateType::Proposal,
    StateType::Backlog,
    StateType::Unstarted,
    StateType::Started,
    StateType::Completed,
    StateType::Canceled,
];

fn columns_body(shell: &Shell, columns: &[Column], counts: &IssueCounts) -> Markup {
    html! {
        (head(&shell.project.key, "Columns", "The board from left to right. Drag to reorder.", html! {}))
        ul.window-rows.rows-columns data-reorder {
            @for (n, column) in columns.iter().enumerate() {
                @let count = counts.columns.get(&column.id).copied().unwrap_or(0);
                li draggable="true" data-id=(column.id) {
                    span.window-grip aria-hidden="true" title="Drag to reorder" { (shell::icon(ICON_GRIP)) }
                    span.window-dot data-state=(column.state_type.as_str()) aria-hidden="true" {}
                    span.row-name { (column.name) }
                    span.meta.wide-only { (state_word(column.state_type)) }
                    span.meta { (issues(count, "empty")) }
                    (row_menu(
                        &format!("column-{}", column.id),
                        &format!("/columns/{}", column.id),
                        &column.name,
                        None,
                        count > 0,
                        "It is empty, archived cards included.",
                        html! {
                            @if n > 0 {
                                button type="button" role="menuitem" data-action="move-column" data-step="-1" {
                                    (shell::icon(ICON_UP)) "Move left"
                                }
                            }
                            @if n + 1 < columns.len() {
                                button type="button" role="menuitem" data-action="move-column" data-step="1" {
                                    (shell::icon(ICON_DOWN)) "Move right"
                                }
                            }
                        },
                    ))
                }
            }
        }
        form data-form="new-column" {
            div.add-row {
                label.sr-only for="column-name" { "Name of the new column" }
                input.input #column-name name="name" required maxlength="100" placeholder="New column" autocomplete="off";
                label.sr-only for="column-state" { "What the column means" }
                select.select #column-state name="state_type" {
                    @for state in STATES {
                        option value=(state.as_str()) selected[state == StateType::Started] { (state_word(state)) }
                    }
                }
                (add_button())
            }
            p.field-msg role="alert" {}
        }
        p.meta { "A column with cards in it, archived ones too, cannot be deleted. Move them first." }
    }
}

fn add_button() -> Markup {
    html! {
        button.btn data-variant="outline" type="submit" { (shell::icon(listing::ICON_PLUS)) "Add" }
    }
}

fn types_body(shell: &Shell, types: &[IssueType], counts: &IssueCounts) -> Markup {
    html! {
        (head(&shell.project.key, "Card types", "Every card has one, such as Task or Bug.", html! {}))
        @if types.is_empty() {
            (quiet(ICON_TYPE, "No card types yet", "Cards need one, such as Task or Bug. Add the first one below.", html! {}))
        } @else {
            ul.window-rows.rows-types {
                @for kind in types {
                    @let count = counts.types.get(&kind.id).copied().unwrap_or(0);
                    li {
                        span.row-name { (kind.name) }
                        span.meta { (issues(count, "not used")) }
                        (row_menu(
                            &format!("type-{}", kind.id),
                            &format!("/issue-types/{}", kind.id),
                            &kind.name,
                            None,
                            count > 0,
                            "No card uses it.",
                            html! {},
                        ))
                    }
                }
            }
        }
        form data-form="new-type" {
            div.add-row {
                label.sr-only for="type-name" { "Name of the new type" }
                input.input #type-name name="name" required maxlength="100"
                    placeholder="New type, such as Task" autocomplete="off";
                (add_button())
            }
            p.field-msg role="alert" {}
        }
    }
}

fn labels_body(shell: &Shell, labels: &[Label], counts: &IssueCounts) -> Markup {
    html! {
        (head(&shell.project.key, "Labels", "Any number of them on a card, to find and filter by.", html! {}))
        @if labels.is_empty() {
            (quiet(ICON_TAG, "No labels yet", "Add the first one below.", html! {}))
        } @else {
            ul.window-rows.rows-labels {
                @for label in labels {
                    @let count = counts.labels.get(&label.id).copied().unwrap_or(0);
                    li {
                        span.dot data-color=(label.color) aria-hidden="true" {}
                        span.row-name { (label.name) }
                        span.meta { (issues(count, "not used")) }
                        (row_menu(
                            &format!("label-{}", label.id),
                            &format!("/labels/{}", label.id),
                            &label.name,
                            Some(&label.color),
                            false,
                            &match count {
                                0 => "No card has it.".to_string(),
                                n => format!("It is taken off {}.", issues(n, "")),
                            },
                            html! {},
                        ))
                    }
                }
            }
        }
        form data-form="new-label" {
            div.add-row {
                label.swatch title="Colour" {
                    span.sr-only { "Colour of the new label" }
                    input #label-color name="color" type="color" value="#808080";
                }
                label.sr-only for="label-name" { "Name of the new label" }
                input.input #label-name name="name" required maxlength="100"
                    placeholder="New label, such as bug" autocomplete="off";
                (add_button())
            }
            p.field-msg role="alert" {}
        }
    }
}

fn notes_body(shell: &Shell, notes: &NotesInfo, documents: &[(i64, &str)]) -> Markup {
    let key = &shell.project.key;
    let pinned = notes.pinned.as_ref();
    html! {
        (head(key, "Coordinator notes", "One document, given to every agent that works in this project.", html! {}))
        @if let Some(pinned) = pinned {
            div.window-pinned {
                (listing::tile(0, listing::ICON_DOC))
                div {
                    strong { (pinned.title) }
                    span.meta { (pinned.chars) " characters · changed " (when_tag(pinned.updated)) }
                }
                a.btn data-variant="ghost" data-size="sm" href={ "/p/" (key) "/documents/" (pinned.document_id) } { "Open" }
                form data-form="unpin-notes" {
                    button.btn data-variant="outline" data-size="sm" type="submit" { "Unpin" }
                    p.field-msg role="alert" {}
                }
            }
        }
        @if documents.is_empty() {
            (quiet(ICON_PIN, "No documents yet", "Write a document first, then pin it here.", html! {
                a.btn data-variant="outline" data-size="sm" href={ "/p/" (key) "/documents" } { "Open Documents" }
            }))
        } @else {
            form.window-form #window-form data-form="pin-notes" data-keep {
                div.field {
                    label.label for="notes-document" {
                        @if pinned.is_some() { "Pin another document" } @else { "Document to pin" }
                    }
                    select.select #notes-document name="document" required {
                        @if pinned.is_none() { option value="" selected { "Choose a document" } }
                        @for (id, title) in documents {
                            option value=(id) selected[pinned.is_some_and(|p| p.document_id == *id)] { (title) }
                        }
                    }
                }
            }
        }
    }
}

fn repository(shell: &Shell) -> Markup {
    let project = &shell.project;
    let field = |id: &str,
                 name: &str,
                 label: &str,
                 value: Option<&str>,
                 max: usize,
                 example: &str,
                 hint: &str| {
        html! {
            div.field {
                label.label for=(id) { (label) }
                input.input #(id) name=(name) maxlength=(max) autocomplete="off" spellcheck="false"
                    value=(value.unwrap_or("")) placeholder=(example) aria-describedby={ (id) "-hint" };
                p.hint id={ (id) "-hint" } { (hint) }
            }
        }
    };
    html! {
        (head(&project.key, "Repository", "Where runs take their working copies from.", html! {}))
        form.window-form #window-form data-form="repo-settings" data-keep {
            (field("repo-path", "repo_path", "Folder on this server", project.repo_path.as_deref(), MAX_REPO_PATH_CHARS,
                "The folder of an existing git repository",
                "Each run gets its own git worktree of it. Empty gives each run an empty folder instead."))
            (field("base-branch", "base_branch", "Base branch", project.base_branch.as_deref(), MAX_BRANCH_CHARS,
                "main", "Empty uses the repository's default branch."))
            (field("repo-url", "repo_url", "Clone address", project.repo_url.as_deref(), MAX_REPO_URL_CHARS,
                "git@example.com:team/project.git",
                "For workers on other machines. No password or token in it."))
        }
    }
}

fn integration(shell: &Shell, settings: &Integration) -> Markup {
    let switch = |path: &str, name: &str, title: &str, about: &str, on: bool| {
        html! {
            label {
                span {
                    strong { (title) }
                    span.meta { (about) }
                }
                input.input type="checkbox" role="switch" name=(name) data-setting=(path) checked[on];
            }
        }
    };
    html! {
        (head(&shell.project.key, "Integration", "How finished work gets into the base branch.", html! {}))
        @if let Some(warning) = &settings.checked_out {
            div.alert.flash role="status" { section { (warning) } }
        }
        div.window-switches {
            (switch("/integration", "allowed", "Allow integration",
                "A person or a coordinator can join a finished change into the base branch. It never happens by itself.",
                settings.allowed))
            div {
                (switch("/review-requirement", "required", "Review first",
                    "Only a change whose newest revision is approved.", settings.review))
                (switch("/agent-approvals", "counts", "Agents' approvals count",
                    "Off: an agent's approval is shown, but only a person's counts.", settings.agent_approvals))
                (switch("/validation-requirement", "required", "Validation first",
                    "Only a change whose required tests have passed.", settings.validation))
            }
        }
        p.meta { "Each switch saves at once. The owner can override a requirement for one revision, with a reason." }
    }
}

fn approver_form(shell: &Shell, data: &Approvers, allowed: bool, body: Markup) -> Markup {
    html! {
        form method="post" action={ "/p/" (shell.project.key) "/settings/approvers" } data-busy="Saving\u{2026}" {
            input type="hidden" name="request_id" value={ (data.request_id) (if allowed { "a" } else { "r" }) };
            input type="hidden" name="allowed" value=(allowed);
            (body)
        }
    }
}

fn initial(name: &str) -> String {
    name.chars().take(1).flat_map(char::to_uppercase).collect()
}

fn approvers(shell: &Shell, data: &Approvers) -> Markup {
    let person = |name: &str, role: &str, end: Markup| {
        html! {
            li {
                span.window-avatar aria-hidden="true" { (initial(name)) }
                div { span.row-name { (name) } span.meta { (role) } }
                (end)
            }
        }
    };
    let remove = |approver: &Approver| {
        html! {
            @if shell.owner {
                (approver_form(shell, data, false, html! {
                    input type="hidden" name="user_id" value=(approver.user_id);
                    button.btn type="submit" data-variant="ghost" data-size="sm"
                        aria-label={ "Remove approver " (approver.name) } { "Remove" }
                }))
            }
        }
    };
    html! {
        (head(&shell.project.key, "Approvers", "Who may approve, drop and confirm initiatives.", html! {}))
        ul.window-rows.rows-people {
            @for owner in &data.owners {
                (person(&owner.name, "Owner", html! { span.meta { "always" } }))
            }
            @for approver in &data.approvers {
                (person(&approver.name, "Member", remove(approver)))
            }
        }
        @if shell.owner {
            @if data.others.is_empty() {
                p.meta { "There is no other member to add." }
            } @else {
                (approver_form(shell, data, true, html! {
                    div.add-row {
                        label.sr-only for="approver" { "Person" }
                        select.select #approver name="user_id" required {
                            option value="" { "Choose a person" }
                            @for person in &data.others { option value=(person.id) { (person.name) } }
                        }
                        (add_button())
                    }
                }))
            }
        }
    }
}
