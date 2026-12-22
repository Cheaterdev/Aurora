//! Markup of the workflow pages (see `workflow_editor.rs`). Every value is
//! escaped by maud.
//!
//! The editor is the drawing first: a step or link picked on it opens its
//! fields in a panel beside it, the workflow's own fields are in a sheet, and
//! the whole definition as text in a dialog. All of them are one form, so a
//! change of any field is checked as before.

use aurora_store::automations::TRIGGERS;
use aurora_store::initiatives::COMPLETED_KIND;
use aurora_store::workflow_templates;
use aurora_store::workflows::{Problem, RIGHTS, Workflow};
use maud::{Markup, html};
use serde_json::{Value, json};

use super::encode_component;
use super::forms::{flash, label_text};
use super::listing;
use super::shell;
use super::time::{utc_iso, utc_text};
use super::view::{Frame, layout};
use super::workflow_canvas::{
    canvas, condition_of, items, role_hue, role_icon, text, thumbnail, trigger_words,
};
use super::workflow_editor::{EditorData, ImportData, ListData, Shell};
use super::workflow_fields::{
    Field, Group, Kind, hint, link_group, node_group, shown, workflow_group,
};

const ICON_BACK: &str = "M15 18l-6-6 6-6";
const ICON_UNDO: &str = "M9 14 4 9l5-5 M4 9h10.5a5.5 5.5 0 0 1 0 11H11";
const ICON_REDO: &str = "m15 14 5-5-5-5 M20 9H9.5a5.5 5.5 0 0 0 0 11H13";
const ICON_ZOOM_IN: &str = "M11 4a7 7 0 1 0 0 14 7 7 0 1 0 0-14z M20 20l-3.5-3.5 M8 11h6 M11 8v6";
const ICON_ZOOM_OUT: &str = "M11 4a7 7 0 1 0 0 14 7 7 0 1 0 0-14z M20 20l-3.5-3.5 M8 11h6";
const ICON_FIT: &str = "M4 9V4h5 M20 9V4h-5 M4 15v5h5 M20 15v5h-5";
const ICON_TIDY: &str = "M3 3h7v5H3z M14 3h7v5h-7z M8.5 16h7v5h-7z M6.5 8v3h11V8 M12 11v5";
const ICON_GEAR: &str = "M12 9a3 3 0 1 0 0 6 3 3 0 1 0 0-6z M12 2v3 M12 19v3 M4.9 4.9l2.1 2.1 M17 17l2.1 2.1 M2 12h3 M19 12h3 M4.9 19.1 7 17 M17 7l2.1-2.1";
const ICON_CODE: &str = "M8 7l-5 5 5 5 M16 7l5 5-5 5";
const ICON_CHECK: &str = "M4 12l5 5L20 6";
const ICON_ARROW: &str = "M5 12h14 M13 6l6 6-6 6";

fn frame_page(shell: &Shell, title: &str, body: Markup) -> Markup {
    let key = &shell.project.key;
    let mut frame = Frame::new(title, "workflows");
    frame.user = Some(&shell.user);
    frame.project = Some(&shell.project);
    layout(
        &frame,
        html! {
            article.page {
                nav.breadcrumb.crumbs aria-label="Breadcrumb" {
                    ol {
                        li { a href={ "/p/" (key) } { (shell.project.name) } }
                        li aria-hidden="true" { "\u{a0}/\u{a0}" }
                        li { a href={ "/p/" (key) "/workflows" } { "Workflows" } }
                    }
                }
                div.issue-head { h1 { (title) } }
                (flash(shell.notice, shell.error.as_deref()))
                (body)
            }
        },
    )
}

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
        @if let Some(pause) = &workflow.paused {
            p.wf-paused role="status" {
                strong { "Paused" }
                @if let Some(by) = &pause.by { " by " (by) }
                " since "
                time datetime=(utc_iso(pause.at)) { (utc_text(pause.at)) }
                ": " (pause.reason)
            }
        }
    }
}

/// The templates that come with Aurora, and the roles each one needs.
fn shipped_templates() -> Markup {
    html! {
        ul.hint {
            @for template in workflow_templates::shipped_list() {
                li {
                    strong { (template.name) } ": " (template.summary)
                    " Roles: " (template.roles.join(", ")) "."
                }
            }
        }
    }
}

