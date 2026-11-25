//! Markup of the automations page (see `automations.rs`). Every value is
//! escaped by maud; the JSON a person types is shown only inside a textarea.

use aurora_store::automations::{Firing, Rule};
use maud::{Markup, html};

use super::automations::{Draft, PageData, rule_text};
use super::forms::{FieldError, error_summary, field_error, flash, label_text};
use super::time::{ago, utc_iso, utc_text};
use super::view::{Frame, layout};

fn outcome_chip(outcome: &str) -> Markup {
    let class = match outcome {
        "fired" => "chip",
        _ => "chip chip-warn",
    };
    html! { span class=(class) { (outcome) } }
}

fn when(now: i64, time: i64) -> Markup {
    html! {
        time datetime=(utc_iso(time)) title=(utc_text(time)) { (ago(now, time)) }
    }
}

/// The on/off switch: a button in a form of its own, so it works without the
/// script and a repeated post changes nothing.
fn switch(data: &PageData, rule: &Rule) -> Markup {
    let key = &data.project.key;
    html! {
        form.switch-form method="post" action={ "/p/" (key) "/automations/" (rule.id) "/toggle" } data-busy {
            input type="hidden" name="request_id" value=(data.request_id);
            input type="hidden" name="enabled" value=(if rule.enabled { "no" } else { "yes" });
            button.switch type="submit" role="switch"
                aria-checked=(if rule.enabled { "true" } else { "false" })
                aria-label={ "Rule " (rule.name) " is " (if rule.enabled { "on" } else { "off" }) } {
                span.knob aria-hidden="true" {}
                span.switch-text { (if rule.enabled { "On" } else { "Off" }) }
            }
        }
    }
}

fn json_form(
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
        form.agent-form method="post" action=(action) data-busy="Saving\u{2026}" {
            input type="hidden" name="request_id" value=(data.request_id);
            div.field {
                label for=(id) { (label_text("Rule as JSON", true)) }
                // The newline first: a browser drops one at the start of a textarea.
                textarea.json-box #(id) name="json" rows="14" spellcheck="false" maxlength="20000"
                    required
                    aria-invalid=[error.map(|_| "true")]
                    aria-describedby=[error.map(|_| describedby.as_str())] {
                    "\n" (text)
                }
                (field_error(id, error))
                p.hint { (hint) }
            }
            div.row { button.primary type="submit" { (button) } }
        }
    }
}

fn rule_card(data: &PageData, rule: &Rule) -> Markup {
    let key = &data.project.key;
    let drafted: Option<&Draft> = data
        .draft
        .as_ref()
        .filter(|draft| draft.rule == Some(rule.id));
    let text = drafted.map_or_else(|| rule_text(rule), |draft| draft.text.clone());
    html! {
        li.rule-card data-rule-id=(rule.id) data-enabled=(rule.enabled) {
            div.rule-head {
                h3.rule-name { (rule.name) }
                (switch(data, rule))
            }
            p.rule-meta {
                span.chip { (rule.trigger.event) }
                " "
                (rule.actions.len()) @if rule.actions.len() == 1 { " action" } @else { " actions" }
                " · last firing: "
                @if let Some(last) = &rule.last_firing {
                    (when(data.now, last.time)) " " (outcome_chip(&last.outcome))
                } @else {
                    span.hint { "never" }
                }
            }
            details.rule-edit open[drafted.is_some()] {
                summary { "Edit" }
                (json_form(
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
    layout(
        &frame,
        html! {
            article.page {
                nav.crumbs aria-label="Breadcrumb" {
                    a href={ "/p/" (key) } { (data.project.name) }
                    " / "
                    span { "Automations" }
                }
                div.issue-head { h1 { "Automations" } }
                p.hint {
                    "When something happens, and a condition holds, do something. A rule that is "
                    "turned on reacts to events from then on; it is not applied to what already "
                    "happened."
                }
                @if let (Some(draft), Some(text)) = (&data.draft, &data.error) {
                    @let id = draft.rule.map_or_else(|| "rule-json-new".to_string(), |rule| format!("rule-json-{rule}"));
                    (error_summary(&[FieldError { id: &id, label: "Rule as JSON", message: text }]))
                    (flash(data.notice, None))
                } @else {
                    (flash(data.notice, data.error.as_deref()))
                }
                section aria-labelledby="rules-heading" {
                    h2 #rules-heading { "Rules" }
                    @if data.rules.is_empty() {
                        p.empty { "No rules yet. " a href="#new-heading" { "Create the first rule" } "." }
                    } @else {
                        ul.rule-list {
                            @for rule in &data.rules {
                                (rule_card(data, rule))
                            }
                        }
                    }
                }
                section aria-labelledby="new-heading" {
                    h2 #new-heading { "New rule" }
                    details.rule-edit open[new_draft.is_some()] {
                        summary { "Create a rule" }
                        (json_form(
                            &format!("/p/{key}/automations/new"),
                            data,
                            new_text,
                            "rule-json-new",
                            "Create rule",
                            "trigger is an event such as issue.moved or run.finished; condition is {} \
                             or all/any/not over {field, op, value}; actions is a list of up to 5.",
                            new_draft.and(data.error.as_deref()),
                        ))
                    }
                }
                section aria-labelledby="log-heading" {
                    h2 #log-heading { "Firing log" }
                    @if data.firings.is_empty() {
                        p.empty { "Nothing has fired yet." }
                    } @else {
                        div.table-wrap {
                            table.ctx-table {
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
                            p { a href={ "/p/" (key) "/automations?before=" (before) } { "Older firings" } }
                        }
                    }
                }
            }
        },
    )
}
