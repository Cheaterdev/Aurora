//! Markup of the API keys tab of Settings (see `keys.rs`). Every value is escaped by maud.

use aurora_store::auth::{ApiKey, Role, Scope, User};
use maud::{Markup, html};

use super::forms::flash;
use super::keys::{Fresh, Holder, PageData};
use super::settings::PEOPLE_TAB;
use super::settings_parts::{avatar, card, quiet};
use super::time::{ago, utc_iso, utc_text};
use super::view::picker_field;
use super::{listing, settings_view, shell};

fn when(now: i64, time: i64) -> Markup {
    html! {
        time datetime=(utc_iso(time)) title=(utc_text(time)) { (ago(now, time)) }
    }
}

fn scope_word(scope: Scope) -> &'static str {
    if scope.allows_writes() {
        "write"
    } else {
        "read"
    }
}

fn holder_badge(user: &User) -> &'static str {
    match (user.role, user.kind.as_str()) {
        (Role::Owner, _) => "Owner",
        (_, "agent") => "Agent user",
        (_, "extension") => "Extension",
        _ => "Member",
    }
}

/// A small dialog that asks before a key is rotated or revoked, so one stray
/// press neither ends nor replaces a key.
fn confirm(data: &PageData, key: &ApiKey, action: &str, label: &str, warning: &str) -> Markup {
    let id = format!("{action}-key-{}", key.id);
    html! {
        dialog.dialog.confirm-dialog id=(id) aria-labelledby={ (id) "-title" } aria-describedby={ (id) "-about" } {
            form method="post" action={ "/keys/" (key.id) "/" (action) } data-busy="Working\u{2026}" {
                input type="hidden" name="request_id" value=(data.request_id);
                (listing::dialog_parts(&id, &format!("{label} \u{201c}{}\u{201d}?", key.name), warning, html! {
                    footer {
                        (listing::cancel())
                        button.btn data-variant=(if action == "revoke" { "destructive" } else { "primary" })
                            type="submit" { (label) " key" }
                    }
                }))
            }
        }
    }
}

fn key_row(data: &PageData, holder: &User, key: &ApiKey) -> Markup {
    let menu_id = format!("key-menu-{}", key.id);
    html! {
        li data-key-id=(key.id) data-revoked=(key.revoked.is_some()) data-off[key.revoked.is_some()]
            data-state=(if key.revoked.is_some() { "revoked" } else { "active" })
            data-scope=(scope_word(key.scope))
            data-filter=(format!("{} {} {}", key.name, key.prefix, holder.name).to_lowercase()) {
            (listing::tile(if key.revoked.is_some() { 6 } else { 0 }, listing::ICON_KEY))
            div.val-what {
                span.val-name { (key.name) }
                span.val-command { (key.prefix) "\u{2026}" }
            }
            (settings_view::access_chip(key.scope.allows_writes()))
            span.val-fact.val-wide { "made " (when(data.now, key.created)) }
            span.val-fact.set-used data-bad[key.revoked.is_some()] {
                @if let Some(revoked) = key.revoked { "revoked " (when(data.now, revoked)) }
                @else if let Some(used) = key.last_used { "used " (when(data.now, used)) }
                @else { "never used" }
            }
            @if key.revoked.is_none() {
                (listing::menu(&menu_id, &key.name, html! {
                    button role="menuitem" type="button" data-action="open-dialog"
                        data-dialog={ "rotate-key-" (key.id) } {
                        (shell::icon(listing::ICON_ROTATE)) "Rotate"
                    }
                    hr role="separator";
                    button.danger role="menuitem" type="button" data-action="open-dialog"
                        data-dialog={ "revoke-key-" (key.id) } {
                        (shell::icon(listing::ICON_BAN)) "Revoke"
                    }
                }))
                (confirm(data, key, "rotate", "Rotate",
                    "The old secret stops working at once and a new one is shown."))
                (confirm(data, key, "revoke", "Revoke",
                    "The key stops working at once. This cannot be undone."))
            }
        }
    }
}

fn holder_section(data: &PageData, holder: &Holder) -> Markup {
    let user = &holder.user;
    html! {
        section.list-section data-user-id=(user.id) aria-labelledby={ "user-" (user.id) } {
            header.set-holder {
                (avatar(user))
                h3 id={ "user-" (user.id) } {
                    (user.name)
                    @if user.id == data.user.id { span.set-you { " (you)" } }
                    span.badge data-variant="outline" { (holder_badge(user)) }
                    @if user.disabled { span.badge data-variant="secondary" { "Disabled" } }
                }
                @if !user.disabled {
                    button.btn data-variant="ghost" data-size="sm" type="button" data-action="open-dialog"
                        data-dialog="new-key" aria-controls="new-key" data-fill-user_id=(user.id)
                        aria-label={ "New key for " (user.name) } {
                        (shell::icon(listing::ICON_PLUS)) "Key"
                    }
                }
            }
            @if !holder.keys.is_empty() {
                ul { @for key in &holder.keys { (key_row(data, user, key)) } }
            }
        }
    }
}

