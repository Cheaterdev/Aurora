//! Markup of the workflow pages (see `workflow_editor.rs`). Every value is
//! escaped by maud.
//!
//! The editor is the drawing first: a step or link picked on it opens its
//! fields in a panel beside it, the workflow's own fields are in a window, and
//! the whole definition as text in a dialog. All of them are one form, so a
//! change of any field is checked as before.

use aurora_store::automations::TRIGGERS;
use aurora_store::initiatives::COMPLETED_KIND;
use aurora_store::workflows::{DEFAULT_SETTLE_SECONDS, Problem, RIGHTS, Workflow};
use maud::{Markup, html};
use serde_json::Value;

use super::automations_view::firing_table;
use super::encode_component;
use super::forms::{flash, label_text};
use super::listing;
use super::project_settings_view::ICON_SLIDERS;
use super::shell;
use super::time::{utc_iso, utc_text};
use super::view::{Frame, layout};
use super::window::{self, Entry, Window};
use super::workflow_canvas::{
    action_icon, action_words, canvas, capital, condition_of, is_block, items, role_hue, role_icon,
    text, thumbnail, trigger_words,
};
use super::workflow_condition as cond;
use super::workflow_editor::{
    EditorData, ListData, NEEDS_AGENT, NEEDS_CONTENT, NEEDS_NAME, NEEDS_WEBHOOK, Shell,
};
use super::workflow_fields::{
    Field, Group, Kind, hint, link_group, node_group, path_of, shown, workflow_group,
};
use super::workflow_import_view::{how_button, how_dialog, new_dialog, tiles};
use super::workflow_ops::BLOCK_KINDS;

pub(super) const ICON_BACK: &str = "M15 18l-6-6 6-6";
const ICON_UNDO: &str = "M9 14 4 9l5-5 M4 9h10.5a5.5 5.5 0 0 1 0 11H11";
const ICON_REDO: &str = "m15 14 5-5-5-5 M20 9H9.5a5.5 5.5 0 0 0 0 11H13";
const ICON_ZOOM_IN: &str = "M11 4a7 7 0 1 0 0 14 7 7 0 1 0 0-14z M20 20l-3.5-3.5 M8 11h6 M11 8v6";
const ICON_ZOOM_OUT: &str = "M11 4a7 7 0 1 0 0 14 7 7 0 1 0 0-14z M20 20l-3.5-3.5 M8 11h6";
const ICON_FIT: &str = "M4 9V4h5 M20 9V4h-5 M4 15v5h5 M20 15v5h-5";
const ICON_TIDY: &str = "M3 3h7v5H3z M14 3h7v5h-7z M8.5 16h7v5h-7z M6.5 8v3h11V8 M12 11v5";
const ICON_GEAR: &str = "M12 9a3 3 0 1 0 0 6 3 3 0 1 0 0-6z M12 2v3 M12 19v3 M4.9 4.9l2.1 2.1 M17 17l2.1 2.1 M2 12h3 M19 12h3 M4.9 19.1 7 17 M17 7l2.1-2.1";
const ICON_CODE: &str = "M8 7l-5 5 5 5 M16 7l5 5-5 5";
const ICON_CHECK: &str = "M4 12l5 5L20 6";
pub(super) const ICON_ARROW: &str = "M5 12h14 M13 6l6 6-6 6";

fn address(workflow: &Workflow) -> String {
    format!(
        "/p/{}/workflows/{}",
        workflow.project,
        encode_component(&workflow.definition.name)
    )
}

/// The one switch that turns a workflow on or off.
fn switch(shell: &Shell, workflow: &Workflow, from_list: bool) -> Markup {
    let name = &workflow.definition.name;
    html! {
        form.switch-form method="post" action={ (address(workflow)) "/toggle" } data-busy {
            input type="hidden" name="request_id" value=(shell.request_id);
            input type="hidden" name="enabled" value=(if workflow.enabled { "no" } else { "yes" });
            @if from_list { input type="hidden" name="from_list" value="true"; }
            button.switch type="submit" role="switch"
                aria-checked=(if workflow.enabled { "true" } else { "false" })
                aria-label={ "Workflow " (name) " is " (if workflow.enabled { "on" } else { "off" }) } {
                span.knob aria-hidden="true" {}
                span.switch-text { (if workflow.enabled { "On" } else { "Off" }) }
            }
        }
    }
}

fn pause_state(workflow: &Workflow) -> Markup {
    html! {
        @if !workflow.off_reason.is_empty() {
            p.wf-paused role="status" { (workflow.off_reason) }
        }
        @if let Some(pause) = &workflow.paused {
            p.wf-paused role="status" {
                strong { "Paused" }
                @if let Some(by) = &pause.by { " by " (by) }
                " since "
                time datetime=(utc_iso(pause.at)) { (utc_text(pause.at)) }
                ": " (pause.reason)
            }
        }
        @let rules = workflow.definition.move_rules();
        @if workflow.enabled && !rules.is_empty() {
            p.wf-paused role="note" {
                "Refuses moves: "
                @for (i, (key, message)) in rules.iter().enumerate() {
                    @if i > 0 { "; " }
                    strong { (key) } " (" (message) ")"
                }
                ". Turning it off or deleting it removes these rules; pausing does not. \
                 Only the owner can do either."
            }
        }
    }
}

/// A dropdown with its trigger button. `align` is the side of the button the
/// menu lines up with: "start" for a button at the left edge, else "end".
fn dropdown(
    id: &str,
    button: Markup,
    variant: &str,
    size: Option<&str>,
    align: &str,
    items: Markup,
) -> Markup {
    html! {
        div.dropdown-menu {
            button.btn data-variant=(variant) data-size=[size] type="button" id={ (id) "-trigger" }
                aria-haspopup="menu" aria-controls=(id) aria-expanded="false" { (button) }
            div id={ (id) "-popover" } data-popover aria-hidden="true" data-align=(align) {
                div role="menu" id=(id) aria-labelledby={ (id) "-trigger" } { (items) }
            }
        }
    }
}

fn starts(def: &Value) -> usize {
    items(def, "links")
        .iter()
        .filter(|l| text(l, "from").is_empty() && text(l, "after").is_empty())
        .count()
}

fn blocks(def: &Value) -> usize {
    items(def, "links").iter().filter(|l| is_block(l)).count()
}

