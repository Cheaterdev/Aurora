//! The window of an agent team: everything its registry entry holds, in
//! sections. The fields of the first six belong to one form that
//! `assets/app.js` saves through the API; the queue, the keys and the message
//! templates have forms of their own, so they stay outside it.
//!
//! It is drawn for the one team the address names, so its ids are unique.

use aurora_store::agents::Agent;
use aurora_store::prompt::{TemplateSource, VariableInfo};
use aurora_store::team_areas::HistoryLine;
use aurora_store::teams::Duty;
use maud::{Markup, html};

use super::data::{AgentData, PromptData};
use super::forms::flash;
use super::team_areas::{self, Projects};
use super::teams::{
    CHATS, ENGINE, HISTORY, INSTRUCTIONS, KEYS, OVERVIEW, PROJECTS, PageData, QUEUE, RIGHTS,
    SESSION, window_id,
};
use super::teams_view;
use super::view::{cost_text, run_variant};
use super::window::{self, Entry, Section, Window};
use super::{claude_form, listing, settings_parts};
use aurora_store::teams::Team;

const FORM: &str = "agent-team-form";
const TEMPLATES: &str = "team-templates";

/// What the window shows besides the agent.
pub(super) struct Shown<'a> {
    pub page: &'a PageData,
    pub team: &'a Team,
    pub projects: &'a Projects,
    pub history: &'a [HistoryLine],
    pub data: &'a AgentData,
    pub duty: Duty,
    pub hue: usize,
    /// How it is doing, in words.
    pub state: String,
    pub section: &'a str,
    pub notice: Option<&'a str>,
    pub error: Option<&'a str>,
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

/// `Sort` of the overview: the duty of the team and the role of its agent.
fn sort_of(agent: &Agent, duty: Duty) -> &'static str {
    match (agent.role.as_str(), duty) {
        ("coordinator", _) => "coordinator",
        (_, Duty::Role) => "role",
        _ => "owner",
    }
}

fn sort_words(sort: &str) -> &'static str {
    match sort {
        "coordinator" => {
            "Coordinator: a role team that starts with notes, handoffs and board state"
        }
        "role" => "Role team: acts on anyone's work",
        _ => "Owner team: holds an area",
    }
}

fn switch(name: &str, checked: bool, words: &str) -> Markup {
    html! {
        label.window-check {
            input.input type="checkbox" role="switch" name=(name) checked[checked];
            (words)
        }
    }
}

fn overview(shown: &Shown<'_>) -> Markup {
    let agent = &shown.data.agent;
    let sort = sort_of(agent, shown.duty);
    html! {
        div.field {
            label.label for="a-name" { "Name" }
            input.input #a-name type="text" value=(agent.name) readonly;
            p.hint { "Mentioned as @" (agent.name) ". An agent team keeps its name." }
        }
        div.field {
            label.label for="a-description" { "What it owns or does" }
            textarea.textarea #a-description name="description" rows="2" maxlength="1000" {
                (agent.description)
            }
            p.hint { "Shown in the list of teams and told to other teams." }
        }
        div.field {
            label.label for="a-sort" { "Sort" }
            select.select #a-sort name="sort" aria-describedby="a-sort-hint" {
                @for value in ["owner", "role", "coordinator"] {
                    option value=(value) selected[value == sort] { (sort_words(value)) }
                }
            }
            p.hint #a-sort-hint { "Grants nothing; it decides what the first message holds." }
        }
        div.window-switches {
            label {
                span {
                    strong { "Takes work" }
                    span.meta { "Off: nothing new starts, and mentions leave it out." }
                }
                input.input type="checkbox" role="switch" name="enabled" checked[agent.enabled];
            }
        }
        section.window-block {
            h3 { "When it starts" }
            p.meta { "A run can always be started by hand or by a schedule." }
            (switch("on_assign", agent.on_assign, "When a card is assigned to it"))
            (switch("on_mention", agent.on_mention, "When it is mentioned in a comment"))
        }
        div.window-pinned {
            div {
                strong { "Delete this team" }
                span.meta { "Its user and keys stay; the registry entry goes." }
            }
            button.btn data-variant="destructive" data-size="sm" type="button" data-action="delete-agent" {
                "Delete"
            }
        }
    }
}

