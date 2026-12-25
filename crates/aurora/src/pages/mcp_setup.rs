//! Connecting an assistant, shown in Settings › MCP (see `settings_view.rs`);
//! `/mcp-setup` only redirects there. In the owner's browser on the machine
//! that runs the server one button does it all (`install`). From anywhere
//! else a client is added by a line or a script and signs in through the
//! browser (`crate::oauth`). Clients refuse to sign in over plain http to
//! another machine; there the line and the script carry a new key instead.

use aurora_store::auth::{self as store_auth, ApiKey, Principal, Scope};
use aurora_store::{Store, StoreError, now_millis};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Json};
use maud::{Markup, html};
use serde_json::json;

use super::runs_view::ICON_CHECK;
use super::settings::{McpData, ServerFacts};
use super::settings_parts::card;
use super::{keys, listing, no_store, shell, time};
use crate::oauth;
use crate::routes::ApiResult;
use crate::shield::Peer;

pub(super) mod install;

use install::Client;

/// The script and the copied lines are for Claude Code under this name; a
/// sign-in names its key after the client.
const SCRIPT_KEY: &str = "Claude Code, by script";
/// Replaced by a new key when a line is copied.
const NEW_KEY: &str = "AURORA-NEW-KEY";

/// `GET /mcp-setup`: the setup moved to Settings › MCP.
pub(super) async fn page() -> Redirect {
    Redirect::to("/settings/mcp")
}

/// Whether the one-click connection is offered: only to the owner, and only
/// in a browser on the machine that runs the server.
pub(super) fn is_local(
    principal: &Principal,
    peer: Option<&Extension<ConnectInfo<Peer>>>,
    headers: &HeaderMap,
) -> bool {
    principal.is_owner() && install::is_local(peer, headers)
}

/// A connection that works, as its keys show it.
#[derive(Default)]
struct Linked {
    /// The newest key a client has used; for the page to notice a new one.
    latest: i64,
    keys: usize,
    last_used: Option<i64>,
    read_only: bool,
}

impl Linked {
    fn of<'a>(keys: impl Iterator<Item = &'a ApiKey>) -> Linked {
        keys.fold(Linked::default(), |mut found, key| {
            found.keys += 1;
            found.read_only = key.scope == Scope::Read;
            if key.last_used.is_some() {
                found.latest = found.latest.max(key.id);
            }
            found.last_used = found.last_used.max(key.last_used);
            found
        })
    }
}

#[derive(Default)]
pub(super) struct Setup {
    /// Where clients reach this server, without `/mcp`.
    address: String,
    /// The address is the public one; otherwise the script puts the browser's
    /// own there.
    public: bool,
    local: bool,
    /// Clients can sign in at the address; otherwise they need a key.
    signs_in: bool,
    windows: bool,
    /// Claude Code and Codex on this machine.
    claude: Linked,
    codex: Linked,
    /// Claude Code on other machines.
    elsewhere: Linked,
    /// Entries of single folders gave way to the new connection.
    replaced: bool,
    now: i64,
}

/// The public address when it may go into a shell command. The address goes
/// into shell commands as well as JSON, so only plain URL characters are let
/// through; otherwise the page falls back as if none were set.
fn shell_safe_public(store: &Store) -> Option<String> {
    store.public_url().filter(|url| {
        url.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~:/[]".contains(&b))
    })
}

fn is_elsewhere(key: &ApiKey) -> bool {
    key.revoked.is_none() && (key.name == SCRIPT_KEY || key.name == oauth::key_name("Claude Code"))
}

pub(super) async fn load(
    store: &Store,
    principal: Principal,
    facts: &ServerFacts,
    local: bool,
    headers: &HeaderMap,
    done: Option<&str>,
) -> Result<Setup, StoreError> {
    let keys = store
        .read(move |c| store_auth::list_keys(c, &principal, principal.user_id))
        .await?;
    let on_this = |client: Client| {
        Linked::of(
            keys.iter()
                .filter(|key| key.revoked.is_none() && key.name == client.key_name()),
        )
    };
    let public = shell_safe_public(store);
    let address = public
        .as_deref()
        .map(|url| url.trim_end_matches('/').to_string())
        .unwrap_or_else(|| oauth::address(store, headers, Some(facts)));
    Ok(Setup {
        signs_in: oauth::can_sign_in(&address),
        address,
        public: public.is_some(),
        local,
        windows: headers
            .get(header::USER_AGENT)
            .and_then(|agent| agent.to_str().ok())
            .is_some_and(|agent| agent.contains("Windows")),
        claude: on_this(Client::Claude),
        codex: on_this(Client::Codex),
        elsewhere: Linked::of(keys.iter().filter(|key| is_elsewhere(key))),
        replaced: done == Some("replaced"),
        now: now_millis(),
    })
}