/// What a new key may do, with `chosen` ticked.
pub(super) fn scope_choice(chosen: Scope) -> Markup {
    let choices = [
        (
            Scope::Write,
            listing::ICON_EDIT,
            "Read and change",
            "Everything its user may do",
        ),
        (
            Scope::Read,
            listing::ICON_EYE,
            "Only read",
            "Look at projects and issues",
        ),
    ];
    html! {
        fieldset.fieldset.choice {
            legend { "It may" }
            @for (scope, icon, words, about) in choices {
                label {
                    input type="radio" name="scope" value=(scope_word(scope))
                        checked[scope_word(scope) == scope_word(chosen)];
                    span { strong { (shell::icon(icon)) (words) } span.meta { (about) } }
                }
            }
        }
    }
}

fn new_key_dialog(data: &PageData) -> Markup {
    let holders: Vec<(String, Markup)> = data
        .holders
        .iter()
        .filter(|h| !h.user.disabled)
        .map(|h| {
            let user = &h.user;
            (
                user.id.to_string(),
                html! { (avatar(user)) (user.name) @if user.id == data.user.id { " (you)" } },
            )
        })
        .collect();
    listing::dialog(
        "new-key",
        false,
        html! {
            form method="post" action="/keys" data-busy="Creating\u{2026}" {
                input type="hidden" name="request_id" value=(data.request_id);
                (listing::dialog_parts("new-key", "New key", "The secret is shown once, right after creating.", html! {
                    section {
                        (picker_field("key-holder", "user_id", "For", &holders))
                        div.field {
                            label.label for="key-name" { "Name" }
                            input.input #key-name type="text" name="name" required maxlength="80"
                                placeholder="laptop" autocomplete="off";
                        }
                        (scope_choice(Scope::Write))
                    }
                    footer {
                        (listing::cancel())
                        button.btn type="submit" { "Create key" }
                    }
                }))
            }
        },
    )
}

/// The three ways to connect a client: the Claude Code command, the JSON and
/// a PowerShell line that writes it. The PowerShell text holds the JSON in a
/// literal here-string, because quoted JSON passed as an argument loses its
/// quotes in Windows PowerShell.
fn connect_texts(address: &str, secret: &str) -> (String, String, String) {
    let url = format!("{address}/mcp");
    let command = format!(
        "claude mcp add --transport http aurora {url} --header \"Authorization: Bearer {secret}\""
    );
    let json = format!(
        "{{\n  \"mcpServers\": {{\n    \"aurora\": {{\n      \"type\": \"http\",\n      \
         \"url\": \"{url}\",\n      \"headers\": {{\n        \
         \"Authorization\": \"Bearer {secret}\"\n      }}\n    }}\n  }}\n}}"
    );
    let write = format!("@'\n{json}\n'@ | Out-File -NoClobber -Encoding ascii .mcp.json");
    (command, json, write)
}

/// Placeholders the agents page fills in with the key its script receives.
pub(super) const KEY_PLACEHOLDER: &str = "AURORA-NEW-KEY";
pub(super) const ADDRESS_PLACEHOLDER: &str = "AURORA-ADDRESS";

fn connect_tab(n: usize, label: &str, selected: bool) -> Markup {
    html! {
        button type="button" role="tab" id={ "connect-tab-" (n) } aria-controls={ "connect-panel-" (n) }
            aria-selected=(selected.to_string()) tabindex=(if selected { "0" } else { "-1" }) { (label) }
    }
}

