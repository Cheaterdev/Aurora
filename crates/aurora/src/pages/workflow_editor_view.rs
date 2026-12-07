//! Markup of the workflow pages (see `workflow_editor.rs`). Every value is
//! escaped by maud.

use aurora_store::automations::TRIGGERS;
use aurora_store::workflows::{Problem, Workflow};
use maud::{Markup, html};

use super::encode_component;
use super::forms::{empty_box, flash, label_text};
use super::time::{utc_iso, utc_text};
use super::view::{Frame, layout};
use super::workflow_canvas::{canvas, items, text};
use super::workflow_editor::{EditorData, ImportData, ListData, Shell};
use super::workflow_fields::{Field, Group, Kind, groups, hint, shown};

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
fn switch(shell: &Shell, workflow: &Workflow) -> Markup {
    let name = &workflow.definition.name;
    html! {
        form.switch-form method="post" action={ (address(workflow)) "/toggle" } data-busy {
            input type="hidden" name="request_id" value=(shell.request_id);
            input type="hidden" name="enabled" value=(if workflow.enabled { "no" } else { "yes" });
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

pub fn list(data: &ListData) -> Markup {
    let key = &data.shell.project.key;
    frame_page(
        &data.shell,
        "Workflows",
        html! {
            p.hint {
                "Which agents do what, and in which order. A workflow acts only while it is on."
            }
            p.row {
                a.btn data-variant="primary" href={ "/p/" (key) "/workflow-new" } { "New workflow" }
                a.btn data-variant="outline" href={ "/p/" (key) "/workflow-import" } { "Import a template" }
            }
            @if data.workflows.is_empty() {
                (empty_box(html! { "No workflows yet." }))
            } @else {
                ul.rule-list {
                    @for workflow in &data.workflows {
                        li.rule-card {
                            div.rule-head {
                                h2.rule-name {
                                    a href=(address(workflow)) { (workflow.definition.name) }
                                }
                                (switch(&data.shell, workflow))
                            }
                            p.rule-meta {
                                (workflow.definition.nodes.len()) " nodes, "
                                (workflow.definition.links.len()) " links, version "
                                (workflow.version)
                                @if !workflow.definition.description.is_empty() {
                                    ": " (workflow.definition.description)
                                }
                            }
                            (pause_state(workflow))
                        }
                    }
                }
            }
        },
    )
}

fn control(data: &EditorData, field: &Field) -> Markup {
    let value = shown(&data.base, field);
    let id = format!("wf-{}", field.name);
    let help = hint(&field.name);
    let help_id = format!("{id}-hint");
    let described = help.as_ref().map(|_| help_id.as_str());
    let name = &field.name;
    html! {
        div.field {
            label.label for=(id) { (label_text(field.label, field.kind == Kind::Required)) }
            @if field.kind == Kind::Flag {
                select.select #(id) name=(name) {
                    option value="no" selected[value != "yes"] { "No" }
                    option value="yes" selected[value == "yes"] { "Yes" }
                }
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
                textarea.textarea #(id) name=(name) rows="3" aria-describedby=[described]
                    data-mention[name.ends_with(".action.text")] { "\n" (value) }
            } @else {
                input.input #(id) type="text" name=(name) value=(value) aria-describedby=[described];
            }
            @if let Some(help) = &help { p.hint id=(help_id) { (help) } }
        }
    }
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
        .filter(|p| own.as_ref().is_some_and(|own| p.path.starts_with(own)))
        .collect()
}

fn group(data: &EditorData, group: &Group) -> Markup {
    html! {
        details.rule-edit.wf-group id=(group.id) {
            summary { (group.title) }
            @let own = problems_of(data, &group.id);
            @if !own.is_empty() {
                ul.wf-problems {
                    @for problem in own {
                        li { code { (problem.path) } ": " (problem.message) }
                    }
                }
            }
            div.wf-fields {
                @for field in &group.fields { (control(data, field)) }
            }
            @if !group.ops.is_empty() {
                div.row {
                    @for (op, label) in &group.ops {
                        button.btn data-variant="outline" type="submit" name="op" value=(op) { (label) }
                    }
                }
            }
        }
    }
}

/// A list of the draft's nodes to choose an end of a new link from.
fn end_choice(data: &EditorData, name: &str, id: &str, label: &str, none: &str) -> Markup {
    html! {
        div.field {
            label.label for=(id) { (label) }
            select.select #(id) name=(name) {
                option value="" { (none) }
                @for node in items(&data.base, "nodes") {
                    option value=(text(node, "key")) { (text(node, "key")) }
                }
            }
        }
    }
}

/// What adds to the picture; the fields of a node or link move and delete it.
fn tools(data: &EditorData) -> Markup {
    html! {
        div.wf-tools data-wf-tools {
            fieldset {
                legend { "Add a node" }
                div.field {
                    label.label for="wf-new-node" { "Key of the new node" }
                    input.input #wf-new-node type="text" name="new.node" placeholder="node";
                }
                button.btn data-variant="outline" type="submit" name="op" value="add-node" { "Add node" }
            }
            fieldset {
                legend { "Draw a link" }
                (end_choice(data, "new.from", "wf-new-from", "From", "(an event of the project)"))
                (end_choice(data, "new.to", "wf-new-to", "To", "(no node)"))
                div.field {
                    label.label for="wf-new-on" { "On the event" }
                    select.select #wf-new-on name="new.on" {
                        option value="" { "(the usual one)" }
                        @for trigger in TRIGGERS { option value=(trigger) { (trigger) } }
                    }
                }
                button.btn data-variant="outline" type="submit" name="op" value="add-link" { "Draw link" }
            }
        }
        p.hint {
            "Select a node or link in the picture to edit it. Drag a node to place it, or move a "
            "focused node with the arrow keys (with Shift, further). To link, drag from the dot "
            "under a node to another node, or press L on a node, go to the other and press Enter. "
            "Double-click the background to add a node. Delete removes the selected one, Escape "
            "cancels, Ctrl+Z and Ctrl+Y undo and redo. Drag the background to pan; zoom with the "
            "buttons, the + and - keys or Ctrl and the wheel. Positions are kept when you save."
        }
    }
}

