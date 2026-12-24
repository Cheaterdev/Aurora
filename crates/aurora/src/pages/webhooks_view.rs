//! Markup of the webhooks page (see `webhooks.rs`). Every value is escaped by
//! maud. The URL of a webhook and the start of a receiver's answer are
//! untrusted text; they are only ever shown as text.

use aurora_store::webhooks::{Attempt, DeliveryDetail, Webhook, WorkflowUse};
use maud::{Markup, html};

use super::forms::{FieldError, error_summary, field_error, field_of, flash, label_text};
use super::time::{ago, utc_iso, utc_text};
use super::view::{Frame, layout};
use super::webhooks::{Draft, Log, PageData};
use super::{encode_component, listing, project_contexts, shell};

/// The form fields and the word a refusal uses for each, for placing its message.
const HOOK_FIELDS: [(&str, &str); 3] = [("name", "name"), ("url", "url"), ("kinds", "kind")];

fn state_chip(state: &str) -> Markup {
    let variant = match state {
        "delivered" | "ok" => "secondary",
        "pending" => "outline",
        _ => "destructive",
    };
    html! { span.badge data-variant=(variant) { (state) } }
}

/// The families the dialog offers as toggles; anything else is typed as an exact kind.
const FAMILIES: [&str; 6] = [
    "issue.*",
    "comment.*",
    "run.*",
    "document.*",
    "initiative.*",
    "idea.*",
];

fn when(now: i64, time: i64) -> Markup {
    html! {
        time datetime=(utc_iso(time)) title=(utc_text(time)) { (ago(now, time)) }
    }
}

/// A button in a form of its own, so it works without the script and a
/// repeated post changes nothing.
fn action_form(data: &PageData, action: &str, label: &str, class: &str) -> Markup {
    html! {
        form.switch-form method="post" action=(action) data-busy="Working\u{2026}" {
            input type="hidden" name="request_id" value=(data.request_id);
            button class=(class) type="submit" { (label) }
        }
    }
}

/// The library's switch in a form of its own; the script sends the form when
/// it is flipped.
fn switch(data: &PageData, hook: &Webhook) -> Markup {
    let key = &data.project.key;
    let id = format!("hook-switch-{}", hook.id);
    html! {
        form.switch-form method="post" action={ "/p/" (key) "/settings/webhooks/" (hook.id) "/toggle" } data-busy {
            input type="hidden" name="request_id" value=(data.request_id);
            input type="hidden" name="enabled" value=(if hook.enabled { "no" } else { "yes" });
            label.sr-only for=(id) { "Webhook " (hook.name) " is on" }
            input.input #(id) type="checkbox" role="switch" checked[hook.enabled] data-submit-on-change;
        }
    }
}

/// The kinds a hook has, split into the offered families and the rest.
fn split_kinds(kinds: &str) -> (Vec<String>, String) {
    let mut families = Vec::new();
    let mut rest = Vec::new();
    for kind in kinds
        .split(['\n', ',', ' '])
        .map(str::trim)
        .filter(|kind| !kind.is_empty())
    {
        if FAMILIES.contains(&kind) {
            families.push(kind.to_string());
        } else {
            rest.push(kind);
        }
    }
    (families, rest.join(", "))
}