fn card(data: &ListData, workflow: &Workflow, problems: usize) -> Markup {
    let def = serde_json::to_value(&workflow.definition).unwrap_or(Value::Null);
    let href = address(workflow);
    html! {
        li.card.wf-card data-on=(workflow.enabled) {
            a.wf-thumb href=(href) tabindex="-1" aria-hidden="true" {
                (thumbnail(&def, &workflow.layout))
            }
            div.wf-card-body {
                header {
                    h2 { a href=(href) { (workflow.definition.name) } }
                    (switch(&data.shell, workflow, true))
                }
                @if !workflow.definition.description.is_empty() {
                    p { (workflow.definition.description) }
                }
            }
            footer.wf-card-foot {
                span { (shell::icon(listing::ICON_ZAP)) (listing::count(starts(&def), "trigger", "triggers")) }
                span { (shell::icon(listing::ICON_BOT)) (listing::count(workflow.definition.nodes.len(), "step", "steps")) }
                @if blocks(&def) > 0 {
                    span { (shell::icon(listing::ICON_WRENCH)) (listing::count(blocks(&def), "action", "actions")) }
                }
                @if workflow.paused.is_some() {
                    span.badge.wf-paused-badge { "Paused" }
                }
                @if problems > 0 {
                    span.badge.wf-bad-badge { (listing::count(problems, "problem", "problems")) }
                }
                span.wf-grow {}
                span.meta {
                    "v" (workflow.version) " \u{b7} "
                    time datetime=(utc_iso(workflow.updated)) { (utc_text(workflow.updated)) }
                }
            }
            (pause_state(workflow))
        }
    }
}

/// What the automation rules of the project did; absent when they never did.
fn rule_log(data: &ListData) -> Markup {
    let key = &data.shell.project.key;
    html! {
        @if !data.rule_log.is_empty() || data.paged {
            details.wf-rule-log #rule-log open[data.paged] {
                summary { "Rule firing log" }
                p.hint { "What the automation rules did, newest first." }
                (firing_table(data.now, &data.rule_log, data.older.map(|before| {
                    format!("/p/{key}/workflows?before={before}#rule-log")
                })))
            }
        }
    }
}

pub fn list(data: &ListData) -> Markup {
    let key = &data.shell.project.key;
    let mut frame = Frame::new("Workflows", "workflows");
    frame.user = Some(&data.shell.user);
    frame.project = Some(&data.shell.project);
    let on = data.workflows.iter().filter(|w| w.enabled).count();
    let summary = (!data.workflows.is_empty()).then(|| {
        html! {
            (listing::count(data.workflows.len(), "workflow", "workflows")) " \u{b7} " (on) " on"
        }
    });
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.wf-list-page {
                (listing::head("Workflows", summary, html! {
                    (how_button())
                    @if !data.workflows.is_empty() {
                        button.btn type="button" data-action="open-dialog" data-dialog="wf-new"
                            aria-controls="wf-new" {
                            (shell::icon(listing::ICON_PLUS)) "New workflow"
                        }
                    }
                }))
                (flash(data.shell.notice, data.shell.error.as_deref()))
                @if data.workflows.is_empty() {
                    div.empty.wf-empty {
                        header {
                            figure { (shell::icon(listing::ICON_FLOW)) }
                            h2 { "No workflows yet" }
                            p {
                                "A workflow acts when something happens to a card: an agent works on \
                                 it, or an action such as a comment or a webhook runs. Pick one to \
                                 start from."
                            }
                        }
                    }
                    (tiles(key))
                    p.hint {
                        "Have a workflow file? "
                        a href={ "/p/" (key) "/workflow-import?file=1" } { "Import it" }
                    }
                } @else {
                    ul.wf-cards {
                        @for (workflow, problems) in data.workflows.iter().zip(&data.problems) {
                            (card(data, workflow, *problems))
                        }
                    }
                    (new_dialog(key))
                }
                (rule_log(data))
                (how_dialog())
            }
        },
    )
}

// ---- the editor ----

/// What the toolbar asks for while the only problems are things not filled in
/// yet, in the order a person meets them.
const TO_DO: [(&str, &str); 4] = [
    (NEEDS_CONTENT, "Add an action or a step"),
    (NEEDS_NAME, "Give it a name before saving"),
    (NEEDS_AGENT, "Choose an agent for each step before saving"),
    (NEEDS_WEBHOOK, "Choose a webhook before saving"),
];

fn to_do(problems: &[Problem]) -> Option<&'static str> {
    let listed = |p: &Problem| TO_DO.iter().any(|(message, _)| p.message == *message);
    if !problems.iter().all(listed) {
        return None;
    }
    TO_DO
        .iter()
        .find(|(message, _)| problems.iter().any(|p| p.message == *message))
        .map(|(_, ask)| *ask)
}

/// Nothing is marked as wrong where something was only not filled in, until a
/// save was asked for.
fn quiet(data: &EditorData) -> bool {
    !data.not_saved && to_do(&data.problems).is_some()
}

/// The problems of the node or link whose fields have the id `group`.
fn problems_of<'a>(data: &'a EditorData, group: &str) -> Vec<&'a Problem> {
    let own = [("wf-node-", "nodes"), ("wf-link-", "links")]
        .iter()
        .find_map(|(prefix, list)| Some(format!("{list}[{}]", group.strip_prefix(prefix)?)));
    if quiet(data) {
        return Vec::new();
    }
    data.problems
        .iter()
        .filter(|p| match &own {
            Some(own) => p.path.starts_with(own),
            None => !p.path.starts_with("nodes[") && !p.path.starts_with("links["),
        })
        .collect()
}

fn field_id(field: &Field) -> String {
    format!("wf-{}", field.name)
}

/// The problems of one field, to mark it with.
fn field_problems<'a>(data: &'a EditorData, field: &Field) -> Vec<&'a Problem> {
    if quiet(data) {
        return Vec::new();
    }
    let path = path_of(&field.name);
    data.problems.iter().filter(|p| p.path == path).collect()
}

fn field_error(data: &EditorData, field: &Field) -> Markup {
    let own = field_problems(data, field);
    html! {
        @if !own.is_empty() {
            p.field-error id={ (field_id(field)) "-error" } {
                @for (n, problem) in own.iter().enumerate() {
                    @if n > 0 { "; " }
                    (problem.message)
                }
            }
        }
    }
}

