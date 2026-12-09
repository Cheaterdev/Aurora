use aurora_store::Store;
use aurora_store::auth::{Principal, User, get_user};
use axum::Extension;
use axum::extract::State;
use maud::{Markup, html};
use serde_json::json;

use super::listing;
use super::shell;
use super::view::{Frame, layout};
use super::{PageResult, ok};

const LOCAL: &str = "http://127.0.0.1:8787";

pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
) -> PageResult {
    let user = store
        .read(move |conn| get_user(conn, principal.user_id))
        .await?;
    // The endpoint goes into shell commands as well as JSON. Only plain URL
    // characters can reach the commands; otherwise use the browser origin.
    let public = store.public_url().filter(|url| {
        url.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~:/[]%".contains(&b))
    });
    Ok(ok(view(&user, public)))
}

fn copy(id: &str, label: &str) -> Markup {
    html! {
        button.btn type="button" data-variant="outline" data-size="sm"
            data-action="copy-text" data-copy=(id) {
            (shell::icon(listing::ICON_COPY)) (label)
        }
    }
}

fn snippet(id: &str, text: &str) -> Markup {
    html! {
        pre.connect-text { code #(id) data-mcp-snippet { (text) } }
    }
}

fn row(hue: usize, icon: &str, title: &str, summary: Markup, actions: Markup) -> Markup {
    html! {
        article.item data-variant="outline" {
            figure { (listing::tile(hue, icon)) }
            section {
                h2 { (title) }
                p.meta { (summary) }
            }
            aside { (actions) }
        }
    }
}

fn setup_button(id: &str, title: &str) -> Markup {
    html! {
        button.btn type="button" data-variant="outline" data-size="sm"
            data-action="open-dialog" data-dialog=(id) aria-controls=(id)
            aria-label={ "Set up " (title) } { "Setup" }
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

fn view(user: &User, public: Option<&str>) -> Markup {
    let mut frame = Frame::new("MCP", "mcp-setup");
    frame.user = Some(user);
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

    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.narrow-page.mcp-setup
                data-mcp-setup=(endpoint) data-mcp-browser-origin[public.is_none()] {
                (listing::head("MCP", Some(html! {
                    "Connect an external assistant to Aurora’s projects and issues."
                }), html! {
                    a.btn href="/keys" data-variant="outline" {
                        (shell::icon(listing::ICON_KEY)) "API keys"
                    }
                }))
                (listing::about("Connect with an API key", html! {
                    "Create a read key to browse projects and issues, or a write key if your client needs to make changes. "
                    "Once connected, try asking the client to list your Aurora projects."
                }))
                section.list-section aria-labelledby="mcp-connection-heading" {
                    header.holder-head { h2 #mcp-connection-heading { "Connection" } }
                    div.item-group {
                        (row(0, shell::ICON_MCP, "Server URL", html! {
                            code #mcp-endpoint data-mcp-snippet { (endpoint) }
                            span.badge data-variant="secondary" { "Streamable HTTP" }
                        }, copy("mcp-endpoint", "Copy URL")))
                        (row(1, listing::ICON_KEY, "Client environment", html! {
                            "Set " code { "AURORA_API_KEY" } " for the client process."
                        }, setup_button("mcp-env", "client environment")))
                    }
                }
                section.list-section aria-labelledby="mcp-clients-heading" {
                    header.holder-head { h2 #mcp-clients-heading { "Clients" } }
                    div.item-group {
                        (row(4, listing::ICON_TERMINAL, "Claude Code", html! { "Add Aurora from your project folder." },
                            setup_button("mcp-claude", "Claude Code")))
                        (row(2, listing::ICON_TERMINAL, "Codex", html! { "Use the CLI or add an entry to config.toml." },
                            setup_button("mcp-codex", "Codex")))
                        (row(0, listing::ICON_TERMINAL, "Visual Studio Code", html! { "Review the server in VS Code or copy its configuration." }, html! {
                            a.btn data-variant="outline" data-size="sm" data-mcp-vscode hidden { "Open in VS Code" }
                            (setup_button("mcp-vscode", "Visual Studio Code"))
                        }))
                        (row(3, listing::ICON_TERMINAL, "Gemini CLI", html! { "Add Aurora to your Gemini settings." },
                            setup_button("mcp-gemini", "Gemini CLI")))
                        (row(6, shell::ICON_MCP, "Other clients", html! { "Use the server URL and an Authorization header." },
                            setup_button("mcp-other", "other clients")))
                    }
                }

                (guide("mcp-env", "Client environment",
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
                    snippet("mcp-claude-command", &claude), html! {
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
                    }, html! {
                        a.btn data-variant="ghost" href="https://learn.chatgpt.com/docs/extend/mcp?surface=cli" { "Codex docs" }
                        (copy("mcp-codex-command", "Copy command"))
                    }))
                (guide("mcp-vscode", "Visual Studio Code", "Give VS Code access to AURORA_API_KEY. You can also add this entry to .vscode/mcp.json.",
                    snippet("mcp-vscode-json", &format!("{vscode:#}")), html! {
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
        },
    )
}