fn no_agent(problem: &Problem) -> bool {
    problem.path.ends_with(".agent") && problem.message == "unknown agent \"\""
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
    frame_page(
        &data.shell,
        title,
        html! {
            @if let Some(workflow) = &data.saved {
                div.row {
                    (switch(&data.shell, workflow))
                    span.badge data-variant="secondary" { "version " (workflow.version) }
                    a.btn data-variant="outline" href={
                        "/api/v1/projects/" (key) "/workflows/"
                        (encode_component(&workflow.definition.name)) "/template"
                    } download={ (workflow.definition.name) ".workflow.json" } { "Export template" }
                    a.btn data-variant="outline" href={ "/p/" (key) "/workflow-import" } { "Import a template" }
                }
                (pause_state(workflow))
            }
            form #wf-editor.agent-form method="post" action=(action) {
                // The first button is the one Enter presses; it must change nothing.
                button.btn data-variant="outline" type="submit" name="op" value="check" hidden { "Check" }
                div #wf-draft {
                    input type="hidden" name="request_id" value=(data.shell.request_id);
                    input type="hidden" name="version" value=(data.version);
                    input type="hidden" name="base" value=(data.base_text);
                    // Empty until something is moved, so that a save of fields
                    // does not put back positions someone else has changed.
                    input type="hidden" name="layout" value=[data.moved.then(|| {
                        serde_json::to_string(&data.layout).unwrap_or_default()
                    })];
                    div #wf-messages role="status" {
                        // Nothing is wrong yet where an agent was only not chosen.
                        @if !data.problems.is_empty() && data.problems.iter().all(no_agent) {
                            p.hint { "Choose an agent for each node, in its fields, before saving." }
                        } @else if !data.problems.is_empty() {
                            div.wf-problems {
                                h2 { "To correct before it can be saved" }
                                ul {
                                    @for problem in &data.problems {
                                        li { code { (problem.path) } ": " (problem.message) }
                                    }
                                }
                            }
                        } @else if data.shell.error.is_none() {
                            p.hint {
                                "The definition is valid."
                                @if data.unsaved { " It is not saved yet." }
                            }
                        }
                    }
                    section aria-labelledby="wf-picture" {
                        h2 #wf-picture { "Picture" }
                        div.row.wf-view data-wf-view {
                            button.btn data-variant="outline" type="button" data-wf-do="in" { "Zoom in" }
                            button.btn data-variant="outline" type="button" data-wf-do="out" { "Zoom out" }
                            button.btn data-variant="outline" type="button" data-wf-do="fit" { "Fit to view" }
                            button.btn data-variant="outline" type="button" data-wf-do="arrange" { "Automatic layout" }
                            button.btn data-variant="outline" type="button" data-wf-do="undo" disabled { "Undo" }
                            button.btn data-variant="outline" type="button" data-wf-do="redo" disabled { "Redo" }
                            button.btn data-variant="outline" type="button" data-wf-do="link" disabled {
                                "Link from selected"
                            }
                            button.btn.danger data-variant="outline" type="button" data-wf-do="delete" disabled {
                                "Delete selected"
                            }
                        }
                        div.row.wf-view.wf-palette data-wf-view role="group"
                            aria-label="Add a node for an agent" {
                            span { "Add a node:" }
                            @for agent in &data.choices.agents {
                                button.btn data-variant="outline" type="button" data-wf-add=(agent) { "+ " (agent) }
                            }
                        }
                        p.wf-linking role="status" {}
                        @let marked: &[Problem] = if data.problems.iter().all(no_agent) {
                            &[]
                        } else {
                            &data.problems
                        };
                        (canvas(&data.base, &data.layout, marked))
                        (tools(data))
                    }
                    section aria-labelledby="wf-parts" {
                        h2 #wf-parts { "Nodes and links" }
                        @for part in groups(&data.base, &data.choices) {
                            (group(data, &part))
                        }
                    }
                    // Open when the text is what has to be corrected.
                    details.wf-advanced open[data.shell.error.is_some()] {
                        summary { "Advanced: the definition as text" }
                        div.field {
                            label.label for="wf-text" { (label_text("Definition as JSON", true)) }
                            textarea.textarea.json-box #wf-text name="text" rows="20" spellcheck="false" {
                                "\n" (data.text)
                            }
                        }
                    }
                }
                div.row {
                    button.btn data-variant="outline" type="submit" name="op" value="check" { "Check" }
                    button.btn data-variant="primary" type="submit" name="op" value="save" { "Save" }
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
            form.agent-form method="post" action={ "/p/" (key) "/workflow-import" } data-busy {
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
                        "Paste an exported file, or leave the word starter for the template that "
                        "comes with Aurora."
                    }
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