fn source_label(source: TemplateSource) -> &'static str {
    match source {
        TemplateSource::Builtin => "the built-in default",
        TemplateSource::Agent => "the instructions of this agent",
        TemplateSource::Project => "an override for the project",
        TemplateSource::ProjectType => "an override for the project and card type",
        TemplateSource::Inline => "the text you typed",
    }
}

/// What a click on a variable inserts: the variable, or for a list a loop.
fn variable_snippet(variable: &VariableInfo) -> String {
    match (variable.kind, variable.item) {
        ("list", Some("text")) => {
            format!("{{{{#each {}}}}}{{{{this}}}} {{{{/each}}}}", variable.name)
        }
        ("list", _) => format!("{{{{#each {}}}}}\n\n{{{{/each}}}}", variable.name),
        _ => format!("{{{{{}}}}}", variable.name),
    }
}

/// The variables of a message; a click inserts one into the text field used
/// last.
fn variables(prompt: &PromptData) -> Markup {
    html! {
        details {
            summary { "Variables" }
            p.hint {
                "Click a variable to insert it at the cursor of the text field you used last. "
                "Write {{#if name}}...{{else}}...{{/if}} for a condition and "
                "{{#each list}}...{{/each}} for a list; a value is never read as template text."
            }
            ul.var-list {
                @for variable in &prompt.variables {
                    li {
                        button.var type="button" data-action="insert-variable"
                            data-text=(variable_snippet(variable)) title=(variable.description) {
                            code { (variable.name) }
                        }
                        " "
                        span.meta { (variable.kind) ": " (variable.description) }
                        @if variable.kind != "list" {
                            " "
                            button.var type="button" data-action="insert-variable"
                                data-text=(format!("{{{{#if {}}}}}\n\n{{{{/if}}}}", variable.name)) {
                                "if"
                            }
                        }
                        @for field in &variable.fields {
                            " "
                            button.var type="button" data-action="insert-variable"
                                data-text=(format!("{{{{this.{}}}}}", field.name))
                                title=(field.description) {
                                code { "this." (field.name) }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn instructions(data: &AgentData) -> Markup {
    let text = data
        .agent
        .private
        .as_ref()
        .map_or("", |p| p.instructions.as_str());
    html! {
        div.field {
            label.label for="a-instructions" { "Instructions" }
            textarea.textarea #a-instructions name="instructions" rows="8" maxlength="20000"
                data-prompt-field {
                "\n" (text)
            }
            p.hint { "Empty uses the built-in first message." }
        }
        (claude_form::instructions_warning(&data.agent, TEMPLATES))
        @if let Some(prompt) = &data.prompt {
            section.window-block #prompt {
                h3 { "First message templates" }
                p.meta {
                    "The first message of a run is written from "
                    strong { (source_label(prompt.default_source)) }
                    " unless an override below applies."
                }
                @if prompt.templates.is_empty() {
                    p.meta { "No overrides." }
                } @else {
                    ul.window-rows.rows-team {
                        @for template in &prompt.templates {
                            li {
                                (listing::tile(4, listing::ICON_DOC))
                                div {
                                    span.row-name {
                                        (template.project)
                                        @if let Some(name) = &template.issue_type {
                                            ", " (name)
                                        } @else {
                                            ", any card type"
                                        }
                                    }
                                    span.meta { (template.body.chars().count()) " characters" }
                                }
                                div.window-buttons {
                                    button.btn data-variant="ghost" data-size="sm" type="button"
                                        data-action="edit-template" data-project=(template.project)
                                        data-type-id=(template.issue_type_id.map(|id| id.to_string()).unwrap_or_default())
                                        data-body=(template.body) { "Edit" }
                                    button.btn data-variant="ghost" data-size="sm" type="button"
                                        data-action="delete-template" data-template-id=(template.id) {
                                        "Delete"
                                    }
                                }
                            }
                        }
                    }
                }
                div.window-buttons {
                    button.btn data-variant="outline" data-size="sm" type="button" data-action="add-template" {
                        "Add a template"
                    }
                    button.btn data-variant="outline" data-size="sm" type="button"
                        data-action="open-dialog" data-dialog=(TEMPLATES) aria-controls=(TEMPLATES) {
                        "Preview the message"
                    }
                }
                (variables(prompt))
            }
        }
    }
}

fn templates_dialog(data: &AgentData, prompt: &PromptData) -> Markup {
    let projects = &data.projects;
    listing::dialog(
        TEMPLATES,
        false,
        html! {
            div {
                (listing::dialog_parts(TEMPLATES, "First message templates",
                    "The most specific text wins: a project and card type, then the project, then the team's instructions, then the built-in default.",
                    html! {
                    section {
                        form.prompt-form data-form="save-template" {
                            div.field {
                                label.label for="t-project" { "Project" }
                                select.select #t-project name="project" required {
                                    @for project in projects {
                                        option value=(project.key) { (project.key) " \u{2013} " (project.name) }
                                    }
                                }
                            }
                            div.field {
                                label.label for="t-type" { "Card type" }
                                select.select #t-type name="issue_type_id" {
                                    option value="" { "Any card type" }
                                    @for (key, types) in &prompt.issue_types {
                                        @for kind in types {
                                            option value=(kind.id) data-project=(key) { (key) ": " (kind.name) }
                                        }
                                    }
                                }
                            }
                            div.field {
                                label.label for="t-body" { "Override text" }
                                textarea.textarea #t-body name="body" rows="10" maxlength="20000" required
                                    spellcheck="false" data-prompt-field { "\n" }
                            }
                            div.window-buttons {
                                button.btn data-variant="primary" type="submit" { "Save override" }
                                button.btn data-variant="outline" type="button" data-action="preview-prompt" data-source="#t-body" {
                                    "Preview this text"
                                }
                                button.btn data-variant="outline" type="button" data-action="clear-template-form" { "Clear" }
                            }
                            p.field-msg role="alert" {}
                        }
                        h3 { "Preview" }
                        p.hint {
                            "Shows the exact message a run would start with, for one card. Nothing is "
                            "started or saved. The working copy and the run id are empty in a preview."
                        }
                        div.prompt-preview {
                            div.field {
                                label.label for="pv-project" { "Project" }
                                select.select #pv-project {
                                    @for project in projects {
                                        option value=(project.key) { (project.key) }
                                    }
                                }
                            }
                            div.field {
                                label.label for="pv-number" { "Card number" }
                                input.input #pv-number type="number" min="1" value="1" inputmode="numeric";
                            }
                            div.field {
                                label.label for="pv-trigger" { "Started because" }
                                select.select #pv-trigger {
                                    option value="manual" { "a person started it" }
                                    option value="assigned" { "the card was assigned" }
                                    option value="mentioned" { "the agent was mentioned" }
                                    option value="schedule" { "a schedule" }
                                }
                            }
                            div.window-buttons {
                                button.btn data-variant="outline" type="button" data-action="preview-prompt" data-source="stored" {
                                    "Preview as saved"
                                }
                                button.btn data-variant="outline" type="button" data-action="preview-prompt" data-source="#a-instructions" {
                                    "Preview the Instructions text"
                                }
                            }
                            p.field-msg #pv-msg role="alert" {}
                            p.meta #pv-meta {}
                            pre.prompt-text #pv-text hidden {}
                        }
                        (variables(prompt))
                    }
                }))
            }
        },
    )
}

fn chat_rules(data: &AgentData) -> Markup {
    html! {
        form.surface-list data-form="chat-rules" data-agent=(data.agent.id) {
            div.field {
                label.label for="a-chat-rules" { "Chat rules" }
                textarea.textarea #a-chat-rules name="rules" rows="8" maxlength="4000" {
                    (data.chat_rules)
                }
                p.hint { "Added to the first message of every chat with this team." }
            }
            p.field-msg role="alert" {}
            button.btn type="submit" data-variant="primary" data-size="sm" { "Save chat rules" }
        }
    }
}

fn rights(agent: &Agent) -> Markup {
    html! {
        section.window-block {
            h3 { "Projects" }
            p.meta { "A project not added under Projects is closed to the team." }
            @if agent.projects.is_empty() {
                p.meta { "None." }
            } @else {
                div.window-badges {
                    @for key in &agent.projects { span.badge.mono data-variant="outline" { (key) } }
                }
            }
        }
        section.window-block {
            h3 { "In the tracker" }
            p.meta { "What the team's own key may manage in its projects." }
            (switch("creates_tasks", agent.creates_tasks, "Create and propose tasks, and add subtasks from a card's chat"))
            (switch("manage_contexts", agent.manage_contexts, "Change its own instructions and folders (a person approves instructions)"))
            (switch("manage_automations", agent.manage_automations, "Manage automations"))
            (switch("manage_workflows", agent.manage_workflows, "Manage workflows"))
        }
        section.window-block {
            h3 { "On the machine" }
            (claude_form::rights(agent))
        }
    }
}

fn engine(agent: &Agent) -> Markup {
    let private = agent.private.as_ref();
    let claude = private.is_some_and(|p| crate::runner::is_claude(&p.command));
    let args = private.map(|p| p.args.join("\n")).unwrap_or_default();
    html! {
        div.field {
            label.label for="a-command" { "Command" }
            input.input.mono #a-command name="command" required maxlength="500" autocomplete="off"
                value=(private.map_or("claude", |p| p.command.as_str()));
        }
        div.field {
            label.label for="a-model" { "Model" }
            input.input.mono #a-model name="model" maxlength="200" autocomplete="off"
                value=[private.and_then(|p| p.model.as_deref())];
            p.hint { "Optional." }
        }
        div.field {
            label.label for="a-placement" { "Runs on" }
            select.select #a-placement name="placement" {
                option value="server" selected[agent.placement != "worker"] { "This server" }
                option value="worker" selected[agent.placement == "worker"] { "A worker that has the tool" }
            }
        }
        div.field {
            label.label for="a-tool" { "Tool a worker must have" }
            input.input.mono #a-tool name="tool" maxlength="100" autocomplete="off"
                value=[agent.tool.as_deref()];
            p.hint { "Needed when it runs on a worker." }
        }
        div.field {
            label.label for="a-work-dir" { "Working folder" }
            input.input.mono #a-work-dir name="work_dir" maxlength="1000" autocomplete="off"
                value=[private.and_then(|p| p.work_dir.as_deref())];
            p.hint { "Optional, an absolute path." }
        }
        div.field data-plain hidden[claude] {
            label.label for="a-args" { "Arguments, one per line" }
            textarea.textarea.mono #a-args name="args" rows="3" spellcheck="false" { "\n" (args) }
        }
        section.window-block {
            h3 { "Limits" }
            div.field {
                label.label for="a-max" { "Runs at once (1-16)" }
                input.input #a-max name="max_concurrent" type="number" min="1" max="16"
                    value=(agent.max_concurrent);
                p.hint {
                    "Runs on different cards work side by side. Each gets its own working copy, \
                     unless a working folder is set above, which they share. A build folder per \
                     project is kept on disk for each run at once, also after lowering this number."
                }
            }
            div.field {
                label.label for="a-timeout" { "Timeout in seconds (60-86400)" }
                input.input #a-timeout name="timeout_seconds" type="number" min="60" max="86400"
                    value=(agent.timeout_seconds);
            }
            div.field {
                label.label for="a-max-run" { "Stop a run after, in seconds" }
                input.input #a-max-run name="max_run_seconds" type="number" min="1" max="86400"
                    value=[agent.max_run_seconds];
                p.hint { "Optional." }
            }
            div.field {
                label.label for="a-max-cost" { "Stop a run above, in US dollars" }
                input.input #a-max-cost name="max_cost_usd" type="number" min="0.000001" step="any"
                    value=[agent.max_cost_micros.map(|m| format!("{}", m as f64 / 1e6))];
                p.hint {
                    "Optional. A cost limit needs an agent that reports its running cost; "
                    "otherwise only the time limits act."
                }
            }
            (switch("auto_restart", agent.auto_restart, "Restart a run when the provider's usage limit resets"))
        }
        (claude_form::more(agent))
    }
}

/// Running against the limits, and the runs waiting for a slot, oldest first.
/// It shows the state when the page was loaded.
fn queue(data: &AgentData) -> Markup {
    let agent = &data.agent;
    html! {
        p.queue-summary {
            (data.queue.running) " running of " (agent.max_concurrent)
            " allowed for this agent"
            @if let Some(limit) = data.max_runs {
                ", overall limit " (limit) " runs at once"
            }
            "."
        }
        @if data.queue.queued.is_empty() {
            p.meta { "No run is waiting." }
        } @else {
            ol.window-rows.rows-team {
                @for entry in &data.queue.queued {
                    li {
                        (listing::tile(6, listing::ICON_CLOCK))
                        div {
                            span.row-name {
                                a.run-link href={ "/p/" (entry.project) "/runs/" (entry.run_id) } {
                                    "Run " (entry.run_id)
                                }
                                " "
                                a href={ "/p/" (entry.project) "/" (entry.issue.rsplit('-').next().unwrap_or("")) } {
                                    (entry.issue)
                                }
                                " "
                                span.badge data-variant=(run_variant("queued")) data-status="queued" {
                                    "Queued (position " (entry.position) ")"
                                }
                            }
                            span.meta {
                                @if entry.waiting_on == "context" {
                                    (aurora_store::runs::CONTEXT_BUSY)
                                } @else if matches!(
                                    entry.waiting_on,
                                    "area" | "blocked" | "cycle" | "coordinator"
                                ) {
                                    (entry.reason)
                                } @else if entry.waiting_on == "agent" {
                                    "waiting for this agent's limit"
                                } @else {
                                    "waiting for a free slot overall"
                                }
                                " \u{b7} queued " (super::time::when_tag(entry.queued_at))
                            }
                        }
                        @if data.owner {
                            div.window-buttons {
                                @if matches!(entry.waiting_on, "area" | "blocked") {
                                    button.btn data-variant="outline" data-size="sm" type="button"
                                        data-action="override-hold" data-run-id=(entry.run_id) { "Run anyway" }
                                }
                                button.btn data-variant="outline" data-size="sm" type="button"
                                    data-action="cancel-run" data-run-id=(entry.run_id) { "Cancel" }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn run_now(agent: &Agent) -> Markup {
    html! {
        section.window-block.run-now {
            h3 { "Run on a card now" }
            @if !agent.enabled {
                p.hint { "The agent is disabled. Turn on Takes work to start a run." }
            } @else if agent.projects.is_empty() {
                p.hint { "The agent has no allowed project. Allow one to start a run." }
            } @else {
                form.window-form data-form="start-run" {
                    div.field {
                        label.label for="rn-project" { "Project" }
                        select.select #rn-project name="project" {
                            @for key in &agent.projects { option value=(key) { (key) } }
                        }
                    }
                    div.field {
                        label.label for="rn-number" { "Card number" }
                        input.input #rn-number name="number" type="number" min="1"
                            inputmode="numeric" required;
                    }
                    div.field {
                        label.label for="rn-message" { "First message (optional)" }
                        textarea.textarea.mono #rn-message name="message" rows="8" {}
                        p.hint {
                            "Preview fills the box with exactly what the agent would get. "
                            "Left empty or unchanged, the stored template is used."
                        }
                    }
                    label.window-check {
                        input.input type="checkbox" role="switch" name="fresh";
                        "Start fresh from the base branch"
                    }
                    p.hint {
                        "Without this, a card whose last run was stopped continues from the "
                        "work that run left."
                    }
                    div.window-buttons {
                        button.btn data-variant="outline" type="button" data-action="preview-run" { "Preview" }
                        button.btn data-variant="primary" type="submit" { "Start run" }
                    }
                    p.field-msg role="alert" {}
                }
            }
        }
    }
}

fn keys(data: &AgentData) -> Markup {
    html! {
        @if data.keys.is_empty() {
            p.meta { "This agent has no keys." }
        } @else {
            ul.window-rows.rows-team {
                @for key in &data.keys {
                    li {
                        (listing::tile(6, listing::ICON_KEY))
                        div {
                            span.row-name { (key.name) }
                            span.meta { code { (key.prefix) "\u{2026}" } }
                        }
                        @if key.revoked.is_some() {
                            span.badge data-variant="destructive" { "revoked" }
                        } @else {
                            button.btn data-variant="outline" data-size="sm" type="button"
                                data-action="revoke-key" data-key-id=(key.id) { "Revoke" }
                        }
                    }
                }
            }
        }
        div #key-box.key-box hidden role="status" {
            p { strong { "Copy this key now. It is shown once and cannot be shown again." } }
            p { code #key-value {} }
            p.hint { "Add it to Claude Code with:" }
            p { code #key-command {} }
            button.btn data-variant="outline" type="button" data-action="copy-key" { "Copy key" }
        }
        div {
            button.btn data-variant="outline" data-size="sm" type="button" data-action="new-key"
                data-user-id=(data.agent.user_id) { "Create a new key" }
        }
    }
}

/// What a person who is not the owner is shown of the overview.
fn facts(shown: &Shown<'_>) -> Markup {
    let agent = &shown.data.agent;
    html! {
        dl.window-facts {
            div { dt { "Name" } dd { (agent.name) } }
            div { dt { "Description" } dd { (agent.description) } }
            div { dt { "Sort" } dd { (sort_words(sort_of(agent, shown.duty))) } }
            div { dt { "Takes work" } dd { (if agent.enabled { "Yes" } else { "No" }) } }
            div {
                dt { "Runs when" }
                dd {
                    @match (agent.on_assign, agent.on_mention) {
                        (true, true) => { "assigned or mentioned" }
                        (true, false) => { "assigned" }
                        (false, true) => { "mentioned" }
                        (false, false) => { "only by hand or a schedule" }
                    }
                }
            }
            div { dt { "Max concurrent runs" } dd { (agent.max_concurrent) } }
            div { dt { "Timeout" } dd { (agent.timeout_seconds) " seconds" } }
            div {
                dt { "Budget per run" }
                dd {
                    @match (agent.max_run_seconds, agent.max_cost_micros) {
                        (None, None) => { "no limit" }
                        (seconds, cost) => {
                            @if let Some(seconds) = seconds { (seconds) " seconds" }
                            @if seconds.is_some() && cost.is_some() { ", " }
                            @if let Some(cost) = cost { (cost_text(cost)) }
                        }
                    }
                }
            }
            div {
                dt { "Allowed projects" }
                dd { @if agent.projects.is_empty() { "none" } @else { (agent.projects.join(", ")) } }
            }
        }
        p.hint { "Only the owner can edit agents." }
    }
}

pub(super) fn window(shown: &Shown<'_>) -> Markup {
    let data = shown.data;
    let agent = &data.agent;
    let id = window_id(agent.user_id);
    let owner = data.owner;
    let open = shown.section;
    let list = if owner {
        html! {
            (window::group("Team", &[
                Entry::new(OVERVIEW, "Overview", listing::ICON_INFO),
                Entry::new(INSTRUCTIONS, "Instructions", listing::ICON_DOC),
                Entry::new(CHATS, "Chats", listing::ICON_BOT),
                Entry::new(HISTORY, "History", listing::ICON_LOG),
            ], open))
            (window::group("Work", &[
                Entry::new(PROJECTS, "Projects", listing::ICON_FOLDERS).counting(shown.projects.rows.len()),
                Entry::new(RIGHTS, "Rights", listing::ICON_HAND),
                Entry::new(QUEUE, "Queue and start", listing::ICON_PLAY).counting(data.queue.queued.len()),
            ], open))
            (window::group("Settings", &[
                Entry::new(SESSION, "Base session", listing::ICON_BRAIN),
                Entry::new(ENGINE, "Engine", listing::ICON_WRENCH),
                Entry::new(KEYS, "Keys", listing::ICON_KEY),
            ], open))
        }
    } else {
        window::group(
            "Team",
            &[
                Entry::new(OVERVIEW, "Overview", listing::ICON_INFO),
                Entry::new(QUEUE, "Queue", listing::ICON_PLAY),
                Entry::new(HISTORY, "History", listing::ICON_LOG),
            ],
            open,
        )
    };
    let private = agent.private.as_ref();
    let claude = private.is_some_and(|p| crate::runner::is_claude(&p.command));
    let sort = sort_of(agent, shown.duty);
    let history = section(
        HISTORY,
        "History",
        "The newest first.",
        open,
        teams_view::history(shown.history),
    );
    let sections = html! {
        (flash(shown.notice, shown.error))
        p.field-msg #page-msg role="alert" {}
        @if owner {
            form.team-form id=(FORM) data-form="edit-agent" data-keep data-user-id=(agent.user_id)
                data-sort=(sort) data-enabled=(agent.enabled)
                data-stored=[claude.then_some("true")]
                data-workdir=(claude_form::adds_workdir(agent)) {
                (section(OVERVIEW, "Overview", "Who it is and what it is for.", open, overview(shown)))
                (section(INSTRUCTIONS, "Instructions", "Told to every run of the team, in every project.", open, instructions(data)))
                (section(RIGHTS, "Rights", "What it may do.", open, rights(agent)))
                (section(SESSION, "Base session", "What a card's runs start from.", open,
                    claude_form::session(agent, data.default_context.as_deref())))
                (section(ENGINE, "Engine", "Which program does the work.", open, engine(agent)))
            }
            (team_areas::sections(shown.page, shown.team, shown.projects, open, None))
            (section(QUEUE, "Queue and start", "What runs and waits now.", open, html! {
                (queue(data))
                (run_now(agent))
            }))
            (section(KEYS, "Keys", "For a program that acts as this team from outside.", open, keys(data)))
            (section(CHATS, "Chats", "What the team is told when a person chats with it on a card.", open,
                chat_rules(data)))
        } @else {
            (section(OVERVIEW, "Overview", "Who it is and what it is for.", open, facts(shown)))
            (section(QUEUE, "Queue", "What runs and waits now.", open, queue(data)))
        }
        (history)
    };
    html! {
        div data-agent-id=(agent.id) {
            (window::window(&Window {
                id: &id,
                label: &format!("Team {}", agent.name),
                size: None,
                open: false,
                about: window::about(
                    listing::tile(shown.hue, listing::ICON_BOT),
                    &agent.name,
                    html! { "Agent team \u{b7} " (shown.state) },
                ),
                list,
                sections,
                form: owner.then_some(FORM),
            }))
            @if let Some(prompt) = &data.prompt { (templates_dialog(data, prompt)) }
            (team_areas::dialogs(shown.page, shown.team, shown.projects))
        }
    }
}

/// The card of the agent teams when there is none.
pub(super) fn none_yet() -> Markup {
    settings_parts::quiet(
        listing::ICON_BOT,
        html! {
            strong { "No agent team yet" }
            "A team is who you give a card to: an agent with its rules, or people."
        },
        html! {},
    )
}
