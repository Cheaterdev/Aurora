//! Markup of the webhooks page (see `webhooks.rs`). Every value is escaped by
//! maud. The URL of a webhook and the start of a receiver's answer are
//! untrusted text; they are only ever shown as text.

use aurora_store::webhooks::{Attempt, DeliveryDetail, Webhook};
use maud::{Markup, html};

use super::time::{ago, utc_iso, utc_text};
use super::view::{Frame, layout};
use super::webhooks::{Draft, Log, PageData};

fn state_chip(state: &str) -> Markup {
    let class = match state {
        "delivered" | "ok" => "chip",
        _ => "chip chip-warn",
    };
    html! { span class=(class) { (state) } }
}

fn when(now: i64, time: i64) -> Markup {
    html! {
        time datetime=(utc_iso(time)) title=(utc_text(time)) { (ago(now, time)) }
    }
}

/// A button in a form of its own, so it works without the script and a
/// repeated post changes nothing.
fn action_form(data: &PageData, action: &str, label: &str, class: &str) -> Markup {
    html! {
        form.switch-form method="post" action=(action) {
            input type="hidden" name="request_id" value=(data.request_id);
            button class=(class) type="submit" { (label) }
        }
    }
}

fn switch(data: &PageData, hook: &Webhook) -> Markup {
    let key = &data.project.key;
    let state = if hook.enabled { "on" } else { "off" };
    let label = format!("Webhook {} is {state}", hook.name);
    html! {
        form.switch-form method="post" action={ "/p/" (key) "/webhooks/" (hook.id) "/toggle" } {
            input type="hidden" name="request_id" value=(data.request_id);
            input type="hidden" name="enabled" value=(if hook.enabled { "no" } else { "yes" });
            button.switch type="submit" role="switch"
                aria-checked=(if hook.enabled { "true" } else { "false" })
                aria-label=(label) {
                span.knob aria-hidden="true" {}
                span.switch-text { (if hook.enabled { "On" } else { "Off" }) }
            }
        }
    }
}

fn kinds_text(kinds: &[String]) -> String {
    kinds.join("\n")
}

fn hook_form(
    data: &PageData,
    action: &str,
    id: &str,
    draft: Option<&Draft>,
    hook: Option<&Webhook>,
    button: &str,
) -> Markup {
    let name = draft
        .map(|d| d.name.clone())
        .or_else(|| hook.map(|h| h.name.clone()))
        .unwrap_or_default();
    let url = draft
        .map(|d| d.url.clone())
        .or_else(|| hook.map(|h| h.url.clone()))
        .unwrap_or_default();
    let kinds = draft
        .map(|d| d.kinds.clone())
        .or_else(|| hook.map(|h| kinds_text(&h.kinds)))
        .unwrap_or_default();
    let enabled = draft.is_none_or(|d| d.enabled);
    html! {
        form.agent-form method="post" action=(action) {
            input type="hidden" name="request_id" value=(data.request_id);
            div.field {
                label for={ (id) "-name" } { "Name" }
                input #{ (id) "-name" } type="text" name="name" value=(name) required maxlength="80";
            }
            div.field {
                label for={ (id) "-url" } { "URL" }
                input #{ (id) "-url" } type="url" name="url" value=(url) required maxlength="2048"
                    placeholder="https://hooks.example.com/aurora" spellcheck="false";
            }
            div.field {
                label for={ (id) "-kinds" } { "Event kinds" }
                textarea #{ (id) "-kinds" } name="kinds" rows="4" required spellcheck="false" maxlength="4000" {
                    "\n" (kinds)
                }
                p.hint {
                    "One per line: an exact kind such as issue.moved, or a family such as issue.* "
                    "or comment.*. Nothing is sent for a kind that is not listed."
                }
            }
            @if hook.is_none() {
                div.field {
                    label {
                        input type="checkbox" name="enabled" value="yes" checked[enabled];
                        " Start turned on"
                    }
                }
            }
            div.row { button.primary type="submit" { (button) } }
        }
    }
}

fn hook_card(data: &PageData, hook: &Webhook) -> Markup {
    let key = &data.project.key;
    let drafted: Option<&Draft> = data
        .draft
        .as_ref()
        .filter(|draft| draft.hook == Some(hook.id));
    let viewing = data.log.as_ref().is_some_and(|log| log.hook.id == hook.id);
    html! {
        li.rule-card data-webhook-id=(hook.id) data-enabled=(hook.enabled) {
            div.rule-head {
                h3.rule-name { (hook.name) }
                @if data.manage {
                    (switch(data, hook))
                } @else {
                    (state_chip(if hook.enabled { "delivered" } else { "off" }))
                }
            }
            p.rule-meta.url-line { (hook.url) }
            p.rule-meta {
                @for kind in &hook.kinds {
                    span.chip { (kind) }
                    " "
                }
            }
            p.rule-meta {
                (hook.pending) " waiting · last try: "
                @if let Some(last) = hook.last_attempt {
                    (when(data.now, last))
                } @else {
                    span.hint { "never" }
                }
            }
            @if let Some(reason) = &hook.disabled_reason {
                p.form-error role="status" { "Switched off by the server: " (reason) }
            }
            div.row {
                a.button href={ "/p/" (key) "/webhooks?hook=" (hook.id) } aria-current=[viewing.then_some("true")] {
                    "Delivery log"
                }
                @if data.manage {
                    (action_form(
                        data,
                        &format!("/p/{key}/webhooks/{}/ping", hook.id),
                        "Ping",
                        "",
                    ))
                }
            }
            @if data.manage {
                details.rule-edit open[drafted.is_some()] {
                    summary { "Edit" }
                    (hook_form(
                        data,
                        &format!("/p/{key}/webhooks/{}/save", hook.id),
                        &format!("hook-{}", hook.id),
                        drafted,
                        Some(hook),
                        "Save webhook",
                    ))
                }
            }
        }
    }
}

