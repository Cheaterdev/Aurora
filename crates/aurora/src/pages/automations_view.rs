//! Markup of the automations page (see `automations.rs`). Every value is
//! escaped by maud; the JSON a person types is shown only inside a textarea.

use aurora_store::automations::{Firing, Rule};
use maud::{Markup, html};

use super::automations::{Draft, PageData, rule_text};
use super::forms::{FieldError, error_summary, field_error, flash, label_text};
use super::listing;
use super::shell;
use super::time::{ago, utc_iso, utc_text};
use super::view::{Frame, layout};

fn outcome_chip(outcome: &str) -> Markup {
    let variant = match outcome {
        "fired" => "secondary",
        _ => "destructive",
    };
    html! { span.badge data-variant=(variant) data-outcome=(outcome) { (outcome) } }
}

fn when(now: i64, time: i64) -> Markup {
    html! {
        time datetime=(utc_iso(time)) title=(utc_text(time)) { (ago(now, time)) }
    }
}

/// The library's switch in a form of its own; the script sends the form when
/// it is flipped, and a repeated post changes nothing.
fn switch(data: &PageData, rule: &Rule) -> Markup {
    let key = &data.project.key;
    let id = format!("rule-switch-{}", rule.id);
    html! {
        form.switch-form method="post" action={ "/p/" (key) "/automations/" (rule.id) "/toggle" } data-busy {
            input type="hidden" name="request_id" value=(data.request_id);
            input type="hidden" name="enabled" value=(if rule.enabled { "no" } else { "yes" });
            label.sr-only for=(id) { "Rule " (rule.name) " is on" }
            input.input #(id) type="checkbox" role="switch" checked[rule.enabled] data-submit-on-change;
        }
    }
}

const NEW_HINT: &str = "trigger is an event such as issue.moved, run.finished or \
                        initiative.completed; condition is {} or all/any/not over \
                        {field, op, value}; actions is a list of up to 5. On \
                        initiative.completed, start with create_card {title, column_id}: \
                        the actions after it work on that card.";

/// The JSON editor of a rule, in a sheet: `id` names the sheet, its form and
/// its textarea. A refused form comes back with the sheet open.
#[allow(clippy::too_many_arguments)]
fn json_sheet(
    sheet: &str,
    title: &str,
    action: &str,
    data: &PageData,
    text: &str,
    id: &str,
    button: &str,
    hint: &str,
    error: Option<&str>,
) -> Markup {
    let describedby = format!("{id}-error");
    html! {
        dialog.sheet id=(sheet) data-side="right" aria-labelledby={ (sheet) "-title" }
            aria-describedby={ (sheet) "-about" } data-open-on-load[error.is_some()] {
            form method="post" action=(action) data-busy="Saving\u{2026}" {
                (listing::dialog_parts(sheet, title, hint, html! {
                    section {
                        input type="hidden" name="request_id" value=(data.request_id);
                        div.field {
                            label for=(id) { (label_text("Rule as JSON", true)) }
                            // The newline first: a browser drops one at the start of a textarea.
                            textarea.textarea.json-box #(id) name="json" rows="18" spellcheck="false" maxlength="20000"
                                required
                                aria-invalid=[error.map(|_| "true")]
                                aria-describedby=[error.map(|_| describedby.as_str())] {
                                "\n" (text)
                            }
                            (field_error(id, error))
                        }
                    }
                    footer {
                        (listing::cancel())
                        button.btn data-variant="primary" type="submit" { (button) }
                    }
                }))
            }
        }
    }
}

/// "always", or that a condition is checked.
fn condition_text(rule: &Rule) -> &'static str {
    let empty = rule.condition.is_null()
        || rule
            .condition
            .as_object()
            .is_some_and(serde_json::Map::is_empty);
    if empty {
        "always"
    } else {
        "if its condition holds"
    }
}

fn rule_row(data: &PageData, rule: &Rule) -> Markup {
    let key = &data.project.key;
    let drafted: Option<&Draft> = data
        .draft
        .as_ref()
        .filter(|draft| draft.rule == Some(rule.id));
    let text = drafted.map_or_else(|| rule_text(rule), |draft| draft.text.clone());
    let sheet = format!("rule-sheet-{}", rule.id);
    html! {
        article.item.rule-row data-variant="outline" role="listitem" data-rule-id=(rule.id)
            data-enabled=(rule.enabled) data-on=(rule.enabled)
            data-filter=(format!("{} {}", rule.name, rule.trigger.event).to_lowercase()) {
            figure { (listing::tile(if rule.enabled { 2 } else { 6 }, listing::ICON_ZAP)) }
            section {
                h2 { (rule.name) }
                p.meta.rule-line {
                    span { "When " code { (rule.trigger.event) } }
                    span { (condition_text(rule)) }
                    span { (listing::count(rule.actions.len(), "action", "actions")) }
                    span {
                        @if let Some(last) = &rule.last_firing {
                            "last fired " (when(data.now, last.time)) " " (outcome_chip(&last.outcome))
                        } @else {
                            "never fired"
                        }
                    }
                }
            }
            aside {
                (switch(data, rule))
                (listing::menu(&format!("rule-menu-{}", rule.id), &rule.name, html! {
                    button role="menuitem" type="button" data-action="open-dialog" data-dialog=(sheet) {
                        (shell::icon(listing::ICON_EDIT)) "Edit"
                    }
                    hr role="separator";
                    button.danger-item role="menuitem" type="button" data-action="delete-rule"
                        data-rule-id=(rule.id) data-name=(rule.name) {
                        (shell::icon(listing::ICON_TRASH)) "Delete"
                    }
                }))
            }
            (json_sheet(
                &sheet,
                &rule.name,
                &format!("/p/{key}/automations/{}/save", rule.id),
                data,
                &text,
                &format!("rule-json-{}", rule.id),
                "Save rule",
                "Only the fields you keep change: name, trigger, condition and actions.",
                drafted.and(data.error.as_deref()),
            ))
        }
    }
}