/// How long the link of a wait field waits while the field is empty.
fn default_wait(data: &EditorData, field: &Field) -> Option<i64> {
    let index = field
        .name
        .strip_prefix("links.")?
        .strip_suffix(".settle_seconds")?
        .parse::<usize>()
        .ok()?;
    let link = items(&data.base, "links").get(index)?;
    Some(if text(link, "after").is_empty() {
        DEFAULT_SETTLE_SECONDS
    } else {
        0
    })
}

/// The control of a field, without its label.
fn input(data: &EditorData, field: &Field) -> Markup {
    let value = shown(&data.base, field);
    let id = field_id(field);
    let name = &field.name;
    let bad = (!field_problems(data, field).is_empty()).then_some("true");
    let described = bad.map(|_| format!("{id}-error"));
    html! {
        @if field.kind == Kind::Flag {
            input type="hidden" name=(name) value="no";
            input.input #(id) type="checkbox" role="switch" name=(name) value="yes" checked[value == "yes"]
                aria-invalid=[bad] aria-describedby=[described];
        } @else if !field.choices.is_empty() && field.kind != Kind::Tests {
            select.select #(id) name=(name) aria-invalid=[bad] aria-describedby=[described] {
                // Nobody is a choice of its own there, and the field cannot be left out.
                @if field.kind != Kind::Assignee {
                    option value="" selected[value.is_empty()] { "(none)" }
                }
                @for (choice, label) in &field.choices {
                    option value=(choice) selected[*choice == value] { (label) }
                }
                // Kept as it is until the person chooses another.
                @if !value.is_empty() && !field.choices.iter().any(|c| c.0 == value) {
                    option value=(value) selected { (value) " (unknown)" }
                }
            }
        // A one-line input would drop the line breaks of a value.
        } @else if matches!(field.kind, Kind::Long | Kind::Json) || value.contains('\n') {
            // The newline first: a browser drops one at the start of a textarea.
            // A link's comment text is posted as a comment, so its mentions count.
            textarea.textarea #(id) name=(name) rows=(if name.ends_with("message") { 8 } else { 3 })
                spellcheck=[(field.kind == Kind::Json).then_some("false")]
                data-mention[name.ends_with(".action.text")] aria-invalid=[bad]
                aria-describedby=[described] { "\n" (value) }
        } @else if field.kind == Kind::Dollars {
            span.wf-money {
                span aria-hidden="true" { "$" }
                input.input #(id) type="text" inputmode="decimal" name=(name) value=(value)
                    placeholder="No limit" aria-invalid=[bad] aria-describedby=[described];
            }
        } @else if field.kind == Kind::Int {
            input.input.wf-num #(id) type="text" inputmode="numeric" name=(name) value=(value)
                placeholder=[default_wait(data, field)] aria-invalid=[bad]
                aria-describedby=[described];
        } @else {
            input.input #(id) type="text" name=(name) value=(value) aria-invalid=[bad]
                aria-describedby=[described];
        }
    }
}

/// Said in place of a list the project has nothing for, with where to add it.
/// The link opens beside the editor, so the draft is not lost.
fn nothing_to_pick(data: &EditorData, field: &Field) -> Option<Markup> {
    if !field.choices.is_empty() || !shown(&data.base, field).is_empty() {
        return None;
    }
    let (what, href, place) = if field.name.ends_with(".action.webhook") {
        let key = &data.shell.project.key;
        (
            "This project has no webhook yet.",
            format!("/p/{key}/settings/webhooks"),
            "Project settings, Webhooks",
        )
    } else if field.name.ends_with(".action.definition")
        || field.name.ends_with(".action.definitions")
    {
        let key = &data.shell.project.key;
        (
            "This project has no test definition yet.",
            format!("/p/{key}/validation"),
            "Validation, Tests",
        )
    } else if field.name.ends_with(".agent") {
        (
            "No agent works on this project yet.",
            "/settings/agents".to_string(),
            "Settings, Agents",
        )
    } else {
        return None;
    };
    Some(html! {
        p.hint data-wf-missing {
            (what) " Add one under "
            a href=(href) target="_blank" rel="noopener" { (place) }
            " (opens in a new tab), then come back here."
        }
    })
}

/// A field as a row: the label beside the control, or above a long one.
fn row(data: &EditorData, field: &Field, unit: Option<&str>) -> Markup {
    let id = field_id(field);
    let long = matches!(field.kind, Kind::Long | Kind::Json);
    html! {
        @if let Some(missing) = nothing_to_pick(data, field) {
            div.wf-field {
                span.label { (field.label) }
                (missing)
                (field_error(data, field))
            }
        } @else if field.kind == Kind::Flag {
            label.label.wf-switch-line { (input(data, field)) (field.label) }
            @if let Some(help) = hint(&field.name) { p.hint { (help) } }
            (field_error(data, field))
        } @else {
            div class=(if long { "wf-field wf-col" } else { "wf-field" }) {
                label.label for=(id) { (field.label) }
                @if let Some(unit) = unit {
                    span.wf-unit { (input(data, field)) span.meta { (unit) } }
                } @else {
                    (input(data, field))
                }
                @if let Some(help) = hint(&field.name) { p.hint { (help) } }
                @match default_wait(data, field) {
                    Some(0) => { p.hint { "Empty: no wait." } }
                    Some(seconds) => { p.hint { "Empty: waits " (seconds) " seconds. 0: no wait." } }
                    None => {}
                }
                (field_error(data, field))
            }
        }
    }
}

fn right_words(right: &str) -> &str {
    match right {
        "read" => "Read",
        "comment" => "Comment",
        "move" => "Move cards",
        "create_cards" => "Create cards",
        "delegate" => "Hand over",
        "triage" => "Triage",
        "removal_review" => "Review removals",
        "manage_contexts" => "Manage contexts",
        "manage_automations" => "Manage automations",
        "manage_workflows" => "Manage workflows",
        "plan_ideas" => "Plan initiatives",
        other => other,
    }
}

