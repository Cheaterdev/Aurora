//! Markup of the Settings page (see `settings.rs`). The tab bar is a row of
//! links, one address per tab; the current one is marked `aria-current`.

use aurora_store::settings::AddressSource;
use maud::{Markup, html};

use super::forms::{field_error, flash, label_text};
use aurora_store::auth::{Role, User};

use super::settings::{AccessData, McpData, NetworkData, PageData, TABS, UsersData, visible_tabs};
use super::view::{Frame, layout};
use super::{keys_view, listing, shell};

fn tab_bar(current: &str, owner: bool) -> Markup {
    html! {
        nav.settings-tabs aria-label="Settings sections" {
            @for (tab, name) in visible_tabs(owner) {
                a href={ "/settings/" (tab) } aria-current=[(*tab == current).then_some("page")] {
                    (name)
                }
            }
        }
    }
}

fn source_text(data: &NetworkData) -> Markup {
    match data.address.source {
        AddressSource::Flag => html! { "Set by the start flag. It cannot be changed here." },
        AddressSource::Stored => html! { "Saved here. It is used now." },
        AddressSource::None => html! {
            "Not set. Links stay relative and no run is handed to a worker."
        },
    }
}

fn locked_note(data: &NetworkData) -> Markup {
    html! {
        div.alert.settings-locked role="note" {
            (shell::icon(listing::ICON_INFO))
            h3 { "Set when the server started" }
            section {
                p {
                    "The address comes from " code { "--public-url" } " or "
                    code { "AURORA_PUBLIC_URL" } ", which win over a saved one. To change it "
                    "here, remove it from the start command and restart the server."
                }
                @if let Some(stored) = &data.address.stored {
                    p { "The saved address " code { (stored) } " is used once the flag is gone." }
                }
            }
        }
    }
}

fn address_form(data: &NetworkData) -> Markup {
    let locked = data.address.source == AddressSource::Flag;
    let value = data
        .typed
        .as_deref()
        .or(data.address.current.as_deref())
        .unwrap_or("");
    let described = if data.error.is_some() {
        "public-url-source public-url-hint public-url-error"
    } else {
        "public-url-source public-url-hint"
    };
    html! {
        form.settings-form method="post" action="/settings/network/public-address" data-busy="Saving\u{2026}" {
            input type="hidden" name="request_id" value=(data.request_id);
            div.field {
                label.label for="public-url" { (label_text("Public address", false)) }
                input.input #public-url type="text" name="public_url" value=(value)
                    inputmode="url" autocomplete="off" spellcheck="false" maxlength="2000"
                    placeholder="https://tracker.example.com"
                    aria-describedby=(described)
                    aria-invalid=[data.error.is_some().then_some("true")]
                    disabled[locked];
                p.hint #public-url-source data-source=(data.address.source.as_str()) {
                    (source_text(data))
                }
                p.hint #public-url-hint {
                    "The address people and workers use to reach this server. Links in agent "
                    "runs, the worker pairing command and the MCP setup use it. Changing between "
                    "http and https signs everyone out, you too."
                }
                (field_error("public-url", data.error.as_deref()))
            }
            @if !locked {
                div.row.settings-actions {
                    button.btn type="submit" name="action" value="save" { "Save" }
                    @if data.address.stored.is_some() {
                        button.btn type="submit" name="action" value="clear" data-variant="outline" {
                            "Clear"
                        }
                    }
                }
            }
        }
    }
}

fn on_off(on: bool) -> &'static str {
    if on { "On" } else { "Off" }
}

