//! MCP client setup, shown in Settings › MCP (see `settings_view.rs`);
//! `/mcp-setup` only redirects there. `install` is the one-click setup.

use aurora_store::Store;
use aurora_store::auth::{Principal, Scope};
use axum::Extension;
use axum::extract::ConnectInfo;
use axum::http::HeaderMap;
use axum::response::Redirect;
use maud::{Markup, html};
use serde_json::json;

use super::settings::McpData;
use super::settings_parts::card;
use super::{listing, shell};
use crate::shield::Peer;

pub(super) mod install;

const LOCAL: &str = "http://127.0.0.1:8787";

/// `GET /mcp-setup`: the setup moved to Settings › MCP.
pub(super) async fn page() -> Redirect {
    Redirect::to("/settings/mcp")
}

/// Whether the one-click install is offered: only the owner, and only in a
/// browser on the machine that runs the server.
pub(super) fn local_install(
    principal: &Principal,
    peer: Option<&Extension<ConnectInfo<Peer>>>,
    headers: &HeaderMap,
) -> bool {
    principal.is_owner() && install::is_local(peer, headers)
}

/// The public address when it may go into a shell command. The endpoint goes
/// into shell commands as well as JSON, so only plain URL characters are let
/// through; otherwise the page falls back as if none were set.
pub(super) fn shell_safe_public(store: &Store) -> Option<String> {
    store.public_url().filter(|url| {
        url.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~:/[]%".contains(&b))
    })
}

fn copy(id: &str, label: &str) -> Markup {
    html! {
        button.btn type="button" data-variant="outline" data-size="sm"
            data-action="copy-text" data-copy=(id) {
            (shell::icon(listing::ICON_COPY)) span data-copy-label=(label) { (label) }
        }
    }
}

fn snippet(id: &str, text: &str) -> Markup {
    html! {
        pre.connect-text { code #(id) data-mcp-snippet { (text) } }
    }
}

fn client(hue: usize, title: &str, summary: &str, id: &str) -> Markup {
    html! {
        li {
            (listing::tile(hue, listing::ICON_TERMINAL))
            div.val-what {
                span.val-name { (title) }
                span.val-meta { (summary) }
            }
            button.btn type="button" data-variant="outline" data-size="sm"
                data-action="open-dialog" data-dialog=(id) aria-controls=(id)
                aria-label={ "Set up " (title) } { "Set up" }
        }
    }
}

fn guide(id: &str, title: &str, about: &str, content: Markup, actions: Markup) -> Markup {
    listing::dialog(
        id,
        false,
        html! {
            div {
                (listing::dialog_parts(id, title, about, html! {
                    section { (content) }
                    footer {
                        (actions)
                        button.btn type="button" data-action="close-dialog" { "Done" }
                    }
                }))
            }
        },
    )
}

fn install_buttons(client: &str, name: &str, local_install: bool) -> Markup {
    html! {
        @if local_install {
            button.btn type="button" data-size="sm" data-action="install-mcp-client" data-client=(client) data-open-client
                aria-label={ "Set up & open " (name) } {
                "Set up & open"
            }
            button.btn type="button" data-size="sm" data-variant="outline" data-action="install-mcp-client"
                data-client=(client) aria-label={ "Set up " (name) " only" } {
                "Set up only"
            }
        }
    }
}

fn key_setup(local_install: bool) -> Markup {
    listing::dialog(
        "mcp-create-key",
        false,
        html! {
            div {
                (listing::dialog_parts("mcp-create-key", "New key",
                    "It acts as you. The secret is shown once, right after creating.", html! {
                    form data-form="mcp-key" {
                        section {
                            div.field {
                                label for="mcp-key-name" { "Name" }
                                input.input #mcp-key-name name="name" required maxlength="80"
                                    autocomplete="off" value="MCP client";
                            }
                            (super::keys_view::scope_choice(Scope::Read))
                            p.field-msg role="alert" {}
                        }
                        footer {
                            (listing::cancel())
                            button.btn type="submit" { "Create key" }
                        }
                    }
                    div #mcp-key-result hidden {
                        div.tabs {
                            nav role="tablist" aria-label="MCP client setup" aria-orientation="horizontal" {
                                button type="button" role="tab" #mcp-result-codex-tab aria-controls="mcp-result-codex"
                                    aria-selected="true" tabindex="0" { "Codex" }
                                button type="button" role="tab" #mcp-result-claude-tab aria-controls="mcp-result-claude"
                                    aria-selected="false" tabindex="-1" { "Claude Code" }
                                button type="button" role="tab" #mcp-result-key-tab aria-controls="mcp-result-key"
                                    aria-selected="false" tabindex="-1" { "API key" }
                            }
                            section #mcp-result-codex role="tabpanel" aria-labelledby="mcp-result-codex-tab" {
                                p.hint {
                                    @if local_install { "Save the connection and open a fresh Codex terminal session." }
                                    @else { "Add or replace the Aurora section in your user " code { "~/.codex/config.toml" } " and restart Codex." }
                                }
                                pre.connect-text { code #mcp-fresh-codex data-mcp-fresh tabindex="0" aria-label="Codex TOML configuration" {} }
                                div.row {
                                    (install_buttons("codex", "Codex", local_install))
                                    (copy("mcp-fresh-codex", "Copy Codex TOML"))
                                }
                                p.field-msg aria-live="polite" {}
                            }
                            section #mcp-result-claude role="tabpanel" aria-labelledby="mcp-result-claude-tab" hidden {
                                p.hint {
                                    @if local_install { "Save the connection and open a fresh Claude Code terminal session." }
                                    @else { "Merge the Aurora server into " code { "mcpServers" } " in your user " code { "~/.claude.json" } " and restart Claude Code." }
                                }
                                pre.connect-text { code #mcp-fresh-claude data-mcp-fresh tabindex="0" aria-label="Claude Code JSON configuration" {} }
                                div.row {
                                    (install_buttons("claude", "Claude Code", local_install))
                                    (copy("mcp-fresh-claude", "Copy Claude JSON"))
                                }
                                p.field-msg aria-live="polite" {}
                            }
                            section #mcp-result-key role="tabpanel" aria-labelledby="mcp-result-key-tab" hidden {
                                p.hint { "Copy the key to use with another client." }
                                pre.connect-text { code #mcp-fresh-key data-mcp-fresh tabindex="0" aria-label="Your API key" {} }
                                div.row { (copy("mcp-fresh-key", "Copy key")) }
                            }
                        }
                        footer {
                            p.hint {
                                @if local_install { "Setup updates the Aurora entry for the account running this server." }
                                @else { "The copied configuration includes your key. Keep it in your private user settings." }
                            }
                            button.btn type="button" data-action="close-dialog" { "Done" }
                        }
                    }
                }))
            }
        },
    )
}