/// The rights of a step as a check box each (see `gather_picks`).
fn rights(data: &EditorData, field: &Field) -> Markup {
    let had: Vec<String> = shown(&data.base, field)
        .split(',')
        .map(|w| w.trim().to_string())
        .collect();
    let name = &field.name;
    html! {
        fieldset.wf-rights {
            legend.label { (field.label) }
            input type="hidden" name={ "pick:" (name) } value="1";
            @for right in RIGHTS {
                label.wf-right {
                    input type="checkbox" name={ (name) ":" (right) } value="yes"
                        checked[had.iter().any(|w| w == right)];
                    (right_words(right))
                }
            }
            @let other: Vec<&String> = had.iter().filter(|w| !w.is_empty() && !RIGHTS.contains(&w.as_str())).collect();
            @if !other.is_empty() {
                p.hint { "Also kept: " @for (n, w) in other.iter().enumerate() { @if n > 0 { ", " } code { (w) } } }
            }
        }
    }
}

/// The tests of a requirement as a check box each (see `gather_picks`). A
/// named test the project lacks keeps its box, so that it can be cleared.
fn tests(data: &EditorData, field: &Field) -> Markup {
    let had: Vec<String> = serde_json::from_str(&shown(&data.base, field)).unwrap_or_default();
    let offered: Vec<&str> = field.choices.iter().map(|c| c.0.as_str()).collect();
    if had.is_empty() && offered.is_empty() {
        return row(data, field, None);
    }
    let is = |a: &str, b: &str| a.trim().eq_ignore_ascii_case(b.trim());
    let name = &field.name;
    let bad = (!field_problems(data, field).is_empty()).then_some("true");
    let described = bad.map(|_| format!("{}-error", field_id(field)));
    html! {
        fieldset.wf-rights aria-describedby=[described] {
            legend.label { (field.label) }
            input type="hidden" name={ "pick:" (name) } value="1";
            @for test in &had {
                label.wf-right {
                    input type="checkbox" name={ (name) ":" (test) } value="yes" checked
                        aria-invalid=[bad];
                    (test)
                    @if !offered.iter().any(|o| is(o, test)) { " (unknown)" }
                }
            }
            @for test in offered.iter().filter(|o| !had.iter().any(|h| is(o, h))) {
                label.wf-right {
                    input type="checkbox" name={ (name) ":" (test) } value="yes" aria-invalid=[bad];
                    (test)
                }
            }
            (field_error(data, field))
        }
    }
}

fn panel_problems(data: &EditorData, id: &str) -> Markup {
    let own = problems_of(data, id);
    html! {
        @if !own.is_empty() {
            div.alert.wf-panel-problems data-variant="destructive" role="note" {
                (shell::icon(listing::ICON_WARN))
                h3 { (listing::count(own.len(), "problem", "problems")) }
                section {
                    ul { @for problem in own { li { (problem.message) } } }
                }
            }
        }
    }
}

fn tile(node: Option<&Value>) -> Markup {
    match node {
        Some(node) => listing::tile(role_hue(text(node, "role")), role_icon(node)),
        None => {
            html! { span.project-tile.wf-zap-tile aria-hidden="true" { (shell::icon(listing::ICON_ZAP)) } }
        }
    }
}

fn panel_head(group: &Group, art: Markup, title: &str, sub: &str) -> Markup {
    html! {
        header.wf-panel-head {
            (art)
            div.wf-grow {
                h2 tabindex="-1" { (title) }
                @if !sub.is_empty() { p.meta { (sub) } }
            }
            button.btn data-variant="ghost" data-size="icon-sm" type="button" data-wf-close
                aria-label={ "Close " (group.title) } { (shell::icon(listing::ICON_CLOSE)) }
        }
    }
}

fn op_buttons(group: &Group, which: &str) -> Markup {
    html! {
        @for (op, label) in group.ops.iter().filter(|(op, _)| op.starts_with(which)) {
            button data-variant=(if which == "delete" { "ghost" } else { "outline" }) data-size="sm"
                class=(if which == "delete" { "btn wf-delete" } else { "btn" })
                type="submit" name="op" value=(op) {
                @if which == "delete" { (shell::icon(listing::ICON_TRASH)) }
                (label)
            }
        }
    }
}

fn find<'a>(group: &'a Group, suffix: &str) -> Option<&'a Field> {
    group.fields.iter().find(|f| {
        f.name
            .split_once('.')
            .and_then(|(_, rest)| rest.split_once('.'))
            .is_some_and(|(_, own)| own == suffix)
    })
}

fn node_panel(data: &EditorData, i: usize, node: &Value) -> Markup {
    let group = node_group(i, node, &data.choices);
    let main = ["key", "agent", "role", "message", "rights"];
    let key = text(node, "key");
    let role = text(node, "role");
    html! {
        section.card.wf-panel id=(group.id) data-title=(group.title) aria-label={ "Step " (key) } {
            (panel_head(&group, tile(Some(node)), key, role))
            div.wf-panel-body {
                (panel_problems(data, &group.id))
                @for name in main {
                    @if let Some(field) = find(&group, name) {
                        @if name == "rights" { (rights(data, field)) } @else { (row(data, field, None)) }
                    }
                }
                details.wf-more {
                    summary { "More options" }
                    div.wf-more-body {
                        @for field in group.fields.iter().filter(|f| !main.iter().any(|m| find(&group, m).is_some_and(|g| g.name == f.name))) {
                            (row(data, field, None))
                        }
                        div.wf-ops { (op_buttons(&group, "node-")) }
                    }
                }
            }
            footer.wf-panel-foot {
                span.wf-grow {}
                (op_buttons(&group, "delete"))
            }
        }
    }
}

/// The condition of a link: its lines when the form can hold it, otherwise its
/// words here and its text under More options.
fn condition(data: &EditorData, field: &Field, link: &Value) -> (Markup, bool) {
    let Some(form) = cond::form(link.get("condition")) else {
        let words = condition_of(link);
        return (
            html! {
                div.wf-field {
                    span.label { (field.label) }
                    span.wf-cond-words { (if words.is_empty() { "a condition".into() } else { words }) }
                }
            },
            true,
        );
    };
    let name = &field.name;
    let id = field_id(field);
    let markup = html! {
        fieldset.wf-cond {
            legend.label { (field.label) }
            input type="hidden" name={ "cond:" (name) } value=(form.lines.len());
            @if form.lines.len() > 1 {
                select.select #{ (id) "-mode" } name={ (name) ":mode" } aria-label="How the lines join" {
                    option value="all" selected[form.mode == "all"] { "All of these" }
                    option value="any" selected[form.mode == "any"] { "Any of these" }
                }
            } @else {
                input type="hidden" name={ (name) ":mode" } value=(form.mode);
                @if form.lines.is_empty() { span.wf-cond-words { "Always" } }
            }
            @for (n, line) in form.lines.iter().enumerate() {
                (condition_line(data, &format!("{name}:{n}"), &format!("{id}-{n}"), n + 1, line))
            }
            @if form.lines.len() < cond::MAX_LINES {
                select.select #{ (id) "-new" } name={ (name) ":new" } aria-label="Add a condition" {
                    option value="" selected { "Add a condition\u{2026}" }
                    // Already capitalized, unlike the words of triggers and actions.
                    @for (value, words) in cond::FIELDS {
                        option value=(value) { (words) }
                    }
                }
            }
        }
    };
    (markup, false)
}

