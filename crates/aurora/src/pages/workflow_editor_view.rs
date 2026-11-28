//! Markup of the workflow pages (see `workflow_editor.rs`). Every value is
//! escaped by maud.

use aurora_store::workflows::Workflow;
use maud::{Markup, html};

use super::encode_component;
use super::forms::{flash, label_text};
use super::time::{utc_iso, utc_text};
use super::view::{Frame, layout};
use super::workflow_canvas::canvas;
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
                nav.crumbs aria-label="Breadcrumb" {
                    a href={ "/p/" (key) } { (shell.project.name) }
                    " / "
                    a href={ "/p/" (key) "/workflows" } { "Workflows" }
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
                a href={ "/p/" (key) "/workflow-new" } { "New workflow" }
                a href={ "/p/" (key) "/workflow-import" } { "Import a template" }
            }
            @if data.workflows.is_empty() {
                p.empty { "No workflows yet." }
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
            label for=(id) { (label_text(field.label, field.kind == Kind::Required)) }
            @if field.kind == Kind::Flag {
                select #(id) name=(name) {
                    option value="no" selected[value != "yes"] { "No" }
                    option value="yes" selected[value == "yes"] { "Yes" }
                }
            } @else if !field.choices.is_empty() {
                select #(id) name=(name) {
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
                textarea #(id) name=(name) rows="3" aria-describedby=[described] { "\n" (value) }
            } @else {
                input #(id) type="text" name=(name) value=(value) aria-describedby=[described];
            }
            @if let Some(help) = &help { p.hint id=(help_id) { (help) } }
        }
    }
}

fn group(data: &EditorData, group: &Group) -> Markup {
    html! {
        details.rule-edit.wf-group id=(group.id) {
            summary { (group.title) }
            div.wf-fields {
                @for field in &group.fields { (control(data, field)) }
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
    frame_page(
        &data.shell,
        title,
        html! {
            @if let Some(workflow) = &data.saved {
                div.row {
                    (switch(&data.shell, workflow))
                    span.chip { "version " (workflow.version) }
                    a href={
                        "/api/v1/projects/" (key) "/workflows/"
                        (encode_component(&workflow.definition.name)) "/template"
                    } download={ (workflow.definition.name) ".workflow.json" } { "Export template" }
                    a href={ "/p/" (key) "/workflow-import" } { "Import a template" }
                }
                (pause_state(workflow))
            }
            form #wf-editor.agent-form method="post" action=(action) {
                div #wf-draft {
                    input type="hidden" name="request_id" value=(data.shell.request_id);
                    input type="hidden" name="version" value=(data.version);
                    input type="hidden" name="base" value=(data.base_text);
                    div #wf-messages role="status" {
                        @if !data.problems.is_empty() {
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
                        (canvas(&data.base))
                    }
                    section aria-labelledby="wf-parts" {
                        h2 #wf-parts { "Nodes and links" }
                        @for part in groups(&data.base, &data.choices) {
                            (group(data, &part))
                        }
                    }
                    section aria-labelledby="wf-text-heading" {
                        h2 #wf-text-heading { "Text" }
                        div.field {
                            label for="wf-text" { (label_text("Definition as JSON", true)) }
                            textarea.json-box #wf-text name="text" rows="20" spellcheck="false" {
                                "\n" (data.text)
                            }
                        }
                    }
                }
                div.row {
                    button type="submit" name="op" value="check" { "Check" }
                    button.primary type="submit" name="op" value="save" { "Save" }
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
                    label for="wf-template" { (label_text("Template file", true)) }
                    textarea.json-box #wf-template name="template" rows="12" spellcheck="false" required {
                        "\n" (form.template)
                    }
                    p.hint {
                        "Paste an exported file, or leave the word starter for the template that "
                        "comes with Aurora."
                    }
                }
                div.field {
                    label for="wf-roles" { (label_text("Agent for each role", false)) }
                    textarea #wf-roles name="roles" rows="7" spellcheck="false" {
                        "\n" (form.roles)
                    }
                    p.hint {
                        "One per line: Role = agent name. Importing with a role missing names the "
                        "roles and the agents."
                    }
                }
                div.field {
                    label for="wf-name" { (label_text("Name", false)) }
                    input #wf-name type="text" name="name" value=(form.name) maxlength="80";
                }
                div.field {
                    label for="wf-plan" { (label_text("Plan document id, if asked for", false)) }
                    input #wf-plan type="text" name="plan_document" value=(form.plan_document)
                        inputmode="numeric";
                }
                div.row {
                    button.primary type="submit" {
                        @if data.offer.is_some() { "Apply the update" } @else { "Import" }
                    }
                }
            }
        },
    )
}