/// `GET /mcp-setup/status`: lets a waiting page notice a client that
/// connected from another machine.
pub(super) async fn status(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<Response> {
    let keys = store
        .read(move |c| store_auth::list_keys(c, &principal, principal.user_id))
        .await?;
    let found = Linked::of(keys.iter().filter(|key| is_elsewhere(key)));
    Ok(no_store(
        Json(json!({"latest": found.latest})).into_response(),
    ))
}

/// `POST /mcp-setup/script`: the file to double-click on a Windows machine.
pub(super) async fn script(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let address = keys::server_address(&store, &headers);
    let key = if oauth::can_sign_in(&address) {
        None
    } else {
        let made = store
            .write(move |tx| {
                let now = now_millis();
                let own = principal.user_id;
                // Those of scripts that were downloaded and never run.
                for key in store_auth::list_keys(tx, &principal, own)? {
                    if key.revoked.is_none() && key.last_used.is_none() && key.name == SCRIPT_KEY {
                        store_auth::revoke_key(tx, now, &principal, key.id)?;
                    }
                }
                store_auth::create_key(tx, now, &principal, own, SCRIPT_KEY, Scope::Write)
            })
            .await?;
        Some(made.key)
    };
    Ok(no_store(
        (
            [
                (header::CONTENT_TYPE, "application/octet-stream"),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"connect-aurora.cmd\"",
                ),
            ],
            windows_script(&address, key.as_deref()),
        )
            .into_response(),
    ))
}

/// The file removes itself once it has worked: the last line leaves the batch
/// context first, so that cmd does not look for the next line in it.
fn windows_script(address: &str, key: Option<&str>) -> String {
    let (header, sign_in) = match key {
        Some(key) => (
            format!(" --header \"Authorization: Bearer {key}\""),
            String::new(),
        ),
        None => (
            String::new(),
            "echo Your browser asks whether Claude Code may use Aurora. Press Allow there.\n\
             call claude mcp login aurora || goto failed\n"
                .to_string(),
        ),
    };
    format!(
        "@echo off\n\
         setlocal\n\
         title Connect Claude Code to Aurora\n\
         set \"PATH=%PATH%;%USERPROFILE%\\.local\\bin;%APPDATA%\\npm\"\n\
         where claude >nul 2>nul || goto missing\n\
         call claude mcp remove --scope user aurora >nul 2>nul\n\
         call claude mcp add --scope user --transport http aurora \"{address}/mcp\"{header} >nul || goto failed\n\
         {sign_in}\
         echo.\n\
         echo Done. Claude Code is connected to Aurora.\n\
         timeout /t 5 >nul 2>nul\n\
         (goto) 2>nul & del \"%~f0\"\n\
         :missing\n\
         echo Claude Code is not installed on this computer.\n\
         echo Install it from https://claude.com/claude-code and run this file again.\n\
         pause\n\
         exit /b 1\n\
         :failed\n\
         echo.\n\
         echo Claude Code could not be connected. Run this file again to try once more.\n\
         pause\n\
         exit /b 1\n"
    )
    .replace('\n', "\r\n")
}

// ---- the page ----

fn copy(id: &str, label: &str) -> Markup {
    html! {
        button.btn type="button" data-variant="outline" data-size="sm"
            data-action="copy-text" data-copy=(id) {
            (shell::icon(listing::ICON_COPY)) span data-copy-label=(label) { (label) }
        }
    }
}

/// Copies `line`, with a new key named after `app` where it asks for one.
fn copy_line(app: &str, line: &str, primary: bool, small: bool) -> Markup {
    html! {
        button.btn type="button" data-variant=[(!primary).then_some("outline")]
            data-size=[small.then_some("sm")] data-action="copy-mcp-line" data-app=(app)
            data-line=(line) aria-label={ "Copy one line for " (app) } {
            (shell::icon(listing::ICON_COPY)) span data-copy-label="Copy one line" { "Copy one line" }
        }
    }
}

/// One line that works in PowerShell, bash and zsh alike.
fn claude_line(setup: &Setup) -> String {
    let start = format!(
        "claude mcp remove --scope user aurora; claude mcp add --scope user --transport http aurora \"{}/mcp\"",
        setup.address
    );
    if setup.signs_in {
        format!("{start}; claude mcp login aurora")
    } else {
        format!("{start} --header \"Authorization: Bearer {NEW_KEY}\"")
    }
}