fn condition_line(
    data: &EditorData,
    name: &str,
    id: &str,
    number: usize,
    line: &cond::Line,
) -> Markup {
    let offered = cond::values(&line.field, &data.choices);
    let known = cond::FIELDS.iter().any(|(field, _)| *field == line.field);
    let label = |what: &str| format!("Condition {number}: {what}");
    html! {
        div.wf-cond-line {
            label.label.wf-cond-not {
                input type="checkbox" name={ (name) ":not" } value="yes" checked[line.not];
                "Not"
            }
            select.select #{ (id) "-field" } name={ (name) ":field" } aria-label=(label("field")) {
                option value="" { "Remove this line" }
                @for (value, words) in cond::FIELDS {
                    option value=(value) selected[value == line.field] { (words) }
                }
                @if !known { option value=(line.field) selected { (line.field) " (unknown)" } }
            }
            @if line.field == cond::PAYLOAD {
                input.input #{ (id) "-name" } type="text" name={ (name) ":name" } value=(line.name)
                    placeholder="name" aria-label=(label("name in the event"));
            }
            select.select #{ (id) "-op" } name={ (name) ":op" } aria-label=(label("comparison")) {
                @for (value, words) in cond::OPS {
                    option value=(value) selected[value == line.op] { (words) }
                }
            }
            @if line.op != "in" && !offered.is_empty() {
                select.select #{ (id) "-value" } name={ (name) ":value" } aria-label=(label("value")) {
                    @for (value, words) in &offered {
                        option value=(value) selected[*value == line.value] { (words) }
                    }
                    @if !offered.iter().any(|(value, _)| *value == line.value) {
                        option value=(line.value) selected { (line.value) }
                    }
                }
            } @else {
                input.input #{ (id) "-value" } type="text" name={ (name) ":value" } value=(line.value)
                    placeholder=(if line.op == "in" { "separated by commas" } else { "" })
                    aria-label=(label("value"));
            }
        }
    }
}

fn link_panel(data: &EditorData, i: usize, link: &Value) -> Markup {
    let group = link_group(i, link, &data.base, &data.choices);
    let node = |key: &str| {
        items(&data.base, "nodes")
            .iter()
            .find(|n| text(n, "key") == key)
    };
    let (from, to) = (text(link, "from"), text(link, "to"));
    let trigger = from.is_empty();
    let block = is_block(link);
    let completed = text(link, "on") == COMPLETED_KIND;
    let kind = link.get("action").map_or("", |a| text(a, "kind"));
    let after = text(link, "after");
    let title = if !after.is_empty() {
        format!("After: {after}")
    } else if trigger {
        format!("When: {}", trigger_words(text(link, "on")))
    } else {
        format!(
            "{from} \u{2192} {}",
            if to.is_empty() { "\u{2026}" } else { to }
        )
    };
    let art = html! {
        @if trigger { (tile(None)) } @else { (tile(node(from))) }
        span.wf-arrow { (shell::icon(ICON_ARROW)) }
        @if block {
            (listing::tile(role_hue(kind), action_icon(kind)))
        } @else {
            (tile(node(to)))
        }
    };
    let of = |name: &str| find(&group, name);
    let (condition_row, custom) =
        of("condition").map_or((html! {}, false), |f| condition(data, f, link));
    let wanted: &[&str] = match kind {
        "create_card" => &[
            "action.title",
            "action.column_id",
            "action.description",
            "action.type_id",
        ],
        "comment" => &["action.text"],
        "move" => &["action.column_id"],
        "assign" => &["action.assignee_id"],
        "add_label" | "remove_label" => &["action.label_id"],
        "start_agent" => &["action.agent", "action.message", "action.context"],
        "send_webhook" => &["action.webhook"],
        "run_test" => &["action.definition"],
        "refuse_move" => &["action.message"],
        "require_tests" => &[
            "action.definitions",
            "action.replace",
            "action.postpone_to",
            "action.area",
            "action.issue",
        ],
        _ => &[],
    };
    let what = match (block, trigger) {
        (true, _) => "Action ",
        (false, true) => "Trigger ",
        (false, false) => "Link ",
    };
    html! {
        section.card.wf-panel id=(group.id) data-title=(group.title)
            aria-label={ (what) (text(link, "key")) } {
            (panel_head(&group, art, &title, text(link, "key")))
            div.wf-panel-body {
                (panel_problems(data, &group.id))
                @if kind == "refuse_move" {
                    p.hint {
                        "Asked before a card enters a column, also when it is created there. While \
                         the condition holds, the move is refused, for people and agents."
                    }
                }
                @if kind == "require_tests" {
                    p.hint {
                        "Says which tests are due, as a validation rule does. It does not act by \
                         itself."
                    }
                }
                div.wf-sentence {
                    // A completed initiative has no step it follows; a `from`
                    // left in a draft stays visible so that it can be cleared.
                    @if let Some(field) = of("from").filter(|_| !completed || !from.is_empty()) {
                        div.wf-field {
                            label.label for=(field_id(field)) { "When" }
                            select.select #(field_id(field)) name=(field.name) {
                                option value="" selected[from.is_empty()] { "Any event of the project" }
                                @for (choice, label) in &field.choices {
                                    option value=(choice) selected[*choice == from] { "Step " (label) }
                                }
                                @if !from.is_empty() && !field.choices.iter().any(|c| c.0 == from) {
                                    option value=(from) selected { (from) " (unknown)" }
                                }
                            }
                        }
                    }
                    @if let Some(field) = of("on") { (row(data, field, None)) }
                    @if let Some(field) = of("after") { (row(data, field, None)) }
                    @if let Some(field) = of("branch") { (row(data, field, None)) }
                    (condition_row)
                    @if let Some(field) = of("action.kind") { (row(data, field, None)) }
                    @if completed || matches!(kind, "start_node" | "delegate" | "") {
                        @if let Some(field) = of("to") { (row(data, field, None)) }
                    }
                }
                @for name in wanted {
                    @if let Some(field) = of(name) {
                        @if field.kind == Kind::Tests { (tests(data, field)) }
                        @else { (row(data, field, None)) }
                    }
                }
                @if let Some(field) = of("settle_seconds") { (row(data, field, Some("seconds"))) }
                @if let Some(field) = of("round_limit") {
                    (row(data, field, Some("times")))
                    p.hint {
                        "How often a card may come this way again before a person is asked. \
                         Empty: the workflow's limit."
                    }
                }
                @if let Some(field) = of("requires_confirmation") { (row(data, field, None)) }
                details.wf-more {
                    summary { "More options" }
                    div.wf-more-body {
                        @if let Some(field) = of("key") { (row(data, field, None)) }
                        @if custom {
                            @if let Some(field) = of("condition") { (row(data, field, None)) }
                        }
                    }
                }
            }
            footer.wf-panel-foot {
                span.wf-grow {}
                (op_buttons(&group, "delete"))
            }
        }
    }
}