fn start_up(data: &NetworkData) -> Markup {
    let facts = &data.facts;
    html! {
        section.settings-group aria-labelledby="start-up-heading" {
            h3 #start-up-heading { "Set at start-up" }
            p.hint { "These change only with a restart, using the start flags." }
            dl.facts.settings-facts {
                div {
                    dt { "Listen address" }
                    dd {
                        @match facts.listen {
                            Some(addr) => code { (addr.ip()) },
                            None => "Not known",
                        }
                    }
                }
                div {
                    dt { "Port" }
                    dd {
                        @match facts.listen {
                            Some(addr) => code { (addr.port()) },
                            None => "Not known",
                        }
                    }
                }
                div {
                    dt { "TLS" }
                    dd {
                        (on_off(facts.tls))
                        @if facts.tls { span.hint { " \u{b7} this server answers https itself" } }
                    }
                }
                div {
                    dt { "Trust proxy" }
                    dd {
                        (on_off(facts.trust_proxy))
                        @if facts.trust_proxy {
                            span.hint { " \u{b7} client addresses come from X-Forwarded-For" }
                        }
                    }
                }
            }
        }
    }
}

fn network(data: &NetworkData) -> Markup {
    html! {
        (flash(data.notice, None))
        section.settings-group aria-labelledby="public-address-heading" {
            h3 #public-address-heading { "Public address" }
            @if data.address.source == AddressSource::Flag { (locked_note(data)) }
            (address_form(data))
        }
        (start_up(data))
    }
}

/// Stands in for the key in every configuration; an existing key's secret is
/// never shown.
const KEY_PLACEHOLDER: &str = "YOUR_AURORA_API_KEY";

fn copy_button(target: &str, label: &str) -> Markup {
    html! {
        button.btn type="button" data-variant="outline" data-size="sm"
            data-action="copy-text" data-copy=(target) {
            (shell::icon(listing::ICON_COPY)) span data-copy-label=(label) { (label) }
        }
    }
}