/// The form inside a dialog: name, URL, the event families as toggles and a
/// line for exact kinds. The script joins them into the `kinds` the server reads.
fn hook_form(
    data: &PageData,
    action: &str,
    id: &str,
    draft: Option<&Draft>,
    hook: Option<&Webhook>,
    button: &str,
    error: Option<&str>,
) -> Markup {
    let bad = error.and_then(|text| field_of(text, &HOOK_FIELDS));
    let message_for = |field: &str| error.filter(|_| bad == Some(field));
    let invalid = |field: &str| message_for(field).map(|_| "true");
    let described = |field: &str| message_for(field).map(|_| format!("{id}-{field}-error"));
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
        .or_else(|| hook.map(|h| h.kinds.join("\n")))
        .unwrap_or_else(|| "issue.*".to_string());
    let (families, exact) = split_kinds(&kinds);
    let enabled = draft.is_none_or(|d| d.enabled);
    let (title, about) = match hook {
        Some(hook) => (
            format!("Edit {}", hook.name),
            "Changes apply to what happens from now on.",
        ),
        None => (
            "New webhook".to_string(),
            "Deliveries are signed with a secret shown once, after creating.",
        ),
    };
    html! {
        form.hook-form method="post" action=(action) data-busy="Saving\u{2026}" {
            (listing::dialog_parts(id, &title, about, html! {
                section {
                    input type="hidden" name="request_id" value=(data.request_id);
                    div.field {
                        label for={ (id) "-name" } { (label_text("Name", true)) }
                        input.input #{ (id) "-name" } type="text" name="name" value=(name) required maxlength="80"
                            placeholder="CI notifier" autocomplete="off"
                            aria-invalid=[invalid("name")] aria-describedby=[described("name")];
                        (field_error(&format!("{id}-name"), message_for("name")))
                        @if hook.is_some_and(|h| !uses(data, h).is_empty()) {
                            p.hint { "Workflows find it by name: under a new name they no longer send to it." }
                        }
                    }
                    div.field {
                        label for={ (id) "-url" } { (label_text("URL", true)) }
                        input.input.mono #{ (id) "-url" } type="url" name="url" value=(url) required maxlength="2048"
                            placeholder="https://hooks.example.com/aurora" spellcheck="false"
                            aria-invalid=[invalid("url")] aria-describedby=[described("url")];
                        (field_error(&format!("{id}-url"), message_for("url")))
                    }
                    fieldset.field {
                        legend { (label_text("Events", false)) }
                        p.hint { "None: only workflows send to it." }
                        div.chips {
                            @for family in FAMILIES {
                                label {
                                    input type="checkbox" data-family=(family)
                                        checked[families.iter().any(|f| f == family)];
                                    (family)
                                }
                            }
                        }
                        input.input.mono #{ (id) "-kinds" } type="text" data-exact-kinds value=(exact)
                            maxlength="4000" spellcheck="false" autocomplete="off"
                            aria-label="Exact event kinds"
                            placeholder="Exact kinds too, such as run.finished, separated by commas"
                            aria-invalid=[invalid("kinds")] aria-describedby=[described("kinds")];
                        input type="hidden" name="kinds" value=(kinds);
                        (field_error(&format!("{id}-kinds"), message_for("kinds")))
                    }
                }
                footer {
                    @if hook.is_none() {
                        label.footer-switch {
                            input.input type="checkbox" role="switch" name="enabled" value="yes" checked[enabled];
                            "Start turned on"
                        }
                    }
                    (listing::cancel())
                    button.btn data-variant="primary" type="submit" { (button) }
                }
            }))
        }
    }
}

/// The workflows that send to this webhook.
fn uses<'a>(data: &'a PageData, hook: &Webhook) -> &'a [WorkflowUse] {
    data.used
        .get(&hook.name.to_ascii_lowercase())
        .map_or(&[], Vec::as_slice)
}

fn used_line(data: &PageData, hook: &Webhook) -> Markup {
    let key = &data.project.key;
    let uses = uses(data, hook);
    html! {
        @if !uses.is_empty() {
            p.meta.used-by {
                "Used by "
                @for (i, used) in uses.iter().enumerate() {
                    @if i > 0 { ", " }
                    a href={ "/p/" (key) "/workflows/" (encode_component(&used.name)) } { (used.name) }
                    @if !used.enabled { " (off)" }
                }
            }
        }
    }
}

/// The names the question before a deletion lists; `None` when nothing uses it.
fn used_names(data: &PageData, hook: &Webhook) -> Option<String> {
    let names: Vec<&str> = uses(data, hook)
        .iter()
        .map(|used| used.name.as_str())
        .collect();
    (!names.is_empty()).then(|| names.join(", "))
}

/// A new secret is asked for in a dialog of its own: the old one stops working.
fn rotate_dialog(data: &PageData, hook: &Webhook) -> Markup {
    let key = &data.project.key;
    let id = format!("hook-rotate-{}", hook.id);
    listing::dialog(
        &id,
        false,
        html! {
            form method="post" action={ "/p/" (key) "/settings/webhooks/" (hook.id) "/rotate" } data-busy="Working\u{2026}" {
                (listing::dialog_parts(
                    &id,
                    &format!("New secret for {}", hook.name),
                    "The old secret stops working at once; give the receiver the new one.",
                    html! {
                        input type="hidden" name="request_id" value=(data.request_id);
                        footer {
                            (listing::cancel())
                            button.btn data-variant="destructive" type="submit" { "Make a new secret" }
                        }
                    },
                ))
            }
        },
    )
}