/// The workflow's own fields. They are part of the draft, so the editor's Save
/// keeps them and the window has no bar of its own.
fn settings(data: &EditorData) -> Markup {
    const GENERAL: &str = "general";
    let group = workflow_group(&data.choices);
    let control = |name: &str| {
        html! {
            @if let Some(field) = group.fields.iter().find(|f| f.name == name) { (input(data, field)) }
        }
    };
    let line = |name: &str, unit: Option<&str>, about: &str| {
        html! {
            @if let Some(field) = group.fields.iter().find(|f| f.name == name) {
                div.field {
                    label.label for=(field_id(field)) { (field.label) }
                    @if let Some(unit) = unit {
                        span.wf-unit { (input(data, field)) span.meta { (unit) } }
                    } @else {
                        (input(data, field))
                    }
                    @if !about.is_empty() { p.hint { (about) } }
                    (field_error(data, field))
                }
            }
        }
    };
    // Two limits of one thing side by side; each is named for who cannot see
    // the heads of the columns.
    let grid = |heads: [&str; 2], rows: [(&str, [&str; 2]); 2]| {
        html! {
            div.window-grid {
                span {}
                @for head in heads { b { (head) } }
                @for (what, names) in rows {
                    span { (what) }
                    @for name in names {
                        @if let Some(field) = group.fields.iter().find(|f| f.name == name) {
                            div {
                                label.sr-only for=(field_id(field)) { (field.label) }
                                (input(data, field))
                                (field_error(data, field))
                            }
                        }
                    }
                }
            }
        }
    };
    let section = |name, title, about: &str, body: Markup| {
        let section = window::Section {
            name,
            title,
            about: html! { (about) },
            tools: html! {},
            list: "Settings",
        };
        window::section(&section, GENERAL, body)
    };
    let entries = [
        Entry::new(GENERAL, "General", ICON_SLIDERS),
        Entry::new("limits", "Runs and spend", listing::ICON_CLOCK),
        Entry::new("new-cards", "New cards", listing::ICON_PLUS),
        Entry::new("holding", "Holding back", listing::ICON_HAND),
        Entry::new("plan", "Plan", listing::ICON_DOC),
    ];
    let own = problems_of(data, &group.id);
    let sections = html! {
        @if !own.is_empty() { (panel_problems(data, &group.id)) }
        (section(GENERAL, "General", "What it is called and what it is for.", html! {
            div.window-form {
                // A new workflow is named above the drawing, and a form has one name.
                @if data.saved.is_some() { (line("name", None, "")) }
                (line("description", None, ""))
            }
        }))
        (section("limits", "Runs and spend", "It waits when it reaches one of these. Empty means no limit.", html! {
            (grid(["A day", "For one card"], [
                ("Runs", ["budget.max_runs_per_day", "budget.max_runs_per_workflow_run"]),
                ("Spend", ["budget.max_cost_micros_per_day", "budget.max_cost_micros_per_workflow_run"]),
            ]))
            (line("round_limit", Some("rounds"), "After this many, a person is asked."))
        }))
        (section("new-cards", "New cards", "How much it may add to the board. Empty means no limit.", html! {
            (grid(["In one run", "A day"], [
                ("Cards", ["caps.cards_per_run", "caps.cards_per_day"]),
                ("Links", ["caps.links_per_run", "caps.links_per_day"]),
            ]))
        }))
        (section("holding", "Holding back", "When people are at work, it keeps out of the way.", html! {
            (line("hold_label", None, ""))
            div.window-block {
                h3 { "Pause when people change many cards" }
                p.window-say {
                    label for=("wf-burst.changes") { "After" } (control("burst.changes")) " changes "
                    label for=("wf-burst.window_seconds") { "within" } (control("burst.window_seconds")) " seconds"
                }
            }
        }))
        (section("plan", "Plan", "For a workflow that works from a written plan.", html! {
            (line("plan_document", None, ""))
            (line("plan_label", None, ""))
        }))
    };
    let name = text(&data.base, "name");
    window::window(&Window {
        id: "wf-settings",
        label: "Workflow settings",
        size: Some("small"),
        open: false,
        about: window::about(
            listing::tile(0, listing::ICON_FLOW),
            if name.is_empty() {
                "New workflow"
            } else {
                name
            },
            html! { "Workflow settings" },
        ),
        list: html! {
            (window::group("Workflow", &entries, GENERAL))
            p.window-note { "Kept with the workflow when you press Save there." }
        },
        sections,
        form: None,
    })
}

/// The whole definition as text.
fn json_dialog(data: &EditorData) -> Markup {
    let inner = html! {
        section {
            div.field {
                label.label for="wf-text" { (label_text("Definition as JSON", true)) }
                textarea.textarea.json-box #wf-text name="text" rows="20" spellcheck="false" {
                    "\n" (data.text)
                }
            }
        }
        footer {
            button.btn data-variant="outline" type="button" data-action="close-dialog" { "Close" }
            button.btn type="submit" name="op" value="check" { "Check" }
        }
    };
    let open = data.shell.error.is_some();
    html! {
        dialog.dialog.wf-json #wf-json aria-labelledby="wf-json-title" aria-describedby="wf-json-about"
            data-open-on-load[open] {
            div { (listing::dialog_parts("wf-json", "Edit as JSON", "Change anything at once. Check reads it in.", inner)) }
        }
    }
}