/// The ways to start a workflow: the starter template, an empty one, a file.
fn new_items(key: &str) -> Markup {
    html! {
        a role="menuitem" href={ "/p/" (key) "/workflow-import" } {
            (shell::icon(listing::ICON_FLOW)) "From the starter template"
        }
        a role="menuitem" href={ "/p/" (key) "/workflow-new" } {
            (shell::icon(listing::ICON_PLUS)) "Blank workflow"
        }
        hr role="separator";
        a role="menuitem" href={ "/p/" (key) "/workflow-import?file=1" } {
            (shell::icon(listing::ICON_DOCS)) "Import a file\u{2026}"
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
        .filter(|l| text(l, "from").is_empty())
        .count()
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
                    @if !data.workflows.is_empty() {
                        (dropdown("wf-new", html! {
                            (shell::icon(listing::ICON_PLUS)) "New workflow"
                        }, "primary", None, "end", new_items(key)))
                    }
                }))
                (flash(data.shell.notice, data.shell.error.as_deref()))
                @if data.workflows.is_empty() {
                    div.empty.wf-empty {
                        header {
                            figure { (shell::icon(listing::ICON_FLOW)) }
                            h2 { "No workflows yet." }
                            p {
                                "A workflow passes a card from one agent to the next: triage it, "
                                "plan it, build it, test it. It acts only while it is on."
                            }
                            p {
                                "These templates come with Aurora. To use one, write its name "
                                "on the import page."
                            }
                            (shipped_templates())
                        }
                        section {
                            a.btn href={ "/p/" (key) "/workflow-import" } {
                                (shell::icon(listing::ICON_FLOW)) "Start from the starter template"
                            }
                            a.btn data-variant="outline" href={ "/p/" (key) "/workflow-new" } { "Blank workflow" }
                            a.btn data-variant="ghost" href={ "/p/" (key) "/workflow-import?file=1" } {
                                "Import a file\u{2026}"
                            }
                        }
                    }
                } @else {
                    ul.wf-cards {
                        @for (workflow, problems) in data.workflows.iter().zip(&data.problems) {
                            (card(data, workflow, *problems))
                        }
                    }
                }
            }
        },
    )
}

// ---- the editor ----

fn no_agent(problem: &Problem) -> bool {
    problem.path.ends_with(".agent") && problem.message == "unknown agent \"\""
}