fn config_block(id: &str, title: &str, about: Markup, text: &str, label: &str) -> Markup {
    let heading = format!("{id}-heading");
    html! {
        div.settings-config aria-labelledby=(heading) role="group" {
            h4 #(heading) { (title) }
            p.hint { (about) }
            pre.connect-text { code #(id) tabindex="0" aria-label={ (title) " configuration" } { (text) } }
            div.row { (copy_button(id, label)) }
        }
    }
}

fn mcp_endpoint(data: &McpData) -> Markup {
    html! {
        section.settings-group aria-labelledby="mcp-endpoint-heading" {
            h3 #mcp-endpoint-heading { "Endpoint" }
            @match &data.endpoint {
                Some(endpoint) => {
                    pre.connect-text { code #mcp-tab-endpoint { (endpoint) } }
                    div.row { (copy_button("mcp-tab-endpoint", "Copy address")) }
                    p.hint { "Streamable HTTP. Clients send the key as " code { "Authorization: Bearer" } "." }
                }
                None => {
                    pre.connect-text { code #mcp-tab-endpoint { "/mcp" } }
                    p.hint #mcp-tab-no-address {
                        "This is the path on this server. No public address is set, so there is no "
                        "full address to give a client. Set it in "
                        a href="/settings/network" { "Settings \u{203a} Network" } "."
                    }
                }
            }
            @if data.owner {
            form.settings-form.settings-check method="post" action="/settings/mcp/check" data-busy="Checking\u{2026}" {
                div.row.settings-actions {
                    button.btn type="submit" data-variant="outline" aria-describedby="mcp-check-hint" {
                        "Check connection"
                    }
                }
                p.hint #mcp-check-hint {
                    @match &data.check_target {
                        Some(target) => {
                            "Sends one request from this server to " code { (target) }
                            " without a key and reports what came back."
                        }
                        None => "This server's own address is not known, so the check cannot run.",
                    }
                }
            }
            }
            @if let Some(checked) = &data.checked {
                @if checked.ok {
                    div.alert.flash.saved #mcp-check-result data-result="ok" role="status" {
                        h3 { "Connected" }
                        section { p { (checked.text) } }
                    }
                } @else {
                    div.alert.flash.error #mcp-check-result data-result="failed" data-variant="destructive" role="alert" {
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
}

fn mcp_clients(data: &McpData) -> Markup {
    let endpoint = data
        .endpoint
        .clone()
        .unwrap_or_else(|| "https://YOUR_AURORA_ADDRESS/mcp".into());
    let claude = format!(
        "claude mcp add --transport http aurora '{endpoint}' --header 'Authorization: Bearer {KEY_PLACEHOLDER}'"
    );
    let generic = serde_json::json!({
        "mcpServers": {
            "aurora": {
                "type": "http",
                "url": endpoint,
                "headers": { "Authorization": format!("Bearer {KEY_PLACEHOLDER}") }
            }
        }
    });
    html! {
        section.settings-group aria-labelledby="mcp-config-heading" {
            h3 #mcp-config-heading { "Client setup" }
            p.hint {
                "Replace " code { (KEY_PLACEHOLDER) } " with a key from "
                a href="/settings/keys" { "API keys" }
                ". A key's secret is shown once, when it is made, so create a new one if you no longer have it."
                @if data.endpoint.is_none() {
                    " Replace " code { "YOUR_AURORA_ADDRESS" } " too, or set the public address first."
                }
            }
            (config_block("mcp-tab-claude", "Claude Code", html! {
                "Run this in your project folder, then use " code { "/mcp" } " in Claude Code to see the connection."
            }, &claude, "Copy command"))
            (config_block("mcp-tab-json", "Other clients (JSON)", html! {
                "Merge this into the client's MCP settings file. Some clients name the field "
                code { "servers" } " instead of " code { "mcpServers" } "."
            }, &format!("{generic:#}"), "Copy JSON"))
        }
    }
}

/// The first sentence of a tool's description, for a short list.
fn first_sentence(text: &str) -> &str {
    match text.find(". ") {
        Some(end) => &text[..=end],
        None => text,
    }
}

fn mcp_tools(data: &McpData) -> Markup {
    html! {
        section.settings-group aria-labelledby="mcp-tools-heading" {
            h3 #mcp-tools-heading { "Tools (" (data.tools.len()) ")" }
            p.hint {
                "What the endpoint offers. A read key may use the read-only ones; an agent's key "
                "is limited to its projects."
            }
            ul.settings-tools #mcp-tab-tools {
                @for tool in &data.tools {
                    li {
                        code { (tool.name) }
                        @if tool.read_only {
                            span.badge data-variant="secondary" { "Read only" }
                        } @else {
                            span.badge data-variant="outline" { "Changes data" }
                        }
                        p.hint { (first_sentence(&tool.description)) }
                    }
                }
            }
        }
    }
}

fn mcp(data: &McpData) -> Markup {
    html! {
        (mcp_endpoint(data))
        (super::mcp_setup::panel(data.public.as_deref(), data.local_install))
        (mcp_clients(data))
        (mcp_tools(data))
    }
}

fn role_word(role: Role) -> &'static str {
    match role {
        Role::Owner => "Owner",
        Role::Member => "Member",
        Role::Agent => "Agent",
    }
}

fn kind_word(kind: &str) -> &'static str {
    match kind {
        "human" => "Person",
        "extension" => "Extension",
        _ => "Agent user",
    }
}

fn users_table(viewer: &User, data: &UsersData) -> Markup {
    html! {
        section.settings-group aria-labelledby="users-list-heading" {
            h3 #users-list-heading { (listing::count(data.users.len(), "user", "users")) }
            div.settings-users {
                div.table-wrap {
                table.table #users-table {
                    caption.sr-only { "Every user of this server" }
                    thead {
                        tr {
                            th scope="col" { "Name" }
                            th scope="col" { "Role" }
                            th scope="col" { "Kind" }
                            th scope="col" { "State" }
                        }
                    }
                    tbody {
                        @for user in &data.users {
                            tr data-user-id=(user.id) {
                                th scope="row" {
                                    span.settings-user {
                                        (keys_view::avatar(user))
                                        span { (user.name) }
                                        @if user.id == viewer.id { span.meta { "(you)" } }
                                    }
                                }
                                td { (role_word(user.role)) }
                                td { (kind_word(&user.kind)) }
                                td {
                                    @if user.disabled {
                                        span.badge data-variant="secondary" { "Disabled" }
                                    } @else {
                                        span.badge data-variant="outline" { "Active" }
                                    }
                                }
                            }
                        }
                    }
                }
                }
            }
            p.hint {
                "Roles cannot be changed and users cannot be switched off here: the server has no "
                "way to do either yet. Keys for a user are made in "
                a href="/settings/keys" { "API keys" } "."
            }
        }
    }
}