/// Where a problem is: the id of the panel to show and what it names.
fn problem_place(data: &EditorData, problem: &Problem) -> (Option<String>, String) {
    for (list, prefix, what) in [("nodes", "wf-node-", "Step"), ("links", "wf-link-", "Link")] {
        let Some(rest) = problem
            .path
            .strip_prefix(list)
            .and_then(|r| r.strip_prefix('['))
        else {
            continue;
        };
        let Some(i) = rest.split(']').next().and_then(|n| n.parse::<usize>().ok()) else {
            continue;
        };
        let key = items(&data.base, list)
            .get(i)
            .map_or("", |item| text(item, "key"));
        let what = match items(&data.base, list).get(i) {
            Some(link) if list == "links" && is_block(link) => "Action",
            _ => what,
        };
        return (Some(format!("{prefix}{i}")), format!("{what} {key}"));
    }
    // A definition that cannot be read at all names no place in it.
    if problem.path.is_empty() {
        return (None, "The definition".into());
    }
    if problem.path == "nodes" {
        return (None, "Workflow".into());
    }
    if problem.path == "name" && data.saved.is_none() {
        return (None, "Name".into());
    }
    (None, "Settings".into())
}

/// The problem is in the settings window or the text, which a button opens.
fn in_a_dialog(data: &EditorData, problem: &Problem) -> bool {
    problem.path != "nodes" && (problem.path != "name" || data.saved.is_some())
}