fn endpoint_card(data: &McpData, endpoint: &str) -> Markup {
    let badge = html! { span.badge data-variant="outline" { "Streamable HTTP" } };
    let about = data
        .check_target
        .as_ref()
        .map(|target| format!("Sends one request without a key to {target}"));
    let inner = html! {
        section {
            div.val-cmdline {
                code #mcp-endpoint data-mcp-snippet { (endpoint) }
                (copy("mcp-endpoint", "Copy"))
            }
            @if data.public.is_none() {
                p.hint #mcp-tab-no-address {
                    "No public address is set, so this works only where you opened Aurora now. "
                    @if data.owner {
                        "For others, " a href="/settings/network" { "set the public address" } "."
                    }
                }
            }
            @if let Some(checked) = &data.checked {
                @if checked.ok {
                    p.set-ok #mcp-check-result data-result="ok" role="status" {
                        (shell::icon(super::runs_view::ICON_CHECK)) "Connected. " (checked.text)
                    }
                } @else {
                    div.alert #mcp-check-result data-result="failed" data-variant="destructive" role="alert" {
                        (shell::icon(listing::ICON_WARN))
                        h3 { "Not connected" }
                        section {
                            p { (checked.text) }
                            @if !checked.url.is_empty() { p { "Address tried: " code { (checked.url) } } }
                        }
                    }
                }
            }
        }
        @if data.owner {
            footer {
                form method="post" action="/settings/mcp/check" data-busy="Checking\u{2026}" {
                    button.btn type="submit" data-variant="outline" title=[about.as_deref()] {
                        (shell::icon(listing::ICON_ROTATE)) "Check connection"
                    }
                }
            }
        }
    };
    card(
        "mcp-endpoint-heading",
        "Endpoint",
        None,
        "Where an assistant connects to Aurora",
        badge,
        inner,
    )
}

/// Where a client reads its key, at the end of a guide.
fn key_note() -> Markup {
    html! {
        p.hint {
            "The key is read from " code { "AURORA_API_KEY" } ". "
            button.set-link type="button" data-action="open-dialog" data-dialog="mcp-env" { "How to set it" }
            " \u{b7} "
            button.set-link type="button" data-action="open-dialog" data-dialog="mcp-create-key" { "Make a key" }
        }
    }
}