fn tab(id: &str, name: Markup, first: bool) -> Markup {
    html! {
        button type="button" role="tab" id={ "tab-" (id) } aria-controls={ "panel-" (id) }
            aria-selected=(first.to_string()) tabindex=(if first { "0" } else { "-1" }) { (name) }
    }
}

fn firing_row(data: &PageData, firing: &Firing) -> Markup {
    html! {
        tr data-firing-id=(firing.id) data-outcome=(firing.outcome) {
            td { (when(data.now, firing.time)) }
            th scope="row" { (firing.rule_name) }
            td { (outcome_chip(&firing.outcome)) }
            td { (firing.reason) }
            td { "event " (firing.event_id) }
            td { (firing.depth) }
        }
    }
}

pub fn page(data: &PageData) -> Markup {
    let key = &data.project.key;
    let title = format!("Automations of {key}");
    let mut frame = Frame::new(&title, "automations");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    let new_draft = data.draft.as_ref().filter(|draft| draft.rule.is_none());
    let new_text = new_draft.map_or(data.new_text, |draft| draft.text.as_str());
    let on = data.rules.iter().filter(|rule| rule.enabled).count();
    let summary = Some(html! {
        @if data.rules.is_empty() {
            "No rules yet."
        } @else {
            (listing::count(data.rules.len(), "rule", "rules")) " · " (on) " on"
        }
    });
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.automations-page #list-page {
                (listing::head("Automations", summary, html! {
                    @if !data.rules.is_empty() {
                        (listing::filter("Filter rules", "Filter rules by name or event"))
                    }
                }))
                (listing::about(
                    "When something happens, and a condition holds, do something",
                    html! {
                        "A rule that is turned on reacts to events from then on; it is not applied to "
                        "what already happened."
                    },
                ))
                @if let (Some(draft), Some(text)) = (&data.draft, &data.error) {
                    @let id = draft.rule.map_or_else(|| "rule-json-new".to_string(), |rule| format!("rule-json-{rule}"));
                    (error_summary(&[FieldError { id: &id, label: "Rule as JSON", message: text }]))
                    (flash(data.notice, None))
                } @else {
                    (flash(data.notice, data.error.as_deref()))
                }
                div.tabs #automation-tabs {
                    nav role="tablist" aria-orientation="horizontal" data-variant="line" {
                        (tab("rules", html! { "Rules " span.badge data-variant="secondary" { (data.rules.len()) } }, true))
                        (tab("log", html! { "Firing log" }, false))
                    }
                    div role="tabpanel" id="panel-rules" aria-labelledby="tab-rules" tabindex="-1" {
                        div.item-group.rule-list role="list" {
                            @for rule in &data.rules { (rule_row(data, rule)) }
                            (listing::new_row("rule-sheet-new", "New rule", "An event, a condition and up to 5 actions."))
                        }
                        (listing::none_found("rule", "Filter by a rule's name or its event."))
                    }
                    div role="tabpanel" id="panel-log" aria-labelledby="tab-log" tabindex="-1" hidden {
                    @if data.firings.is_empty() {
                        div.empty {
                            header {
                                figure { (shell::icon(listing::ICON_LOG)) }
                                h2 { "No firings" }
                                p { "Nothing has fired yet. What the rules do shows here, newest first." }
                            }
                        }
                    } @else {
                        div.table-container {
                            table.table {
                                caption.sr-only { "What the rules did, newest first" }
                                thead {
                                    tr {
                                        th scope="col" { "When" }
                                        th scope="col" { "Rule" }
                                        th scope="col" { "Outcome" }
                                        th scope="col" { "Reason" }
                                        th scope="col" { "Triggered by" }
                                        th scope="col" { "Chain depth" }
                                    }
                                }
                                tbody {
                                    @for firing in &data.firings {
                                        (firing_row(data, firing))
                                    }
                                }
                            }
                        }
                        @if let Some(before) = data.older {
                            p.older {
                                a.btn data-variant="outline" data-size="sm"
                                    href={ "/p/" (key) "/automations?before=" (before) "#log" } { "Older firings" }
                            }
                        }
                    }
                    }
                }
                (json_sheet(
                    "rule-sheet-new",
                    "New rule",
                    &format!("/p/{key}/automations/new"),
                    data,
                    new_text,
                    "rule-json-new",
                    "Create rule",
                    NEW_HINT,
                    new_draft.and(data.error.as_deref()),
                ))
            }
        },
    )
}