fn hook_row(data: &PageData, hook: &Webhook) -> Markup {
    let key = &data.project.key;
    let drafted: Option<&Draft> = data
        .draft
        .as_ref()
        .filter(|draft| draft.hook == Some(hook.id));
    let dialog = format!("hook-{}", hook.id);
    let switched_off = hook.disabled_reason.is_some();
    html! {
        article.item.hook-row data-variant="outline" role="listitem" data-webhook-id=(hook.id)
            data-enabled=(hook.enabled) data-on=(hook.enabled)
            data-filter=(format!("{} {}", hook.name, hook.url).to_lowercase()) {
            figure {
                (listing::tile(if switched_off { 3 } else if hook.enabled { 0 } else { 6 }, listing::ICON_HOOK))
            }
            section {
                h2 {
                    (hook.name)
                    @if switched_off {
                        span.badge data-variant="destructive" { (shell::icon(listing::ICON_WARN)) "Switched off by the server" }
                    } @else if let Some(last) = hook.last_attempt {
                        span.badge data-variant="secondary" { "last try " (when(data.now, last)) }
                    }
                }
                p.url { (hook.url) }
                p.kinds {
                    @for kind in &hook.kinds { span.badge data-variant="outline" { (kind) } }
                    @if hook.kinds.is_empty() { span.badge data-variant="outline" { "workflows only" } }
                }
                (used_line(data, hook))
                @if let Some(reason) = &hook.disabled_reason {
                    p.meta role="status" { (reason) " Fix it, then turn it on." }
                }
            }
            aside {
                span.meta { (hook.pending) " waiting" }
                @if data.manage {
                    (switch(data, hook))
                } @else {
                    (state_chip(if hook.enabled { "on" } else { "off" }))
                }
                (listing::menu(&format!("hook-menu-{}", hook.id), &hook.name, html! {
                    a role="menuitem" href={ "/p/" (key) "/settings/webhooks?hook=" (hook.id) } {
                        (shell::icon(listing::ICON_LOG)) "Delivery log"
                    }
                    @if data.manage {
                        form.menu-form method="post" action={ "/p/" (key) "/settings/webhooks/" (hook.id) "/ping" } data-busy="Working\u{2026}" {
                            input type="hidden" name="request_id" value=(data.request_id);
                            button role="menuitem" type="submit" { (shell::icon(listing::ICON_SEND)) "Ping" }
                        }
                        button role="menuitem" type="button" data-action="open-dialog" data-dialog=(dialog) {
                            (shell::icon(listing::ICON_EDIT)) "Edit"
                        }
                        button role="menuitem" type="button" data-action="open-dialog"
                            data-dialog={ "hook-rotate-" (hook.id) } {
                            (shell::icon(listing::ICON_HOOK)) "New secret"
                        }
                        hr role="separator";
                        button.danger-item role="menuitem" type="button" data-action="delete-webhook"
                            data-webhook-id=(hook.id) data-name=(hook.name)
                            data-used=[used_names(data, hook)] {
                            (shell::icon(listing::ICON_TRASH)) "Delete"
                        }
                    }
                }))
            }
            @if data.manage {
                (listing::dialog(&dialog, drafted.is_some(), hook_form(
                    data,
                    &format!("/p/{key}/settings/webhooks/{}/save", hook.id),
                    &dialog,
                    drafted,
                    Some(hook),
                    "Save webhook",
                    drafted.and(data.error.as_deref()),
                )))
                (rotate_dialog(data, hook))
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
        li.delivery data-delivery-id=(delivery.id) data-state=(delivery.state) {
            div.delivery-head {
                h3 { code { (delivery.kind) } " " span.meta { "#" (delivery.id) " · event " (delivery.event_id) } }
                (state_chip(&delivery.state))
            }
            p.meta {
                (delivery.attempts) @if delivery.attempts == 1 { " try" } @else { " tries" }
                " · made " (when(data.now, delivery.created))
                @if let Some(next) = delivery.next_attempt {
                    @if delivery.state == "pending" { " · next try " (when(data.now, next)) }
                }
            }
            details.tries {
                summary { "Tries" }
                @if detail.attempt_log.is_empty() {
                    p.meta { "Not tried yet." }
                } @else {
                    div.table-container {
                        table.table {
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
                        "/p/{key}/settings/webhooks/{}/deliveries/{}/redeliver",
                        log.hook.id, delivery.id
                    ),
                    "Redeliver",
                    "btn",
                ))
            }
        }
    }
}

/// The delivery log of one webhook, in a sheet that is open when the page
/// was asked for it.
fn log_sheet(data: &PageData, log: &Log) -> Markup {
    let key = &data.project.key;
    listing::sheet(
        "hook-log",
        &format!("Delivery log: {}", log.hook.name),
        "Newest first. A delivery that is not waiting can be sent again.",
        true,
        html! {
            section {
                @if log.deliveries.is_empty() {
                    p.meta { "Nothing has been sent yet." }
                } @else {
                    ul.delivery-list {
                        @for detail in &log.deliveries {
                            (delivery_row(data, log, detail))
                        }
                    }
                    @if let Some(before) = log.older {
                        p {
                            a.btn data-variant="outline" data-size="sm"
                                href={ "/p/" (key) "/settings/webhooks?hook=" (log.hook.id) "&before=" (before) } {
                                "Older deliveries"
                            }
                        }
                    }
                }
            }
        },
    )
}

pub fn page(data: &PageData) -> Markup {
    let key = &data.project.key;
    let title = format!("Webhooks of {key}");
    let mut frame = Frame::new(&title, "webhooks");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    let new_draft = data.draft.as_ref().filter(|draft| draft.hook.is_none());
    let on = data.hooks.iter().filter(|hook| hook.enabled).count();
    let waiting: i64 = data.hooks.iter().map(|hook| hook.pending).sum();
    let summary = html! {
        @if data.hooks.is_empty() {
            "No webhooks yet."
        } @else {
            (listing::count(data.hooks.len(), "webhook", "webhooks")) " · " (on) " on"
            @if waiting > 0 { " · " (waiting) " waiting to be sent" }
        }
    };
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.webhooks-page #list-page {
                (project_contexts::head(key, html! {
                    @if !data.hooks.is_empty() {
                        (listing::filter("Filter webhooks", "Filter webhooks by name or URL"))
                    }
                }))
                (project_contexts::tabs(key, "webhooks", &data.user))
                p.hint { (summary) }
                (listing::about(
                    "A webhook sends this project's events to a URL you run",
                    html! {
                        "Each delivery is signed; a failed one is tried again with growing waits, and the "
                        "log shows every try. A webhook that is turned on sends what happens from then on."
                    },
                ))
                @if let Some(fresh) = &data.fresh {
                    div.secret-box role="alert" {
                        p {
                            "Webhook " strong { (fresh.name) }
                            @if fresh.rotated { " has a new signing secret. " }
                            @else { " was created. This is its signing secret. " }
                            strong { "It is shown only now" } ": copy it where the receiver can read it."
                        }
                        p { code.secret { (fresh.secret) } }
                    }
                }
                @if let (Some(draft), Some(text)) = (&data.draft, &data.error) {
                    @let form_id = draft.hook.map_or_else(|| "hook-new".to_string(), |hook| format!("hook-{hook}"));
                    @let field = field_of(text, &HOOK_FIELDS).unwrap_or("name");
                    @let target = format!("{form_id}-{field}");
                    (error_summary(&[FieldError { id: &target, label: "Webhook", message: text }]))
                    (flash(data.notice, None))
                } @else {
                    (flash(data.notice, data.error.as_deref()))
                }
                div.item-group.hook-list role="list" {
                    @for hook in &data.hooks { (hook_row(data, hook)) }
                    @if data.manage {
                        (listing::new_row("hook-new", "New webhook", "A name, a URL and the events to send."))
                    }
                }
                (listing::none_found("webhook", "Filter by a webhook's name or URL."))
                @if data.manage {
                    (listing::dialog("hook-new", new_draft.is_some(), hook_form(
                        data,
                        &format!("/p/{key}/settings/webhooks/new"),
                        "hook-new",
                        new_draft,
                        None,
                        "Create webhook",
                        new_draft.and(data.error.as_deref()),
                    )))
                } @else {
                    p.hint { "Only the owner can create or change webhooks." }
                }
                @if let Some(log) = &data.log {
                    (log_sheet(data, log))
                }
            }
        },
    )
}