fn agent_user_form(data: &UsersData) -> Markup {
    let described = if data.error.is_some() {
        "agent-user-name-hint agent-user-name-error"
    } else {
        "agent-user-name-hint"
    };
    html! {
        section.settings-group aria-labelledby="add-agent-user-heading" {
            h3 #add-agent-user-heading { "Add an agent user" }
            form.settings-form method="post" action="/settings/users/agents" data-busy="Adding\u{2026}" {
                input type="hidden" name="request_id" value=(data.request_id);
                div.field {
                    label.label for="agent-user-name" { (label_text("Name", true)) }
                    input.input #agent-user-name type="text" name="name" required maxlength="100"
                        value=(data.typed.as_deref().unwrap_or("")) placeholder="ci-bot"
                        autocomplete="off" spellcheck="false" aria-describedby=(described)
                        aria-invalid=[data.error.is_some().then_some("true")];
                    p.hint #agent-user-name-hint {
                        "An agent user has no password and acts only through its keys. People "
                        "cannot be added here."
                    }
                    (field_error("agent-user-name", data.error.as_deref()))
                }
                div.row.settings-actions {
                    button.btn type="submit" { "Add agent user" }
                }
            }
        }
    }
}

fn users(viewer: &User, data: &UsersData) -> Markup {
    html! {
        (flash(data.notice, None))
        (users_table(viewer, data))
        (agent_user_form(data))
    }
}

/// One fact of the Access tab: its name, its value and the start flag that
/// sets it, if one does.
fn access_fact(id: &str, name: &str, value: Markup, flag: Option<&str>) -> Markup {
    html! {
        div #(id) {
            dt { (name) }
            dd {
                (value)
                @if let Some(flag) = flag {
                    span.hint { " \u{b7} " code { (flag) } }
                }
            }
        }
    }
}

/// A limit of 0 is off.
fn limit(count: u32, unit: &str) -> Markup {
    html! {
        @if count == 0 { "Off" } @else { (count) " " (unit) }
    }
}