fn last_used(linked: &Linked, now: i64) -> Markup {
    html! {
        @if let Some(then) = linked.last_used { "last used " (time::ago(now, then)) }
        @else { "not used yet" }
    }
}

fn connected(words: Markup) -> Markup {
    html! {
        p.mcp-state data-connected {
            (shell::icon(ICON_CHECK))
            span { (words) }
        }
    }
}

fn claude_here(setup: &Setup) -> Markup {
    let linked = &setup.claude;
    let on = linked.keys > 0;
    html! {
        div {
            h2 #mcp-claude-heading { "Claude Code" }
            div data-mcp-shown {
                @if on {
                    (connected(html! {
                        "Connected" @if linked.read_only { ", read only" } ", " (last_used(linked, setup.now))
                    }))
                } @else { p { "Not connected on this computer" } }
            }
            p.mcp-state data-mcp-busy hidden {
                span.work-spin aria-hidden="true" {} "Connecting\u{2026}"
            }
        }
        div.mcp-acts {
            @if on {
                button.btn type="button" data-action="open-mcp-client" data-client="claude" {
                    (shell::icon(listing::ICON_TERMINAL)) "Open Claude Code"
                }
            } @else {
                button.btn type="button" data-action="connect-mcp-client" data-client="claude" data-scope="write" {
                    (shell::icon(listing::ICON_PLUG)) "Connect"
                }
            }
            (listing::menu("mcp-claude-menu", "Claude Code", html! {
                @if on {
                    button role="menuitem" type="button" data-action="connect-mcp-client" data-client="claude"
                        data-scope=(if linked.read_only { "read" } else { "write" }) {
                        (shell::icon(listing::ICON_ROTATE)) "Connect again"
                    }
                    @if linked.read_only {
                        button role="menuitem" type="button" data-action="connect-mcp-client" data-client="claude" data-scope="write" {
                            (shell::icon(listing::ICON_EDIT)) "Let it make changes"
                        }
                    } @else {
                        button role="menuitem" type="button" data-action="connect-mcp-client" data-client="claude" data-scope="read" {
                            (shell::icon(listing::ICON_EYE)) "Make it read-only"
                        }
                    }
                    hr role="separator";
                    button.danger-item role="menuitem" type="button" data-action="disconnect-mcp-client" data-client="claude" {
                        (shell::icon(listing::ICON_BAN)) "Disconnect"
                    }
                } @else {
                    button role="menuitem" type="button" data-action="connect-mcp-client" data-client="claude" data-scope="read" {
                        (shell::icon(listing::ICON_EYE)) "Connect read-only"
                    }
                }
            }))
        }
    }
}

fn claude_elsewhere(setup: &Setup) -> Markup {
    let linked = &setup.elsewhere;
    html! {
        div {
            h2 #mcp-claude-heading { "Claude Code" }
            div data-mcp-shown {
                @if linked.latest > 0 {
                    (connected(html! { "Connected, " (last_used(linked, setup.now)) }))
                } @else { p { "Not connected on your computer" } }
            }
            p.mcp-state data-mcp-busy hidden {
                span.work-spin aria-hidden="true" {} span { "Waiting for Claude Code\u{2026}" }
            }
        }
        div.mcp-acts {
            (copy_line("Claude Code", &claude_line(setup), !setup.windows, false))
            @if setup.windows {
                form method="post" action="/mcp-setup/script" data-mcp-script {
                    button.btn type="submit" {
                        (shell::icon(listing::ICON_DOWNLOAD)) "Download script"
                    }
                }
            }
        }
    }
}

fn claude_note(setup: &Setup) -> Markup {
    html! {
        p.mcp-note {
            @if setup.local && setup.claude.keys > 0 {
                "Claude Code windows that are already open see Aurora after a restart."
                @if setup.replaced { " Older Aurora entries of single folders were replaced." }
            } @else if setup.local {
                "Adds Aurora to all your projects. Claude Code then works here as you."
            } @else {
                @if setup.windows {
                    "Double-click " strong { "connect-aurora.cmd" } " in your downloads. "
                } @else { "Paste the line in a terminal. " }
                @if setup.signs_in {
                    "It adds Aurora to Claude Code, then this browser asks you to allow it. There is no key in it."
                } @else {
                    "Everything is filled in. Do not share it: it holds a key that works as you."
                }
            }
        }
    }
}