fn check_badge(data: &EditorData) -> Markup {
    html! {
        @if data.problems.is_empty() {
            span.wf-check data-state="ok" role="status" {
                (shell::icon(ICON_CHECK))
                @if data.shell.error.is_none() { "All good" } @else { "Not checked" }
            }
        } @else if let Some(ask) = to_do(&data.problems) {
            span.wf-check data-state="warn" role="status" {
                (shell::icon(listing::ICON_INFO)) (ask)
            }
        } @else {
            div.popover.wf-problems-pop {
                button.wf-check data-state="bad" type="button" id="wf-problems-trigger"
                    aria-expanded="false" aria-controls="wf-problems-popover" {
                    (shell::icon(listing::ICON_WARN))
                    (listing::count(data.problems.len(), "problem", "problems"))
                }
                div #wf-problems-popover data-popover aria-hidden="true" data-align="end" {
                    h2 { "To correct before it can be saved" }
                    ul.wf-problem-list {
                        @for problem in &data.problems {
                            @let (panel, place) = problem_place(data, problem);
                            li title=(problem.path) {
                                div {
                                    strong { (place) }
                                    span { (problem.message) }
                                }
                                @if let Some(panel) = panel {
                                    button.btn data-variant="outline" data-size="sm" type="button"
                                        data-wf-show=(panel) { "Show" }
                                } @else if in_a_dialog(data, problem) {
                                    button.btn data-variant="outline" data-size="sm" type="button"
                                        data-action="open-dialog"
                                        data-dialog=(if problem.path.is_empty() { "wf-json" } else { "wf-settings" }) {
                                        "Show"
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Said after a Save that the problems stopped.
fn not_saved(data: &EditorData) -> Markup {
    html! {
        @if data.not_saved {
            div.alert.wf-not-saved data-variant="destructive" role="alert" {
                (shell::icon(listing::ICON_WARN))
                h3 { "Not saved" }
                section {
                    ul {
                        @for problem in &data.problems {
                            li { strong { (problem_place(data, problem).1) ": " } (problem.message) }
                        }
                    }
                }
            }
        }
    }
}

fn icon_button(how: &str, icon: &str, label: &str, disabled: bool) -> Markup {
    html! {
        button.btn data-variant="outline" data-size="icon-sm" type="button" data-wf-do=(how)
            aria-label=(label) title=(label) disabled[disabled] { (shell::icon(icon)) }
    }
}

fn toolbar(data: &EditorData) -> Markup {
    html! {
        header.wf-bar {
            (dropdown("wf-add-step", html! { (shell::icon(listing::ICON_PLUS)) "Step" }, "primary", Some("sm"), "start", html! {
                div role="group" aria-labelledby="wf-add-step-who" {
                    div role="heading" id="wf-add-step-who" { "Who does it" }
                    @for agent in &data.choices.agents {
                        button role="menuitem" type="submit" name="op" value="add-node" data-wf-add=(agent) {
                            (shell::icon(listing::ICON_BOT)) (agent)
                        }
                    }
                }
                @if data.choices.agents.is_empty() {
                    button role="menuitem" type="submit" name="op" value="add-node" data-wf-add="" {
                        (shell::icon(listing::ICON_PLUS)) "A step without an agent"
                    }
                }
            }))
            (dropdown("wf-add-trigger", html! { (shell::icon(listing::ICON_ZAP)) "Trigger" }, "outline", Some("sm"), "start", html! {
                div role="group" aria-labelledby="wf-add-trigger-when" {
                    div role="heading" id="wf-add-trigger-when" { "Start the picked step when" }
                    @if items(&data.base, "nodes").is_empty() {
                        button role="menuitem" type="button" disabled {
                            "Add a step first. An action sets its own event."
                        }
                    } @else {
                        @for on in TRIGGERS {
                            button role="menuitem" type="submit" name="op"
                                value={ "add-trigger:" (on) } data-wf-trigger=(on) {
                                @if *on == COMPLETED_KIND { "An " } @else { "A " }
                                (trigger_words(on))
                            }
                        }
                    }
                }
            }))
            (dropdown("wf-add-block", html! { (shell::icon(listing::ICON_WRENCH)) "Action" }, "outline", Some("sm"), "start", html! {
                div role="group" aria-labelledby="wf-add-block-what" {
                    div role="heading" id="wf-add-block-what" { "What happens, with no step" }
                    @for kind in BLOCK_KINDS {
                        button role="menuitem" type="submit" name="op" value={ "add-block:" (kind) }
                            data-wf-block=(kind) {
                            (shell::icon(action_icon(kind))) (capital(action_words(kind)))
                        }
                    }
                }
            }))
            span.wf-grow {}
            (check_badge(data))
            div.button-group.wf-view data-wf-view role="group" aria-label="Undo and redo" {
                (icon_button("undo", ICON_UNDO, "Undo (Ctrl+Z)", true))
                (icon_button("redo", ICON_REDO, "Redo (Ctrl+Y)", true))
            }
            (view_tools(icon_button("arrange", ICON_TIDY, "Tidy up", false)))
        }
    }
}

/// Zoom and fit, on the toolbar of every canvas, with `more` beside them.
pub(super) fn view_tools(more: Markup) -> Markup {
    html! {
        div.button-group.wf-view data-wf-view role="group" aria-label="Zoom" {
            (icon_button("out", ICON_ZOOM_OUT, "Zoom out (-)", false))
            (icon_button("in", ICON_ZOOM_IN, "Zoom in (+)", false))
        }
        div.wf-view data-wf-view {
            (icon_button("fit", ICON_FIT, "Fit to view (0)", false))
            (more)
        }
    }
}

fn head(data: &EditorData, title: &str) -> Markup {
    let key = &data.shell.project.key;
    let def = &data.base;
    let steps = items(def, "nodes").len();
    html! {
        a.wf-back href={ "/p/" (key) "/workflows" } { (shell::icon(ICON_BACK)) "Workflows" }
        div.page-head {
            div.page-title {
                h1 {
                    (title)
                    @if let Some(workflow) = &data.saved {
                        @if workflow.paused.is_some() {
                            span.badge.wf-paused-badge { "Paused" }
                        } @else if workflow.enabled {
                            span.badge.wf-on-badge { "On" }
                        } @else {
                            span.badge data-variant="outline" { "Off" }
                        }
                    }
                }
                p.meta #wf-head-meta {
                    (listing::count(starts(def), "trigger", "triggers")) " \u{b7} "
                    (listing::count(steps, "step", "steps"))
                    @if blocks(def) > 0 { " \u{b7} " (listing::count(blocks(def), "action", "actions")) }
                    @if let Some(workflow) = &data.saved { " \u{b7} version " (workflow.version) }
                    " \u{b7} "
                    span.wf-state data-unsaved=(data.unsaved) {
                        (if data.unsaved { "unsaved changes" } else { "saved" })
                    }
                }
            }
            div.page-tools {
                @if let Some(workflow) = &data.saved {
                    (switch(&data.shell, workflow, false))
                    @if workflow.definition.links.iter().any(|l| l.is_block()) {
                        a.btn data-variant="outline" href={ (address(workflow)) "/test" } {
                            "Dry run"
                        }
                    }
                }
                button.btn data-variant="outline" type="button" data-action="open-dialog"
                    data-dialog="wf-settings" aria-controls="wf-settings" {
                    (shell::icon(ICON_GEAR)) "Settings"
                }
                (dropdown("wf-more", html! {
                    (shell::icon(listing::ICON_MORE)) span.sr-only { "More" }
                }, "outline", Some("icon"), "end", html! {
                    @if let Some(workflow) = &data.saved {
                        a role="menuitem" href={
                            "/api/v1/projects/" (key) "/workflows/"
                            (encode_component(&workflow.definition.name)) "/template"
                        } download={ (workflow.definition.name) ".workflow.json" } {
                            (shell::icon(listing::ICON_SEND)) "Export template"
                        }
                    }
                    a role="menuitem" href={ "/p/" (key) "/workflow-import?file=1" } {
                        (shell::icon(listing::ICON_DOCS)) "Import a template\u{2026}"
                    }
                    button role="menuitem" type="button" data-action="open-dialog" data-dialog="wf-json" {
                        (shell::icon(ICON_CODE)) "Edit as JSON"
                    }
                }))
                button.btn type="submit" form="wf-editor" name="op" value="save" {
                    (shell::icon(ICON_CHECK)) "Save"
                }
            }
        }
    }
}

pub fn editor(data: &EditorData) -> Markup {
    let key = &data.shell.project.key;
    let title = data
        .saved
        .as_ref()
        .map_or("New workflow", |w| w.definition.name.as_str());
    let action = data
        .saved
        .as_ref()
        .map_or_else(|| format!("/p/{key}/workflow-new"), address);
    let mut frame = Frame::new(title, "workflows");
    frame.user = Some(&data.shell.user);
    frame.project = Some(&data.shell.project);
    let marked: &[Problem] = if quiet(data) { &[] } else { &data.problems };
    let naming = data
        .saved
        .is_none()
        .then(|| workflow_group(&data.choices).fields)
        .and_then(|fields| fields.into_iter().find(|f| f.name == "name"));
    layout(
        &frame,
        html! {
            section.page.wf-editor-page {
                (head(data, title))
                @if let Some(workflow) = &data.saved { (pause_state(workflow)) }
                (flash(data.shell.notice, data.shell.error.as_deref()))
                form #wf-editor method="post" action=(action) {
                    // The first button is the one Enter presses; it must change nothing.
                    button.btn type="submit" name="op" value="check" hidden { "Check" }
                    div #wf-draft {
                        input type="hidden" name="request_id" value=(data.shell.request_id);
                        input type="hidden" name="version" value=(data.version);
                        input type="hidden" name="base" value=(data.base_text);
                        // Empty until something is moved, so that a save of fields
                        // does not put back positions someone else has changed.
                        input type="hidden" name="layout" value=[data.moved.then(|| {
                            serde_json::to_string(&data.layout).unwrap_or_default()
                        })];
                        (not_saved(data))
                        @if let Some(field) = &naming {
                            div.wf-new-name { (row(data, field, None)) }
                        }
                        div.wf-work {
                            section.card.wf-board aria-label="Drawing" {
                                (toolbar(data))
                                p.wf-linking role="status" {}
                                (canvas(&data.base, &data.layout, marked))
                                footer.wf-hint {
                                    "Click a step, trigger or link to edit it \u{b7} drag a step to move it \u{b7} "
                                    "drag from the dot under a step or action to another to link them (or press L) \u{b7} "
                                    "Delete removes what is picked \u{b7} Ctrl+Z undoes"
                                }
                            }
                            div.wf-side {
                                @for (i, node) in items(&data.base, "nodes").iter().enumerate() {
                                    (node_panel(data, i, node))
                                }
                                @for (i, link) in items(&data.base, "links").iter().enumerate() {
                                    (link_panel(data, i, link))
                                }
                            }
                        }
                        (settings(data))
                        (json_dialog(data))
                    }
                }
            }
        },
    )
}