fn access(data: &AccessData) -> Markup {
    let limits = &data.limits;
    let window = format!("failed sign-ins in {} minutes", data.signin_window_minutes);
    html! {
        div.alert.settings-locked role="note" {
            (shell::icon(listing::ICON_INFO))
            h3 { "Set when the server started" }
            section {
                p {
                    "None of these can be changed while the server runs. To change one, start the "
                    "server with the flag shown next to it (or its environment variable) and restart."
                }
            }
        }
        section.settings-group aria-labelledby="sign-in-heading" {
            h3 #sign-in-heading { "Sign-in" }
            dl.facts.settings-facts #access-sign-in {
                (access_fact("access-method", "People sign in with", html! {
                    "Name and password, at least " (data.min_password_chars) " characters"
                }, None))
                (access_fact("access-agents", "Agents and scripts use", html! {
                    "API keys, made in " a href="/settings/keys" { "API keys" }
                }, None))
                (access_fact("access-session", "A session ends", html! {
                    "After " (data.session_days) " days without use"
                }, None))
                (access_fact("access-secure-cookies", "Secure session cookie", html! {
                    (on_off(data.secure_cookies))
                    span.hint {
                        " \u{b7} on with " code { "--tls-cert" } " or an https "
                        a href="/settings/network" { "public address" }
                    }
                }, None))
                (access_fact("access-hsts", "Strict transport security", html! {
                    (on_off(data.hsts))
                }, Some("--tls-cert, --tls-key")))
            }
            p.hint {
                "A forgotten password is reset with " code { "aurora reset-password" }
                " while the server is stopped; it ends that person's sessions."
            }
        }
        section.settings-group aria-labelledby="rate-limits-heading" {
            h3 #rate-limits-heading { "Rate limits" }
            p.hint { "Counted in memory, so a restart resets them. 0 turns a limit off." }
            dl.facts.settings-facts #access-limits {
                (access_fact("limit-signin-user", "Per user name",
                    limit(limits.signin_per_user, &window), Some("--signin-failures-per-user")))
                (access_fact("limit-signin-address", "Per address",
                    limit(limits.signin_per_address, &window), Some("--signin-failures-per-address")))
                (access_fact("limit-api-key", "API calls per key",
                    limit(limits.api_per_key, "a minute"), Some("--api-rate-per-key")))
                (access_fact("limit-api-address", "API calls per address without a key",
                    limit(limits.api_per_address, "a minute"), Some("--api-rate-per-address")))
                (access_fact("access-trust-proxy", "Client address from X-Forwarded-For",
                    html! { (on_off(data.trust_proxy)) }, Some("--trust-proxy")))
            }
        }
    }
}

/// The Settings frame around one tab's panel. The panel holds the
/// `settings-tab-heading` the panel section is labelled by.
pub(super) fn frame(user: &User, tab: &str, owner: bool, panel: Markup) -> Markup {
    framed(Frame::new("Settings", "settings"), user, tab, owner, panel)
}

/// A page that keeps its own title and script behaviour (`data-page`) inside
/// the Settings frame, with `tab` marked: the Agents and Workers tabs and the
/// agent and context pages under Agents. The owner's tabs follow the role.
pub(super) fn tab_page(
    title: &str,
    page: &'static str,
    user: &User,
    tab: &str,
    panel: Markup,
) -> Markup {
    let owner = user.role == Role::Owner;
    framed(Frame::new(title, page), user, tab, owner, panel)
}

/// A tab's own head, as on API keys: the heading the panel is labelled by,
/// a line under it and the tools beside it.
pub(super) fn tab_head(title: &str, summary: Option<Markup>, tools: Markup) -> Markup {
    html! {
        div.page-head {
            div.page-title {
                h2 #settings-tab-heading { (title) }
                @if let Some(summary) = summary { p.meta { (summary) } }
            }
            div.page-tools { (tools) }
        }
    }
}

fn framed<'a>(
    mut frame: Frame<'a>,
    user: &'a User,
    tab: &str,
    owner: bool,
    panel: Markup,
) -> Markup {
    frame.user = Some(user);
    frame.sky = tab == "appearance";
    layout(
        &frame,
        html! {
            section.page.narrow-page.settings-page {
                (listing::head("Settings", None, html! {}))
                (tab_bar(tab, owner))
                section.settings-panel data-tab=(tab) aria-labelledby="settings-tab-heading" {
                    (panel)
                }
            }
        },
    )
}

pub fn page(data: &PageData) -> Markup {
    let name = TABS
        .iter()
        .find(|(tab, _)| *tab == data.tab)
        .map_or("", |(_, name)| *name);
    frame(
        &data.user,
        data.tab,
        data.owner,
        html! {
            h2 #settings-tab-heading { (name) }
            @if let Some(network_data) = &data.network {
                (network(network_data))
            } @else if let Some(access_data) = &data.access {
                (access(access_data))
            } @else if let Some(users_data) = &data.users {
                (users(&data.user, users_data))
            } @else if let Some(mcp_data) = &data.mcp {
                (mcp(mcp_data))
            }
        },
    )
}