fn claude_card(setup: &Setup) -> Markup {
    html! {
        section.card.dash-card.mcp-main aria-labelledby="mcp-claude-heading" data-mcp-client="claude"
            data-mcp-latest=[(!setup.local).then_some(setup.elsewhere.latest)] {
            section {
                (listing::tile(4, listing::ICON_TERMINAL))
                @if setup.local { (claude_here(setup)) } @else { (claude_elsewhere(setup)) }
            }
            div.alert data-variant="destructive" role="alert" data-mcp-failed hidden {
                (shell::icon(listing::ICON_WARN))
                h3 { "That did not work" }
                section {
                    p {
                        span data-mcp-why {} " "
                        a href="https://claude.com/claude-code" data-mcp-missing hidden { "Get Claude Code" }
                    }
                }
            }
            (claude_note(setup))
        }
    }
}

fn app(hue: usize, icon: &str, name: &str, about: Markup, action: Markup) -> Markup {
    html! {
        li {
            (listing::tile(hue, icon))
            div.val-what {
                span.val-name { (name) }
                span.val-meta { (about) }
            }
            div.mcp-acts { (action) }
        }
    }
}

fn codex(setup: &Setup) -> Markup {
    let linked = &setup.codex;
    if !setup.local {
        let line = format!(
            "codex mcp add aurora --url \"{}/mcp\"; codex mcp login aurora",
            setup.address
        );
        return app(
            2,
            listing::ICON_TERMINAL,
            "Codex",
            html! { "Terminal, desktop app and editor" },
            if setup.signs_in {
                copy_line("Codex", &line, false, true)
            } else {
                show("Show", "Codex")
            },
        );
    }
    let on = linked.keys > 0;
    let connect = |words: &str| {
        html! {
            button.btn type="button" data-variant="outline" data-size="sm" data-action="connect-mcp-client"
                data-client="codex" data-scope="write" aria-label={ (words) " Codex" } {
                (shell::icon(listing::ICON_PLUG)) (words)
            }
        }
    };
    app(
        2,
        listing::ICON_TERMINAL,
        "Codex",
        html! {
            @if on { "Connected, " (last_used(linked, setup.now)) }
            @else { "Terminal, desktop app and editor" }
        },
        html! {
            @if on {
                (listing::menu("mcp-codex-menu", "Codex", html! {
                    button role="menuitem" type="button" data-action="connect-mcp-client" data-client="codex" data-scope="write" {
                        (shell::icon(listing::ICON_ROTATE)) "Connect again"
                    }
                    button.danger-item role="menuitem" type="button" data-action="disconnect-mcp-client" data-client="codex" {
                        (shell::icon(listing::ICON_BAN)) "Disconnect"
                    }
                }))
            } @else { (connect("Connect")) }
        },
    )
}

fn show(label: &str, app: &str) -> Markup {
    html! {
        button.btn type="button" data-variant="outline" data-size="sm" data-action="open-dialog"
            data-dialog="mcp-other" aria-controls="mcp-other" aria-haspopup="dialog"
            aria-label={ (label) " the address and a key for " (app) } { (label) }
    }
}

fn other_apps(setup: &Setup) -> Markup {
    let address = &setup.address;
    let gemini = if setup.signs_in {
        format!("gemini mcp add --scope user --transport http aurora \"{address}/mcp\"")
    } else {
        format!(
            "gemini mcp add --scope user --transport http --header \"Authorization: Bearer {NEW_KEY}\" aurora \"{address}/mcp\""
        )
    };
    let mut entry = json!({"name": "aurora", "type": "http", "url": format!("{address}/mcp")});
    if !setup.signs_in {
        entry["headers"] = json!({"Authorization": format!("Bearer {NEW_KEY}")});
    }
    card(
        "mcp-apps-heading",
        "Other apps",
        None,
        "Each gets its own access, made for you",
        html! {},
        html! {
            section {
                ul.val-rows.set-notes {
                    (codex(setup))
                    (app(0, listing::ICON_TERMINAL, "Visual Studio Code",
                        html! { "Opens it and asks you to confirm" }, html! {
                            button.btn type="button" data-variant="outline" data-size="sm"
                                data-action="open-vscode-mcp" data-app="VS Code" data-line=(entry)
                                aria-label="Connect Visual Studio Code" {
                                (shell::icon(listing::ICON_PLUG)) "Connect"
                            }
                        }))
                    (app(3, listing::ICON_TERMINAL, "Gemini CLI", html! { "One line for the terminal" },
                        copy_line("Gemini CLI", &gemini, false, true)))
                    (app(5, listing::ICON_KEY, "Something else", html! { "The address and a key to paste" },
                        show("Show", "another app")))
                }
            }
        },
    )
}

