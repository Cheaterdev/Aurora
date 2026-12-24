//! Markup of the webhooks in the project settings window (see `webhooks.rs`).
//! Every value is escaped by maud. The URL of a webhook and the start of a
//! receiver's answer are untrusted text; they are only ever shown as text.

use aurora_store::webhooks::{Attempt, DeliveryDetail, Webhook, WorkflowUse};
use maud::{Markup, html};

use super::forms::{FieldError, error_summary, field_error, field_of, flash};
use super::project_settings::{Save, Shown};
use super::project_settings_view::{Delete, block, head, quiet, row_arrow, row_link, sub_head};
use super::time::{ago, utc_iso, utc_text};
use super::webhooks::{Draft, Log, PageData, Part};
use super::{encode_component, listing, shell};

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

/// The families the form offers as toggles; anything else is typed as an exact kind.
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

/// What the window shows of the webhooks.
pub(super) fn shown(data: &PageData) -> Shown {
    let base = format!("/p/{}/settings/webhooks", data.key);
    let (address, body, save) = match &data.part {
        Part::List => (base.clone(), list(data), None),
        Part::New => (
            format!("{base}/new"),
            new(data, &base),
            Some(Save::New("Create webhook")),
        ),
        Part::One(log) => {
            let mut address = format!("{base}?hook={}", log.hook.id);
            if let Some(before) = log.before {
                address.push_str(&format!("&before={before}"));
            }
            let save = data.manage.then_some(Save::Changes);
            (address, one(data, log, &base), save)
        }
    };
    Shown {
        section: "webhooks",
        address,
        body,
        save,
    }
}

/// What was done or refused, above everything else.
fn messages(data: &PageData) -> Markup {
    html! {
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
        @if let (Some(_), Some(text)) = (&data.draft, &data.error) {
            @let target = format!("hook-{}", field_of(text, &HOOK_FIELDS).unwrap_or("name"));
            (error_summary(&[FieldError { id: &target, label: "Webhook", message: text }]))
        } @else {
            (flash(data.notice, data.error.as_deref()))
        }
    }
}

// ---- the list ----

fn list(data: &PageData) -> Markup {
    let new_link = html! {
        a.btn data-variant="primary" data-size="sm" href={ "/p/" (data.key) "/settings/webhooks/new" } {
            (shell::icon(listing::ICON_PLUS)) "New webhook"
        }
    };
    let used = !data.hooks.is_empty();
    html! {
        (head(&data.key, "Webhooks", "Send this project's events to an address you run.", html! {
            @if data.manage && used { div.window-tools { (new_link) } }
        }))
        (messages(data))
        @if used {
            ul.window-rows.rows-hooks {
                @for hook in &data.hooks { (hook_row(data, hook)) }
            }
        } @else {
            (quiet(listing::ICON_HOOK, "No webhooks yet",
                "Each delivery is signed, tried again when it fails, and logged.",
                html! { @if data.manage { (new_link) } }))
        }
        @if !data.manage {
            p.meta { "Only the owner can create or change webhooks." }
        }
    }
}

/// The library's switch in a form of its own; the script sends the form when
/// it is flipped.
fn switch(data: &PageData, hook: &Webhook) -> Markup {
    let id = format!("hook-switch-{}", hook.id);
    html! {
        form.switch-form method="post" action={ "/p/" (data.key) "/settings/webhooks/" (hook.id) "/toggle" } data-busy {
            input type="hidden" name="request_id" value=(data.request_id);
            input type="hidden" name="enabled" value=(if hook.enabled { "no" } else { "yes" });
            label.sr-only for=(id) { "Webhook " (hook.name) " is on" }
            input.input #(id) type="checkbox" role="switch" checked[hook.enabled] data-submit-on-change;
        }
    }
}

fn hook_row(data: &PageData, hook: &Webhook) -> Markup {
    let href = format!("/p/{}/settings/webhooks?hook={}", data.key, hook.id);
    let switched_off = hook.disabled_reason.is_some();
    let hue = match (switched_off, hook.enabled) {
        (true, _) => 3,
        (false, true) => 0,
        (false, false) => 6,
    };
    html! {
        li data-webhook-id=(hook.id) data-enabled=(hook.enabled) {
            (listing::tile(hue, if switched_off { listing::ICON_WARN } else { listing::ICON_HOOK }))
            div {
                span.row-name { (row_link(&href, &hook.name)) }
                span.meta.row-line.mono { (hook.url) }
                @if let Some(reason) = &hook.disabled_reason {
                    span.field-error role="status" { "Switched off by the server: " (reason) }
                }
            }
            span.window-badges.wide-only {
                @for kind in &hook.kinds { span.badge.mono data-variant="outline" { (kind) } }
                @if hook.kinds.is_empty() { span.badge data-variant="outline" { "workflows only" } }
            }
            @if data.manage {
                (switch(data, hook))
            } @else {
                (state_chip(if hook.enabled { "on" } else { "off" }))
            }
            (row_arrow())
        }
    }
}