/// The endpoint, a guide per client and the key generator of Settings › MCP.
/// Without a public address the script puts the browser's own origin into the
/// snippets.
pub(super) fn panel(data: &McpData) -> Markup {
    let public = data.public.as_deref();
    let local_install = data.local_install;
    let endpoint = format!("{}/mcp", public.unwrap_or(LOCAL));
    let claude = format!(
        "claude mcp add --transport http aurora '{endpoint}' --header 'Authorization: Bearer ${{AURORA_API_KEY}}'"
    );
    let codex =
        format!("codex mcp add aurora --url '{endpoint}' --bearer-token-env-var AURORA_API_KEY");
    let vscode = json!({
        "servers": {
            "aurora": {
                "type": "http",
                "url": endpoint,
                "headers": {"Authorization": "Bearer ${env:AURORA_API_KEY}"}
            }
        }
    });
    let gemini = json!({
        "mcpServers": {
            "aurora": {
                "httpUrl": endpoint,
                "headers": {"Authorization": "Bearer YOUR_AURORA_API_KEY"}
            }
        }
    });

    html! {
            div.val-stack data-mcp-setup=(endpoint) data-mcp-browser-origin[public.is_none()] {
                (endpoint_card(data, &endpoint))
                (card("mcp-setup-heading", "Connect a client", None,
                    "Pick yours; each opens the few lines it needs", html! {
                        button.btn data-size="sm" type="button" data-action="open-dialog"
                            data-dialog="mcp-create-key" aria-controls="mcp-create-key" aria-haspopup="dialog" {
                            (shell::icon(listing::ICON_KEY)) "New key"
                        }
                    }, html! {
                    section {
                        ul.val-rows.set-notes {
                            (client(4, "Claude Code", "one command in the project folder", "mcp-claude"))
                            (client(2, "Codex", "a command or an entry in config.toml", "mcp-codex"))
                            (client(0, "Visual Studio Code", "a file in the project", "mcp-vscode"))
                            (client(3, "Gemini CLI", "an entry in its settings", "mcp-gemini"))
                            (client(6, "Another client", "the address and an Authorization header", "mcp-other"))
                        }
                    }
                }))

                (key_setup(local_install))
                (guide("mcp-env", "Give the client its key",
                    "Set the variable in the shell that starts the client, or configure it in the desktop app’s environment and restart the app.",
                    html! {
                        h3 { "PowerShell 7+" }
                        (snippet("mcp-env-pwsh", "$env:AURORA_API_KEY = Read-Host -MaskInput 'Aurora API key'"))
                        div.row { (copy("mcp-env-pwsh", "Copy PowerShell")) }
                        h3 { "Bash" }
                        (snippet("mcp-env-bash", r"read -r -s -p 'Aurora API key: ' AURORA_API_KEY; printf '\n'; export AURORA_API_KEY"))
                        div.row { (copy("mcp-env-bash", "Copy Bash")) }
                    }, html! {}))
                (guide("mcp-claude", "Claude Code", "Set AURORA_API_KEY and run this in your project folder. Use /mcp in Claude Code to check the connection.",
                    html! { (snippet("mcp-claude-command", &claude)) (key_note()) }, html! {
                        a.btn data-variant="ghost" href="https://code.claude.com/docs/en/mcp" { "Claude Code docs" }
                        (copy("mcp-claude-command", "Copy command"))
                    }))
                (guide("mcp-codex", "Codex", "Set AURORA_API_KEY and run the command. Local Codex clients on the same host share the configuration.",
                    html! {
                        (snippet("mcp-codex-command", &codex))
                        details {
                            summary { "Edit config.toml instead" }
                            p { "Add this entry to " code { "~/.codex/config.toml" } " unless an Aurora entry already exists." }
                            (snippet("mcp-codex-toml", &format!(
                                "[mcp_servers.aurora]\nurl = \"{endpoint}\"\nbearer_token_env_var = \"AURORA_API_KEY\""
                            )))
                            (copy("mcp-codex-toml", "Copy TOML"))
                        }
                        (key_note())
                    }, html! {
                        a.btn data-variant="ghost" href="https://learn.chatgpt.com/docs/extend/mcp?surface=cli" { "Codex docs" }
                        (copy("mcp-codex-command", "Copy command"))
                    }))
                (guide("mcp-vscode", "Visual Studio Code", "Give VS Code access to AURORA_API_KEY. You can also add this entry to .vscode/mcp.json.",
                    html! { (snippet("mcp-vscode-json", &format!("{vscode:#}"))) (key_note()) }, html! {
                        a.btn data-variant="outline" data-mcp-vscode hidden { "Open in VS Code" }
                        a.btn data-variant="ghost" href="https://code.visualstudio.com/docs/agents/reference/mcp-configuration" { "VS Code docs" }
                        (copy("mcp-vscode-json", "Copy JSON"))
                    }))
                (guide("mcp-gemini", "Gemini CLI", "Merge the Aurora entry into ~/.gemini/settings.json and replace the placeholder in that private file.",
                    snippet("mcp-gemini-json", &format!("{gemini:#}")), html! {
                        a.btn data-variant="ghost" href="https://geminicli.com/docs/tools/mcp-server/" { "Gemini CLI docs" }
                        (copy("mcp-gemini-json", "Copy JSON"))
                    }))
                (guide("mcp-other", "Other clients", "Use Streamable HTTP and enter the API key in your client’s private settings.",
                    html! {
                        (snippet("mcp-other-endpoint", &endpoint))
                        (snippet("mcp-auth-header", "Authorization: Bearer YOUR_AURORA_API_KEY"))
                        p.hint {
                            "For localhost, run the client on the machine that runs Aurora. Use HTTPS for connections from another machine."
                        }
                    }, html! { (copy("mcp-auth-header", "Copy header")) }))
            }
    }
}