fn attempt_row(data: &PageData, attempt: &Attempt) -> Markup {
    html! {
        tr data-outcome=(attempt.outcome) {
            td { (attempt.attempt) }
            td { (when(data.now, attempt.time)) }
            td { (state_chip(&attempt.outcome)) }
            td {
                @if let Some(status) = attempt.status { (status) } @else { "-" }
            }
            td { (attempt.duration_ms) " ms" }
            td.wrap-text {
                @if !attempt.error.is_empty() { (attempt.error) }
                @if !attempt.response.is_empty() {
                    @if !attempt.error.is_empty() { " · " }
                    code { (attempt.response) }
                }
            }
        }
    }
}

fn delivery_row(data: &PageData, log: &Log, detail: &DeliveryDetail) -> Markup {
    let key = &data.project.key;
    let delivery = &detail.delivery;
    html! {
        li.rule-card data-delivery-id=(delivery.id) data-state=(delivery.state) {
            div.rule-head {
                h3.rule-name { (delivery.kind) " " span.hint { "#" (delivery.id) " · event " (delivery.event_id) } }
                (state_chip(&delivery.state))
            }
            p.rule-meta {
                (delivery.attempts) @if delivery.attempts == 1 { " try" } @else { " tries" }
                " · made " (when(data.now, delivery.created))
                @if let Some(next) = delivery.next_attempt {
                    @if delivery.state == "pending" { " · next try " (when(data.now, next)) }
                }
            }
            details.rule-edit {
                summary { "Tries" }
                @if detail.attempt_log.is_empty() {
                    p.empty { "Not tried yet." }
                } @else {
                    div.table-wrap {
                        table.ctx-table {
                            caption.sr-only { "Every try of this delivery" }
                            thead {
                                tr {
                                    th scope="col" { "Try" }
                                    th scope="col" { "When" }
                                    th scope="col" { "Outcome" }
                                    th scope="col" { "Status" }
                                    th scope="col" { "Took" }
                                    th scope="col" { "Answer or error" }
                                }
                            }
                            tbody {
                                @for attempt in &detail.attempt_log {
                                    (attempt_row(data, attempt))
                                }
                            }
                        }
                    }
                }
            }
            @if data.manage && delivery.state != "pending" {
                (action_form(
                    data,
                    &format!(
                        "/p/{key}/webhooks/{}/deliveries/{}/redeliver",
                        log.hook.id, delivery.id
                    ),
                    "Redeliver",
                    "",
                ))
            }
        }
    }
}

fn log_section(data: &PageData, log: &Log) -> Markup {
    let key = &data.project.key;
    html! {
        section aria-labelledby="log-heading" {
            h2 #log-heading { "Delivery log of " (log.hook.name) }
            @if log.deliveries.is_empty() {
                p.empty { "Nothing has been sent yet." }
            } @else {
                ul.rule-list {
                    @for detail in &log.deliveries {
                        (delivery_row(data, log, detail))
                    }
                }
                @if let Some(before) = log.older {
                    p {
                        a href={ "/p/" (key) "/webhooks?hook=" (log.hook.id) "&before=" (before) } {
                            "Older deliveries"
                        }
                    }
                }
            }
        }
    }
}

pub fn page(data: &PageData) -> Markup {
    let key = &data.project.key;
    let title = format!("Webhooks of {key}");
    let mut frame = Frame::new(&title, "webhooks");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    let new_draft = data.draft.as_ref().filter(|draft| draft.hook.is_none());
    layout(
        &frame,
        html! {
            article.page {
                nav.crumbs aria-label="Breadcrumb" {
                    a href={ "/p/" (key) } { (data.project.name) }
                    " / "
                    span { "Webhooks" }
                }
                div.issue-head { h1 { "Webhooks" } }
                p.hint {
                    "A webhook sends the events of this project to a URL you run. Each delivery is "
                    "signed, a failed one is tried again with growing waits, and the log shows every "
                    "try. A webhook that is turned on sends what happens from then on."
                }
                @if let Some(fresh) = &data.fresh {
                    div.secret-box role="alert" {
                        p {
                            "Webhook " strong { (fresh.name) } " was created. This is its signing secret. "
                            strong { "It is shown only now" } ": copy it where the receiver can read it."
                        }
                        p { code.secret { (fresh.secret) } }
                    }
                }
                @if let Some(text) = data.notice {
                    p.field-msg.saved role="status" { (text) }
                }
                @if let Some(text) = &data.error {
                    p.form-error role="alert" { (text) }
                }
                section aria-labelledby="hooks-heading" {
                    h2 #hooks-heading { "Webhooks" }
                    @if data.hooks.is_empty() {
                        p.empty { "No webhooks yet." @if data.manage { " Create one below." } }
                    } @else {
                        ul.rule-list {
                            @for hook in &data.hooks {
                                (hook_card(data, hook))
                            }
                        }
                    }
                }
                @if data.manage {
                    section aria-labelledby="new-heading" {
                        h2 #new-heading { "New webhook" }
                        details.rule-edit open[new_draft.is_some()] {
                            summary { "Create a webhook" }
                            (hook_form(
                                data,
                                &format!("/p/{key}/webhooks/new"),
                                "hook-new",
                                new_draft,
                                None,
                                "Create webhook",
                            ))
                        }
                    }
                } @else {
                    p.hint { "Only the owner can create or change webhooks." }
                }
                @if let Some(log) = &data.log {
                    (log_section(data, log))
                } @else if !data.hooks.is_empty() {
                    p.hint { "Choose Delivery log on a webhook to see what was sent to it." }
                }
            }
        },
    )
}
