//! Markup of the keys page (see `keys.rs`). Every value is escaped by maud.

use aurora_store::auth::{ApiKey, Scope};
use maud::{Markup, html};

use super::forms::{empty_box, flash, label_text};
use super::keys::{Fresh, Holder, PageData};
use super::time::{ago, utc_iso, utc_text};
use super::view::{Frame, layout};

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

/// Behind a disclosure, so one stray press neither ends nor replaces a key.
fn confirmed(data: &PageData, key: &ApiKey, action: &str, label: &str, warning: &str) -> Markup {
    let verb = label.to_lowercase();
    html! {
        details.rule-edit {
            summary.btn data-variant="outline" aria-label={ (label) " key " (key.name) " (" (key.prefix) ")" } { (label) }
            p.hint { (warning) }
            form method="post" action={ "/keys/" (key.id) "/" (action) } data-busy="Working\u{2026}" {
                input type="hidden" name="request_id" value=(data.request_id);
                button.btn data-variant="outline" type="submit" { "Yes, " (verb) " it" }
            }
        }
    }
}

fn key_card(data: &PageData, key: &ApiKey) -> Markup {
    html! {
        li.rule-card data-key-id=(key.id) data-revoked=(key.revoked.is_some()) {
            div.rule-head {
                h3.rule-name { (key.name) }
                span.badge data-variant="secondary" { (scope_word(key.scope)) }
            }
            p.rule-meta {
                "Starts with " code { (key.prefix) }
                " · made " (when(data.now, key.created))
                " · last used "
                @if let Some(used) = key.last_used { (when(data.now, used)) } @else { "never" }
            }
            @if let Some(revoked) = key.revoked {
                p.rule-meta { span.badge data-variant="destructive" { "revoked" } " " (when(data.now, revoked)) }
            } @else {
                (confirmed(data, key, "rotate", "Rotate",
                    "The old secret stops working at once and a new one is shown."))
                (confirmed(data, key, "revoke", "Revoke",
                    "The key stops working at once. This cannot be undone."))
            }
        }
    }
}

fn create_form(data: &PageData, holder: &Holder) -> Markup {
    let id = format!("key-{}", holder.user.id);
    html! {
        details.rule-edit {
            summary.btn data-variant="outline" aria-label={ "Create a key for " (holder.user.name) } { "Create a key" }
            form.agent-form method="post" action="/keys" data-busy="Creating\u{2026}" {
                input type="hidden" name="request_id" value=(data.request_id);
                input type="hidden" name="user_id" value=(holder.user.id);
                div.field {
                    label.label for={ (id) "-name" } { (label_text("Name", true)) }
                    input.input #{ (id) "-name" } type="text" name="name" required maxlength="80";
                }
                div.field {
                    label.label for={ (id) "-scope" } { (label_text("Scope", true)) }
                    select.select #{ (id) "-scope" } name="scope" {
                        option value="write" { "write: read and change" }
                        option value="read" { "read: look only" }
                    }
                }
                div.row { button.btn data-variant="primary" type="submit" { "Create key" } }
            }
        }
    }
}

fn copy_block(id: &str, heading: &str, text: &str) -> Markup {
    html! {
        h3 { (heading) }
        pre { code.secret #(id) { (text) } }
        p {
            button.btn data-variant="outline" type="button" data-action="copy-text" data-copy=(id)
                aria-label={ "Copy: " (heading) } { "Copy" }
        }
    }
}

/// The PowerShell texts hold the JSON in a literal here-string, because quoted
/// JSON passed as an argument loses its quotes in Windows PowerShell.
fn connect(fresh: &Fresh) -> Markup {
    let url = format!("{}/mcp", fresh.address);
    let command = format!(
        "claude mcp add --transport http aurora {url} --header \"Authorization: Bearer {}\"",
        fresh.secret
    );
    let json = format!(
        "{{\n  \"mcpServers\": {{\n    \"aurora\": {{\n      \"type\": \"http\",\n      \
         \"url\": \"{url}\",\n      \"headers\": {{\n        \
         \"Authorization\": \"Bearer {}\"\n      }}\n    }}\n  }}\n}}",
        fresh.secret
    );
    let write = format!("@'\n{json}\n'@ | Out-File -NoClobber -Encoding ascii .mcp.json");
    html! {
        div.secret-box role="alert" {
            p {
                "Key " strong { (fresh.name) } " is ready. "
                strong { "It is shown only now" } ": copy what you need before leaving this page."
            }
            p { code.secret #fresh-key { (fresh.secret) } }
            p {
                button.btn data-variant="outline" type="button" data-action="copy-text" data-copy="fresh-key" { "Copy key" }
            }
        }
        section aria-labelledby="connect-heading" {
            h2 #connect-heading { "Connect a client" }
            p.hint {
                "Agents that Aurora starts itself need none of this: each run is given its own "
                "key and connection. This is for a client you start yourself."
            }
            (copy_block("connect-command", "Claude Code, one command (PowerShell or a Unix shell)", &command))
            (copy_block("connect-json", "JSON configuration", &json))
            (copy_block("connect-write", "PowerShell: write that JSON to .mcp.json in the current folder", &write))
            p.hint {
                "An existing .mcp.json is left alone; add the aurora entry to it by hand. "
                "The file holds the key, so do not commit it."
            }
        }
    }
}

pub fn page(data: &PageData) -> Markup {
    let mut frame = Frame::new("API keys", "keys");
    frame.user = Some(&data.user);
    layout(
        &frame,
        html! {
            article.page {
                div.issue-head { h1 { "API keys" } }
                p.hint {
                    "A key lets a program act as one user. A read key can only look. "
                    "A secret is shown once, when the key is made or rotated."
                }
                (flash(data.notice, data.error.as_deref()))
                @if let Some(fresh) = &data.fresh {
                    (connect(fresh))
                }
                @for holder in &data.holders {
                    section data-user-id=(holder.user.id) aria-labelledby={ "user-" (holder.user.id) } {
                        h2 id={ "user-" (holder.user.id) } {
                            (holder.user.name)
                            @if holder.user.id == data.user.id { " (you)" }
                        }
                        @if holder.keys.is_empty() {
                            (empty_box(html! { "No keys yet." }))
                        } @else {
                            ul.rule-list {
                                @for key in &holder.keys {
                                    (key_card(data, key))
                                }
                            }
                        }
                        @if !holder.user.disabled {
                            (create_form(data, holder))
                        }
                    }
                }
                @if data.owner {
                    section aria-labelledby="agent-heading" {
                        h2 #agent-heading { "New agent user" }
                        p.hint { "An agent user has no password and acts only through its keys." }
                        form.agent-form method="post" action="/keys/agents" data-busy="Creating\u{2026}" {
                            input type="hidden" name="request_id" value=(data.request_id);
                            div.field {
                                label.label for="agent-name" { (label_text("Name", true)) }
                                input.input #agent-name type="text" name="name" required maxlength="80";
                            }
                            div.row { button.btn data-variant="primary" type="submit" { "Create agent user" } }
                        }
                    }
                }
            }
        },
    )
}