/// The problems of the node or link whose fields have the id `group`.
fn problems_of<'a>(data: &'a EditorData, group: &str) -> Vec<&'a Problem> {
    let own = [("wf-node-", "nodes"), ("wf-link-", "links")]
        .iter()
        .find_map(|(prefix, list)| Some(format!("{list}[{}]", group.strip_prefix(prefix)?)));
    // Nothing is wrong yet where an agent was only not chosen.
    if data.problems.iter().all(no_agent) {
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

/// The control of a field, without its label.
fn input(data: &EditorData, field: &Field) -> Markup {
    let value = shown(&data.base, field);
    let id = field_id(field);
    let name = &field.name;
    html! {
        @if field.kind == Kind::Flag {
            input type="hidden" name=(name) value="no";
            input.input #(id) type="checkbox" role="switch" name=(name) value="yes" checked[value == "yes"];
        } @else if !field.choices.is_empty() {
            select.select #(id) name=(name) {
                option value="" selected[value.is_empty()] { "(none)" }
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
                data-mention[name.ends_with(".action.text")] { "\n" (value) }
        } @else if field.kind == Kind::Dollars {
            span.wf-money {
                span aria-hidden="true" { "$" }
                input.input #(id) type="text" inputmode="decimal" name=(name) value=(value)
                    placeholder="No limit";
            }
        } @else if field.kind == Kind::Int {
            input.input.wf-num #(id) type="text" inputmode="numeric" name=(name) value=(value);
        } @else {
            input.input #(id) type="text" name=(name) value=(value);
        }
    }
}

/// A field as a row: the label beside the control, or above a long one.
fn row(data: &EditorData, field: &Field, unit: Option<&str>) -> Markup {
    let id = field_id(field);
    let long = matches!(field.kind, Kind::Long | Kind::Json);
    html! {
        @if field.kind == Kind::Flag {
            label.label.wf-switch-line { (input(data, field)) (field.label) }
        } @else {
            div class=(if long { "wf-field wf-col" } else { "wf-field" }) {
                label.label for=(id) { (field.label) }
                @if let Some(unit) = unit {
                    span.wf-unit { (input(data, field)) span.meta { (unit) } }
                } @else {
                    (input(data, field))
                }
                @if let Some(help) = hint(&field.name) { p.hint { (help) } }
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
        "plan_ideas" => "Plan ideas",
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

/// The conditions a person picks from a list, for a link on the event `on`:
/// the stored value, if it is one of them, keeps its own text.
fn presets(on: &str) -> Vec<(Value, &'static str)> {
    let mut all = vec![(Value::Null, "always")];
    if on == "run.finished" {
        for (outcome, words) in [("success", "it succeeded"), ("failed", "it failed")] {
            all.push((
                json!({ "field": "run_outcome", "op": "eq", "value": outcome }),
                words,
            ));
        }
    }
    all
}

fn always(condition: Option<&Value>) -> bool {
    match condition {
        None | Some(Value::Null) => true,
        Some(Value::Object(map)) => map.is_empty(),
        _ => false,
    }
}

/// The condition of a link: a list when it is a usual one, otherwise its words
/// here and its text under More options.
fn condition(data: &EditorData, field: &Field, link: &Value) -> (Markup, bool) {
    let stored = link.get("condition");
    let now = shown(&data.base, field);
    let options = presets(text(link, "on"));
    let picked = options.iter().position(|(value, _)| {
        if value.is_null() {
            always(stored)
        } else {
            stored == Some(value)
        }
    });
    let Some(picked) = picked else {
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
    let id = field_id(field);
    let markup = html! {
        div.wf-field {
            label.label for=(id) { (field.label) }
            select.select #(id) name=(field.name) {
                @for (n, (value, words)) in options.iter().enumerate() {
                    @let sent = if n == picked { now.clone() } else if value.is_null() { String::new() } else { value.to_string() };
                    option value=(sent) selected[n == picked] { (words) }
                }
            }
        }
    };
    (markup, false)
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
    let completed = text(link, "on") == COMPLETED_KIND;
    let kind = link.get("action").map_or("", |a| text(a, "kind"));
    let title = if trigger {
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
        (tile(node(to)))
    };
    let of = |name: &str| find(&group, name);
    let (condition_row, custom) =
        of("condition").map_or((html! {}, false), |f| condition(data, f, link));
    let wanted: &[&str] = match kind {
        "create_card" => &["action.title", "action.column_id", "action.description"],
        "comment" => &["action.text"],
        "move" => &["action.column_id"],
        _ => &[],
    };
    html! {
        section.card.wf-panel id=(group.id) data-title=(group.title)
            aria-label={ (if trigger { "Trigger " } else { "Link " }) (text(link, "key")) } {
            (panel_head(&group, art, &title, text(link, "key")))
            div.wf-panel-body {
                (panel_problems(data, &group.id))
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
                    (condition_row)
                    @if let Some(field) = of("action.kind") { (row(data, field, None)) }
                    @if completed || matches!(kind, "start_node" | "delegate" | "") {
                        @if let Some(field) = of("to") { (row(data, field, None)) }
                    }
                }
                @for name in wanted {
                    @if let Some(field) = of(name) { (row(data, field, None)) }
                }
                @if let Some(field) = of("settle_seconds") { (row(data, field, Some("seconds"))) }
                @if let Some(field) = of("round_limit") { (row(data, field, Some("times"))) }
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

/// The workflow's own fields, in the settings sheet.
fn settings(data: &EditorData) -> Markup {
    let group = workflow_group();
    let first = [
        "name",
        "description",
        "budget.max_runs_per_day",
        "budget.max_runs_per_workflow_run",
        "round_limit",
        "budget.max_cost_micros_per_day",
        "budget.max_cost_micros_per_workflow_run",
    ];
    let field = |name: &str| group.fields.iter().find(|f| f.name == name);
    let unit = |name: &str| match name {
        "budget.max_runs_per_day" | "budget.max_runs_per_workflow_run" => Some("runs"),
        "round_limit" => Some("rounds"),
        _ => None,
    };
    let inner = html! {
        section.wf-sheet-body {
            (panel_problems(data, &group.id))
            @for name in &first[..2] {
                @if let Some(f) = field(name) { (row(data, f, None)) }
            }
            h3.wf-sub { "Limits" }
            @for name in &first[2..] {
                @if let Some(f) = field(name) { (row(data, f, unit(name))) }
            }
            details.wf-more {
                summary { "More limits" }
                div.wf-more-body {
                    @for f in group.fields.iter().filter(|f| !first.contains(&f.name.as_str())) {
                        (row(data, f, None))
                    }
                }
            }
        }
        footer {
            button.btn type="button" data-action="close-dialog" { "Done" }
        }
    };
    listing::sheet(
        "wf-settings",
        "Workflow settings",
        "Its name and what it may use. Applies to every step.",
        false,
        inner,
    )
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
        return (Some(format!("{prefix}{i}")), format!("{what} {key}"));
    }
    // A definition that cannot be read at all names no place in it.
    if problem.path.is_empty() {
        return (None, "The definition".into());
    }
    (None, "Settings".into())
}

fn check_badge(data: &EditorData) -> Markup {
    html! {
        @if data.problems.is_empty() {
            span.wf-check data-state="ok" role="status" {
                (shell::icon(ICON_CHECK))
                @if data.shell.error.is_none() { "All good" } @else { "Not checked" }
            }
        } @else if data.problems.iter().all(no_agent) {
            span.wf-check data-state="warn" role="status" {
                (shell::icon(listing::ICON_BOT)) "Choose an agent for each step before saving"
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
                                } @else {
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
                    @for on in TRIGGERS {
                        button role="menuitem" type="submit" name="op" value={ "add-trigger:" (on) }
                            data-wf-trigger=(on) {
                            @if *on == COMPLETED_KIND { "an " } @else { "a " } (trigger_words(on))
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
            div.button-group.wf-view data-wf-view role="group" aria-label="Zoom" {
                (icon_button("out", ICON_ZOOM_OUT, "Zoom out (-)", false))
                (icon_button("in", ICON_ZOOM_IN, "Zoom in (+)", false))
            }
            div.wf-view data-wf-view {
                (icon_button("fit", ICON_FIT, "Fit to view (0)", false))
                (icon_button("arrange", ICON_TIDY, "Tidy up", false))
            }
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
    let marked: &[Problem] = if data.problems.iter().all(no_agent) {
        &[]
    } else {
        &data.problems
    };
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
                        div.wf-work {
                            section.card.wf-board aria-label="Drawing" {
                                (toolbar(data))
                                p.wf-linking role="status" {}
                                (canvas(&data.base, &data.layout, marked))
                                footer.wf-hint {
                                    "Click a step, trigger or link to edit it \u{b7} drag a step to move it \u{b7} "
                                    "drag from the dot under a step to another step to link them (or press L) \u{b7} "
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

pub fn import(data: &ImportData) -> Markup {
    let key = &data.shell.project.key;
    let form = &data.form;
    frame_page(
        &data.shell,
        "Import a template",
        html! {
            @if let Some(offer) = &data.offer {
                @if let Some(update) = &offer.update {
                    div.wf-problems role="status" {
                        h2 {
                            "Update offered for " (offer.workflow.definition.name) ": version "
                            (update.from_version) " to " (offer.template_version)
                        }
                        @if update.edited_here {
                            p { "It was edited here. Applying replaces those edits." }
                        }
                        ul {
                            @for difference in &update.differences {
                                li {
                                    code { (difference.path) } ": " (difference.before.to_string())
                                    " becomes " (difference.after.to_string())
                                }
                            }
                        }
                        @if !update.unmapped_roles.is_empty() {
                            p { "Roles that need an agent: " (update.unmapped_roles.join(", ")) }
                        }
                        p { "Send the form again to apply it." }
                    }
                }
            }
            form.agent-form.surface-card method="post" action={ "/p/" (key) "/workflow-import" } data-busy {
                input type="hidden" name="request_id" value=(data.shell.request_id);
                @if let Some(update) = data.offer.as_ref().and_then(|o| o.update.as_ref()) {
                    input type="hidden" name="update" value=(update.workflow_version);
                }
                div.field {
                    label.label for="wf-template" { (label_text("Template file", true)) }
                    textarea.textarea.json-box #wf-template name="template" rows="12" spellcheck="false" required {
                        "\n" (form.template)
                    }
                    p.hint {
                        "Paste an exported file, or write the name of a template that comes "
                        "with Aurora:"
                    }
                    (shipped_templates())
                }
                div.field {
                    label.label for="wf-roles" { (label_text("Agent for each role", false)) }
                    textarea.textarea #wf-roles name="roles" rows="7" spellcheck="false" {
                        "\n" (form.roles)
                    }
                    p.hint {
                        "One per line: Role = agent name. Importing with a role missing names the "
                        "roles and the agents."
                    }
                }
                div.field {
                    label.label for="wf-name" { (label_text("Name", false)) }
                    input.input #wf-name type="text" name="name" value=(form.name) maxlength="80";
                }
                div.field {
                    label.label for="wf-plan" { (label_text("Plan document id, if asked for", false)) }
                    input.input #wf-plan type="text" name="plan_document" value=(form.plan_document)
                        inputmode="numeric";
                }
                div.row {
                    button.btn data-variant="primary" type="submit" {
                        @if data.offer.is_some() { "Apply the update" } @else { "Import" }
                    }
                }
            }
        },
    )
}
