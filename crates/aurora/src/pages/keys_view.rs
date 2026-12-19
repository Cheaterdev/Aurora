//! Markup of the API keys tab of Settings (see `keys.rs`). Every value is escaped by maud.

use aurora_store::auth::{ApiKey, Role, Scope, User};
use maud::{Markup, html};

use super::forms::flash;
use super::keys::{Fresh, Holder, PageData};
use super::settings::PEOPLE_TAB;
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

fn scope_badge(scope: Scope) -> Markup {
    let icon = if scope.allows_writes() {
        listing::ICON_EDIT
    } else {
        listing::ICON_EYE
    };
    html! { span.badge data-variant="secondary" { (shell::icon(icon)) (scope_word(scope)) } }
}

/// The small round mark of a holder: an initial, or a robot for an agent.
pub(super) fn avatar(user: &User) -> Markup {
    html! {
        @if user.kind == "human" {
            span.avatar aria-hidden="true" {
                (user.name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default())
            }
        } @else {
            span.avatar.avatar-agent aria-hidden="true" { (shell::icon(listing::ICON_BOT)) }
        }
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
        article.item.key-row data-variant="outline" data-key-id=(key.id)
            data-revoked=(key.revoked.is_some())
            data-state=(if key.revoked.is_some() { "revoked" } else { "active" })
            data-scope=(scope_word(key.scope)) data-on=(key.revoked.is_none())
            data-filter=(format!("{} {} {}", key.name, key.prefix, holder.name).to_lowercase()) {
            figure { (listing::tile(if key.revoked.is_some() { 6 } else { 0 }, listing::ICON_KEY)) }
            section {
                h2 {
                    (key.name)
                    (scope_badge(key.scope))
                    @if let Some(revoked) = key.revoked {
                        span.badge data-variant="destructive" { "Revoked " (when(data.now, revoked)) }
                    }
                }
                p.meta {
                    "Starts with " code { (key.prefix) }
                    " · made " (when(data.now, key.created))
                    " · last used "
                    @if let Some(used) = key.last_used { (when(data.now, used)) } @else { "never" }
                }
            }
            aside {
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
}

fn holder_section(data: &PageData, holder: &Holder) -> Markup {
    let user = &holder.user;
    html! {
        section.key-holder.list-section data-user-id=(user.id) aria-labelledby={ "user-" (user.id) } {
            header.holder-head {
                (avatar(user))
                h2 id={ "user-" (user.id) } {
                    (user.name)
                    @if user.id == data.user.id { span.meta { " (you)" } }
                }
                span.badge data-variant="outline" { (holder_badge(user)) }
                @if user.disabled { span.badge data-variant="secondary" { "Disabled" } }
            }
            div.item-group {
                @for key in &holder.keys { (key_row(data, user, key)) }
                @if !user.disabled {
                    button.item.new-row type="button" data-action="open-dialog" data-dialog="new-key"
                        aria-controls="new-key" data-fill-user_id=(user.id) {
                        figure { span.project-tile aria-hidden="true" { (shell::icon(listing::ICON_PLUS)) } }
                        section {
                            h2 { "New key for " (user.name) }
                            p {
                                @if user.kind == "human" {
                                    "For a client you start yourself, such as Claude Code on another machine."
                                } @else {
                                    "An agent user acts only through its keys."
                                }
                            }
                        }
                    }
                } @else if holder.keys.is_empty() {
                    p.meta { "No keys." }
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
                        fieldset.fieldset.choice {
                            legend { "Scope" }
                            label {
                                input type="radio" name="scope" value="write" checked;
                                span { strong { (shell::icon(listing::ICON_EDIT)) "Write" } span.meta { "Read and change" } }
                            }
                            label {
                                input type="radio" name="scope" value="read";
                                span { strong { (shell::icon(listing::ICON_EYE)) "Read" } span.meta { "Look only" } }
                            }
                        }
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

fn new_agent_user_dialog(data: &PageData) -> Markup {
    listing::dialog(
        "new-agent-user",
        false,
        html! {
            form method="post" action="/keys/agents" data-busy="Creating\u{2026}" {
                input type="hidden" name="request_id" value=(data.request_id);
                (listing::dialog_parts("new-agent-user", "New agent user",
                    "An agent user has no password and acts only through its keys.", html! {
                    section {
                        div.field {
                            label.label for="agent-name" { "Name" }
                            input.input #agent-name type="text" name="name" required maxlength="80"
                                placeholder="ci-bot" autocomplete="off";
                        }
                    }
                    footer {
                        (listing::cancel())
                        button.btn type="submit" { "Create agent user" }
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

/// The tab's own head: its heading, the counts and the tools.
fn head(summary: Markup, tools: Markup) -> Markup {
    html! {
        div.page-head {
            div.page-title {
                h2 #settings-tab-heading { "API keys" }
                p.meta { (summary) }
            }
            div.page-tools { (tools) }
        }
    }
}

pub fn page(data: &PageData) -> Markup {
    let keys = data.holders.iter().flat_map(|h| &h.keys);
    let revoked = keys.clone().filter(|k| k.revoked.is_some()).count();
    let active = keys.count() - revoked;
    let summary = html! {
        (listing::count(active, "active key", "active keys"))
        @if revoked > 0 { " · " (revoked) " revoked" }
        " · " (listing::count(data.holders.len(), "holder", "holders"))
    };
    let can_create = data.holders.iter().any(|h| !h.user.disabled);
    let tools = html! {
        (listing::filter("Filter keys", "Filter keys by name, prefix or holder"))
        (filter_menu())
        @if can_create {
            button.btn type="button" data-action="open-dialog" data-dialog="new-key" aria-controls="new-key"
                data-fill-user_id=(data.user.id) {
                (shell::icon(listing::ICON_PLUS)) "New key"
            }
        }
    };
    settings_view::frame(
        &data.user,
        PEOPLE_TAB,
        data.owner,
        html! {
            section.projects-page.list-page #list-page {
                (head(summary, tools))
                (listing::about("A key lets a program act as one user", html! {
                    "A read key can only look. A secret is shown once, when the key is made or rotated. "
                    "Agents that Aurora starts get their own key for each run and need none of these."
                }))
                (flash(data.notice, data.error.as_deref()))
                @for holder in &data.holders { (holder_section(data, holder)) }
                (listing::none_found("key", "Try other words, or clear the filter."))
                @if data.owner {
                    div.item-group.agent-user-row {
                        (listing::new_row("new-agent-user", "New agent user",
                            "A user with no password that acts only through its keys."))
                    }
                    (new_agent_user_dialog(data))
                }
                @if can_create { (new_key_dialog(data)) }
                @if let Some(fresh) = &data.fresh { (key_dialog(fresh, true)) }
            }
        },
    )
}