fn checked(data: &McpData) -> Markup {
    html! {
        @if let Some(checked) = &data.checked {
            @if checked.ok {
                p.set-ok #mcp-check-result data-result="ok" role="status" {
                    (shell::icon(ICON_CHECK)) "Connected. " (checked.text)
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
}

/// The address and, for an app that cannot sign in, a key to paste.
fn other_dialog(data: &McpData) -> Markup {
    let setup = &data.setup;
    let about = data
        .check_target
        .as_ref()
        .map(|target| format!("Sends one request without a key to {target}"));
    listing::dialog(
        "mcp-other",
        data.checked.is_some(),
        html! {
            div {
                (listing::dialog_parts("mcp-other", "Connect another app",
                    "Any app that speaks MCP over Streamable HTTP.", html! {
                    section {
                        div.field {
                            span.label { "Address" }
                            div.val-cmdline {
                                code #mcp-endpoint data-mcp-snippet { (setup.address) "/mcp" }
                                (copy("mcp-endpoint", "Copy"))
                            }
                            @if !setup.public {
                                p.hint #mcp-tab-no-address {
                                    "No public address is set, so this works only where you opened Aurora now. "
                                    @if data.owner {
                                        "For others, " a href="/settings/network" { "set the public address" } "."
                                    }
                                }
                            }
                            @if setup.signs_in {
                                p.hint { "An app that can sign in needs only this. For any other, make a key." }
                            }
                        }
                        (checked(data))
                        form data-form="mcp-key" {
                            div.field {
                                label for="mcp-key-name" { "Key for" }
                                input.input #mcp-key-name name="name" required maxlength="80"
                                    autocomplete="off" value="Another app";
                            }
                            (super::keys_view::scope_choice(Scope::Write))
                            p.field-msg role="alert" {}
                            button.btn type="submit" data-variant="outline" data-size="sm" {
                                (shell::icon(listing::ICON_KEY)) "Make a key"
                            }
                        }
                        div #mcp-key-result hidden {
                            p.hint { "Shown only now. Paste it in the app\u{2019}s private settings." }
                            div.field {
                                span.label { "Header" }
                                div.val-cmdline {
                                    code #mcp-fresh-header data-mcp-fresh="Authorization: Bearer KEY" tabindex="0" {}
                                    (copy("mcp-fresh-header", "Copy"))
                                }
                            }
                            details {
                                summary { "Codex config.toml" }
                                pre.connect-text {
                                    code #mcp-fresh-codex tabindex="0" data-mcp-fresh="[mcp_servers.aurora]\nurl = \"ADDRESS\"\nhttp_headers = { Authorization = \"Bearer KEY\" }" {}
                                }
                                (copy("mcp-fresh-codex", "Copy"))
                            }
                        }
                    }
                    footer {
                        @if data.owner {
                            form method="post" action="/settings/mcp/check" data-busy="Checking\u{2026}" {
                                button.btn type="submit" data-variant="outline" title=[about.as_deref()] {
                                    (shell::icon(listing::ICON_ROTATE)) "Check connection"
                                }
                            }
                        }
                        button.btn type="button" data-action="close-dialog" { "Done" }
                    }
                }))
            }
        },
    )
}

/// For a browser that does not let the page copy: on plain http it cannot.
fn line_dialog() -> Markup {
    listing::dialog(
        "mcp-line",
        false,
        html! {
            div {
                (listing::dialog_parts("mcp-line", "Copy this line",
                    "This browser does not let the page copy it. Select it and paste it in a terminal.", html! {
                    section { pre.connect-text { code #mcp-line-text tabindex="0" {} } }
                    footer { button.btn type="button" data-action="close-dialog" { "Done" } }
                }))
            }
        },
    )
}

/// The clients of Settings › MCP. Without a public address the script puts
/// the browser's own origin into the lines.
pub(super) fn panel(data: &McpData) -> Markup {
    let setup = &data.setup;
    html! {
        div.val-stack data-mcp-setup=(setup.address) data-mcp-browser-origin[!setup.public] {
            (claude_card(setup))
            (other_apps(setup))
            (other_dialog(data))
            (line_dialog())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::windows_script;

    #[test]
    fn the_script_carries_a_key_only_when_given_one() {
        let plain = windows_script("https://aurora.example", None);
        assert!(plain.contains("aurora \"https://aurora.example/mcp\" >nul"));
        assert!(plain.contains("claude mcp login aurora"));
        assert!(!plain.contains("Authorization"));

        let keyed = windows_script("http://10.0.0.5:8787", Some("aur_test"));
        assert!(keyed.contains("--header \"Authorization: Bearer aur_test\""));
        assert!(!keyed.contains("mcp login"));
        assert_eq!(keyed.matches('\n').count(), keyed.matches("\r\n").count());
    }
}