// ---- one webhook, and a new one ----

/// The workflows that send to this webhook.
fn uses<'a>(data: &'a PageData, hook: &Webhook) -> &'a [WorkflowUse] {
    data.used
        .get(&hook.name.to_ascii_lowercase())
        .map_or(&[], Vec::as_slice)
}

fn used_line(data: &PageData, hook: &Webhook) -> Markup {
    let uses = uses(data, hook);
    html! {
        @if uses.is_empty() {
            "No workflow sends to it."
        } @else {
            "Used by "
            @for (i, used) in uses.iter().enumerate() {
                @if i > 0 { ", " }
                a href={ "/p/" (data.key) "/workflows/" (encode_component(&used.name)) } { (used.name) }
                @if !used.enabled { " (off)" }
            }
        }
    }
}

fn new(data: &PageData, base: &str) -> Markup {
    html! {
        (sub_head(base, "Webhooks", "New webhook", html! { "Its signing secret is shown once, after creating." }))
        (messages(data))
        (hook_form(data, &format!("{base}/new"), None))
    }
}

fn one(data: &PageData, log: &Log, base: &str) -> Markup {
    let hook = &log.hook;
    let action = |what: &str| format!("{base}/{}/{what}", hook.id);
    html! {
        (sub_head(base, "Webhooks", &hook.name, used_line(data, hook)))
        (messages(data))
        @if let Some(reason) = &hook.disabled_reason {
            (flash(None, Some(&format!("Switched off by the server: {reason}. Fix it, then turn it on."))))
        }
        @if data.manage {
            (hook_form(data, &action("save"), Some(hook)))
        } @else {
            (block("Address", "Where the events go.", html! { p.mono.window-text { (hook.url) } }))
        }
        (block("Deliveries", "Newest first.", html! {
            (deliveries(data, log, base))
            @if data.manage {
                form method="post" action=(action("ping")) data-busy="Working\u{2026}" {
                    input type="hidden" name="request_id" value=(data.request_id);
                    button.btn type="submit" data-variant="outline" data-size="sm" {
                        (shell::icon(listing::ICON_SEND)) "Send a test"
                    }
                }
            }
        }))
        @if data.manage {
            (block("Secret and removal", "A new secret stops the old one at once.", html! {
                div.window-buttons {
                    button.btn type="button" data-variant="outline" data-size="sm" data-action="open-dialog"
                        data-dialog="hook-rotate" { (shell::icon(listing::ICON_KEY)) "New secret" }
                    (delete(data, hook, base).button("Delete webhook", false))
                }
            }))
            (rotate_dialog(data, hook, &action("rotate")))
        } @else {
            p.meta { "Only the owner can create or change webhooks." }
        }
    }
}