/// The dialog that shows a new secret once, with what to paste into a client.
/// `open` shows it as the page loads; the agents page opens it from its script.
pub(super) fn key_dialog(fresh: &Fresh, open: bool) -> Markup {
    let (command, json, write) = connect_texts(&fresh.address, &fresh.secret);
    let panel = |n: usize, id: &str, text: &str, hint: Option<&str>| {
        html! {
            div role="tabpanel" id={ "connect-panel-" (n) } aria-labelledby={ "connect-tab-" (n) } hidden[n > 0] {
                pre.connect-text { code #(id) { (text) } }
                @if let Some(hint) = hint { p.meta { (hint) } }
                button.btn data-variant="outline" data-size="sm" type="button" data-action="copy-text"
                    data-copy=(id) { (shell::icon(listing::ICON_COPY)) "Copy" }
            }
        }
    };
    html! {
        dialog.dialog.key-dialog #key-ready aria-labelledby="key-ready-title" aria-describedby="key-ready-about"
            data-open-on-load[open] {
            div {
                header {
                    h2 #key-ready-title { "Key " strong #key-ready-name { (fresh.name) } " is ready" }
                    p #key-ready-about {
                        strong { "It is shown only now" } ": copy what you need before closing."
                    }
                }
                section {
                    div.secret-line {
                        code.secret #fresh-key { (fresh.secret) }
                        button.btn data-variant="outline" data-size="sm" type="button" data-action="copy-text"
                            data-copy="fresh-key" { (shell::icon(listing::ICON_COPY)) "Copy key" }
                    }
                    p.meta {
                        "Agents that Aurora starts itself need none of this: each run is given its own "
                        "key and connection. This is for a client you start yourself."
                    }
                    div.tabs #connect {
                        nav role="tablist" aria-orientation="horizontal" {
                            (connect_tab(0, "Claude Code", true))
                            (connect_tab(1, "JSON", false))
                            (connect_tab(2, "PowerShell", false))
                        }
                        (panel(0, "connect-command", &command, Some("One command, in PowerShell or a Unix shell.")))
                        (panel(1, "connect-json", &json, None))
                        (panel(2, "connect-write", &write, Some(
                            "Writes .mcp.json in the current folder. An existing .mcp.json is left alone; add \
                             the aurora entry to it by hand. The file holds the key, so do not commit it.")))
                    }
                }
                footer {
                    button.btn type="button" data-action="close-dialog" { "Done" }
                }
                button type="button" data-action="close-dialog" aria-label="Close" {
                    (shell::icon(listing::ICON_CLOSE))
                }
            }
        }
    }
}

fn filter_menu() -> Markup {
    let icon = |path: &str, text: &str| html! { (shell::icon(path)) (text) };
    listing::rules_menu(
        "key-filter",
        "Show",
        &[
            (
                "State",
                vec![
                    (
                        "state",
                        "active".into(),
                        html! { span.dot data-hue="1" {} "Active" },
                    ),
                    (
                        "state",
                        "revoked".into(),
                        html! { span.dot data-hue="6" {} "Revoked" },
                    ),
                ],
            ),
            (
                "Scope",
                vec![
                    ("scope", "write".into(), icon(listing::ICON_EDIT, "Write")),
                    ("scope", "read".into(), icon(listing::ICON_EYE, "Read")),
                ],
            ),
        ],
    )
}

fn new_key_button(user_id: i64, variant: &str, words: &str) -> Markup {
    html! {
        button.btn data-variant=(variant) data-size="sm" type="button" data-action="open-dialog"
            data-dialog="new-key" aria-controls="new-key" data-fill-user_id=(user_id) {
            (shell::icon(listing::ICON_PLUS)) (words)
        }
    }
}

pub fn page(data: &PageData) -> Markup {
    let keys: usize = data.holders.iter().map(|h| h.keys.len()).sum();
    // With other users there is a holder to give a key to, so the list shows.
    let empty = keys == 0 && data.holders.len() == 1;
    let can_create = data.holders.iter().any(|h| !h.user.disabled);
    let tools = html! {
        @if !empty {
            (listing::filter("Filter keys", "Filter keys by name, prefix or holder"))
            (filter_menu())
            @if can_create { (new_key_button(data.user.id, "primary", "New key")) }
        }
    };
    settings_view::tab(
        "settings",
        &data.user,
        PEOPLE_TAB,
        html! {
            (flash(data.notice, data.error.as_deref()))
            div #list-page {
                (card("keys-heading", "API keys", (keys > 0).then_some(keys),
                    "A key lets a program act as one user", tools, html! {
                    section {
                        @if empty {
                            (quiet(listing::ICON_KEY, html! {
                                strong { "No keys yet" }
                                "You need one for a client you start yourself, such as Claude Code on another "
                                "machine. Agents that Aurora starts get their own."
                            }, new_key_button(data.user.id, "primary", "New key")))
                        } @else {
                            div.val-rows.set-keys {
                                @for holder in &data.holders { (holder_section(data, holder)) }
                            }
                            (listing::none_found("key", "Try other words, or clear the filter."))
                        }
                    }
                }))
            }
            @if can_create { (new_key_dialog(data)) }
            @if let Some(fresh) = &data.fresh { (key_dialog(fresh, true)) }
        },
    )
}