/// A used webhook is deleted only after the question has named its workflows.
fn delete<'a>(data: &PageData, hook: &'a Webhook, base: &str) -> Delete<'a> {
    let names: Vec<&str> = uses(data, hook)
        .iter()
        .map(|used| used.name.as_str())
        .collect();
    let path = format!("/webhooks/{}", hook.id);
    let (path, text) = if names.is_empty() {
        (path, "Nothing more is sent to its address.".to_string())
    } else {
        (
            format!("{path}?force=true"),
            format!(
                "These workflows send to it and will fail to: {}.",
                names.join(", ")
            ),
        )
    };
    Delete {
        path,
        name: &hook.name,
        text,
        next: Some(base.to_string()),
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

/// Name, URL, the event families as toggles and a line for exact kinds. The
/// script joins them into the `kinds` the server reads. The button that sends
/// it is in the bar of the window.
fn hook_form(data: &PageData, action: &str, hook: Option<&Webhook>) -> Markup {
    let error = data.draft.as_ref().and(data.error.as_deref());
    let bad = error.and_then(|text| field_of(text, &HOOK_FIELDS));
    let message_for = |field: &str| error.filter(|_| bad == Some(field));
    let invalid = |field: &str| message_for(field).map(|_| "true");
    let described = |field: &str| message_for(field).map(|_| format!("hook-{field}-error"));
    let draft = data.draft.clone().unwrap_or_else(|| match hook {
        Some(hook) => Draft {
            name: hook.name.clone(),
            url: hook.url.clone(),
            kinds: hook.kinds.join("\n"),
            enabled: hook.enabled,
        },
        None => Draft {
            name: String::new(),
            url: String::new(),
            kinds: "issue.*".to_string(),
            enabled: true,
        },
    });
    let (families, exact) = split_kinds(&draft.kinds);
    html! {
        form.window-form.hook-form #window-form method="post" action=(action) data-busy="Saving\u{2026}"
            data-keep data-unsaved[data.draft.is_some()] {
            input type="hidden" name="request_id" value=(data.request_id);
            div.field {
                label.label for="hook-name" { "Name" }
                input.input #hook-name type="text" name="name" value=(draft.name) required maxlength="80"
                    placeholder="CI notifier" autocomplete="off"
                    aria-invalid=[invalid("name")] aria-describedby=[described("name")];
                (field_error("hook-name", message_for("name")))
                @if hook.is_some_and(|hook| !uses(data, hook).is_empty()) {
                    p.hint { "Workflows that send to it follow a new name." }
                }
            }
            div.field {
                label.label for="hook-url" { "Address" }
                input.input.mono #hook-url type="url" name="url" value=(draft.url) required maxlength="2048"
                    placeholder="https://hooks.example.com/aurora" spellcheck="false"
                    aria-invalid=[invalid("url")] aria-describedby=[described("url")];
                (field_error("hook-url", message_for("url")))
            }
            fieldset.field {
                legend.label { "Events" }
                div.chips {
                    @for family in FAMILIES {
                        label {
                            input type="checkbox" data-family=(family)
                                checked[families.iter().any(|f| f == family)];
                            (family)
                        }
                    }
                }
                input.input.mono #hook-kinds type="text" data-exact-kinds value=(exact)
                    maxlength="4000" spellcheck="false" autocomplete="off" aria-label="Exact event kinds"
                    placeholder="Exact kinds too, such as run.finished"
                    aria-invalid=[invalid("kinds")] aria-describedby=[described("kinds")];
                input type="hidden" name="kinds" value=(draft.kinds);
                (field_error("hook-kinds", message_for("kinds")))
                p.hint { "None: only workflows send to it." }
            }
            @if hook.is_none() {
                label.window-check {
                    input.input type="checkbox" role="switch" name="enabled" value="yes" checked[draft.enabled];
                    "Start turned on"
                }
            }
        }
    }
}

/// A new secret is asked for in a dialog of its own: the old one stops working.
fn rotate_dialog(data: &PageData, hook: &Webhook, action: &str) -> Markup {
    listing::dialog(
        "hook-rotate",
        false,
        html! {
            form method="post" action=(action) data-busy="Working\u{2026}" {
                (listing::dialog_parts(
                    "hook-rotate",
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

// ---- the delivery log ----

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

fn delivery_row(data: &PageData, detail: &DeliveryDetail, base: &str) -> Markup {
    let delivery = &detail.delivery;
    html! {
        li.delivery data-delivery-id=(delivery.id) data-state=(delivery.state) {
            div.delivery-head {
                span.row-name { code { (delivery.kind) } " " span.meta { "#" (delivery.id) " · event " (delivery.event_id) } }
                (state_chip(&delivery.state))
                @if data.manage && delivery.state != "pending" {
                    form method="post" data-busy="Working\u{2026}"
                        action={ (base) "/" (delivery.webhook_id) "/deliveries/" (delivery.id) "/redeliver" } {
                        input type="hidden" name="request_id" value=(data.request_id);
                        button.btn type="submit" data-variant="ghost" data-size="sm" { "Redeliver" }
                    }
                }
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
        }
    }
}

fn deliveries(data: &PageData, log: &Log, base: &str) -> Markup {
    html! {
        @if log.deliveries.is_empty() {
            p.meta { "Nothing has been sent yet." }
        } @else {
            ul.delivery-list {
                @for detail in &log.deliveries { (delivery_row(data, detail, base)) }
            }
            @if let Some(before) = log.older {
                div {
                    a.btn data-variant="outline" data-size="sm"
                        href={ (base) "?hook=" (log.hook.id) "&before=" (before) } { "Older deliveries" }
                }
            }
        }
    }
}
