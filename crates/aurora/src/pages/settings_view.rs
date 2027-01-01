//! Markup of the Settings page (see `settings.rs`). The list at the left has one
//! address per tab; the current one is marked `aria-current`. The head is the
//! same on every tab; a tab is a stack of cards built from `settings_parts.rs`.

use aurora_store::settings::AddressSource;
use maud::{Markup, html};

use super::forms::{field_error, flash};
use aurora_store::auth::{Role, User};

use super::project_settings_view::{ICON_BACK, ICON_CHEVRON};
use super::settings::{
    AccessData, McpData, NetworkData, PageData, UsersData, tab_named, visible_groups,
};
use super::settings_parts::{
    at_start, avatar, card, fact, how_button, how_dialog, on_off, open_button, state,
};
use super::view::{Frame, layout};
use super::{listing, shell};

/// The id of the list. On a phone the list is shown alone while the address
/// ends in it.
const SECTIONS: &str = "sections";

fn section_list(current: &str, owner: bool) -> Markup {
    html! {
        nav.set-nav id=(SECTIONS) aria-label="Settings sections" {
            @for (group, tabs) in visible_groups(owner) {
                div.window-group {
                    p { (group) }
                    @for tab in tabs {
                        a href={ "/settings/" (tab.id) } aria-current=[(tab.id == current).then_some("page")] {
                            (shell::icon(tab.icon))
                            span { (tab.name) }
                            (shell::icon(ICON_CHEVRON))
                        }
                    }
                }
            }
        }
    }
}

fn source_text(data: &NetworkData) -> &'static str {
    match data.address.source {
        AddressSource::Flag => "Set by the start flag. It cannot be changed here.",
        AddressSource::Stored => {
            "Links in agent runs, worker pairing and MCP setup use it. Changing between http and \
             https signs everyone out."
        }
        AddressSource::None => {
            "Not set: links stay relative, and no run is handed to a worker. Changing between \
             http and https signs everyone out."
        }
    }
}

fn locked_note(data: &NetworkData) -> Markup {
    html! {
        div.alert role="note" {
            (shell::icon(super::settings_parts::ICON_LOCK))
            h3 { "Set when the server started" }
            section {
                p {
                    code { "--public-url" } " or " code { "AURORA_PUBLIC_URL" }
                    " wins over a saved address. Remove it from the start command and restart to "
                    "change the address here."
                }
                @if let Some(stored) = &data.address.stored {
                    p { "The saved address " code { (stored) } " is used once the flag is gone." }
                }
            }
        }
    }
}

fn address_card(data: &NetworkData) -> Markup {
    let locked = data.address.source == AddressSource::Flag;
    let value = data
        .typed
        .as_deref()
        .or(data.address.current.as_deref())
        .unwrap_or("");
    let described = if data.error.is_some() {
        "public-url-source public-url-error"
    } else {
        "public-url-source"
    };
    let inner = html! {
        section {
            @if locked { (locked_note(data)) }
            div.field {
                label.label for="public-url" { "Address" }
                input.input #public-url type="text" name="public_url" value=(value)
                    inputmode="url" autocomplete="off" spellcheck="false" maxlength="2000"
                    placeholder="https://tracker.example.com"
                    aria-describedby=(described)
                    aria-invalid=[data.error.is_some().then_some("true")]
                    disabled[locked];
                (field_error("public-url", data.error.as_deref()))
                p.hint #public-url-source data-source=(data.address.source.as_str()) {
                    (source_text(data))
                }
            }
        }
        @if !locked {
            footer {
                // Save first: Enter in the field presses the first button.
                button.btn type="submit" name="action" value="save" { "Save" }
                @if data.address.stored.is_some() {
                    button.btn.set-before type="submit" name="action" value="clear" data-variant="outline" {
                        "Clear"
                    }
                }
            }
        }
    };
    html! {
        form method="post" action="/settings/network/public-address" data-busy="Saving\u{2026}" {
            input type="hidden" name="request_id" value=(data.request_id);
            (card("public-address-heading", "Public address", None,
                "What people and workers type to reach this server", html! {}, inner))
        }
    }
}

fn network(data: &NetworkData) -> Markup {
    let facts = &data.facts;
    let part = |text: Option<String>| {
        html! {
            @match text { Some(text) => code { (text) }, None => "Not known" }
        }
    };
    html! {
        (flash(data.notice, None))
        (address_card(data))
        (card("start-up-heading", "Connection", None, "How this server listens", at_start(), html! {
            section {
                dl.set-facts {
                    (fact("start-listen", "Listen address",
                        part(facts.listen.map(|addr| addr.ip().to_string())),
                        html! {
                            @if let Some(addr) = facts.listen {
                                (if addr.ip().is_loopback() { "this machine only" } else { "open to the network" })
                            }
                        }, Some("--host")))
                    (fact("start-port", "Port",
                        part(facts.listen.map(|addr| addr.port().to_string())), html! {}, Some("--port")))
                    (fact("start-tls", "TLS", on_off(facts.tls),
                        html! { (if facts.tls { "answers https itself" } else { "a proxy may add it" }) },
                        Some("--tls-cert, --tls-key")))
                    (fact("start-proxy", "Trust proxy", on_off(facts.trust_proxy),
                        html! {
                            (if facts.trust_proxy { "client address from X-Forwarded-For" } else { "client address as seen" })
                        }, Some("--trust-proxy")))
                }
            }
        }))
    }
}

/// The first sentence of a tool's description, for a short list.
fn first_sentence(text: &str) -> &str {
    match text.find(". ") {
        Some(end) => &text[..=end],
        None => text,
    }
}

/// How many tools show before "Show all".
const TOOLS_SHOWN: usize = 6;

fn mcp_tools(data: &McpData) -> Markup {
    let total = data.tools.len();
    let more = total > TOOLS_SHOWN;
    let tools = html! {
        (listing::filter("Filter tools", "Filter tools by name or words"))
        (listing::rules_menu("tool-filter", "Show", &[("A tool can", vec![
            ("access", "read".into(), html! { (shell::icon(listing::ICON_EYE)) "Read" }),
            ("access", "write".into(), html! { (shell::icon(listing::ICON_EDIT)) "Write" }),
        ])]))
    };
    html! {
        div #list-page {
            (card("mcp-tools-heading", "Tools", Some(total),
                "What a client can do; a read key gets only the read ones", tools, html! {
                section {
                    ul.val-rows.set-tools-list #mcp-tab-tools data-collapsed[more] {
                        @for tool in &data.tools {
                            @let about = first_sentence(&tool.description);
                            li data-access=(if tool.read_only { "read" } else { "write" })
                                data-filter=(format!("{} {about}", tool.name).to_lowercase()) {
                                code.val-command { (tool.name) }
                                span.val-meta { (about) }
                                (access_chip(!tool.read_only))
                            }
                        }
                    }
                    @if more {
                        button.btn data-variant="ghost" data-size="sm" type="button"
                            data-action="show-all-rows" data-list="mcp-tab-tools" {
                            "Show all " (total)
                        }
                    }
                    (listing::none_found("tool", "Try other words, or clear the filter."))
                }
            }))
        }
    }
}

/// What a key or a tool may do.
pub(super) fn access_chip(writes: bool) -> Markup {
    html! {
        span.val-chip {
            (shell::icon(if writes { listing::ICON_EDIT } else { listing::ICON_EYE }))
            (if writes { "Write" } else { "Read" })
        }
    }
}

fn mcp(data: &McpData) -> Markup {
    html! {
        (super::mcp_setup::panel(data))
        (mcp_tools(data))
    }
}

/// "Person · Owner", "Agent user".
fn user_line(user: &User) -> &'static str {
    match (user.kind.as_str(), user.role) {
        ("human", Role::Owner) => "Person \u{b7} Owner",
        ("human", _) => "Person \u{b7} Member",
        ("extension", _) => "Extension",
        _ => "Agent user",
    }
}

fn users(viewer: &User, data: &UsersData) -> Markup {
    html! {
        (flash(data.notice, None))
        (card("users-list-heading", "Users", Some(data.users.len()),
            "People sign in; agent users act only through their keys",
            open_button("new-agent-user", "New agent user"), html! {
            section {
                ul.val-rows.set-users #users-table {
                    @for user in &data.users {
                        @let keys = data.keys.get(&user.id).map_or(0, |n| usize::try_from(*n).unwrap_or(0));
                        li data-user-id=(user.id) data-off[user.disabled] {
                            (avatar(user))
                            div.val-what {
                                span.val-name {
                                    span { (user.name) }
                                    @if user.id == viewer.id { span.set-you { " (you)" } }
                                }
                                span.val-meta { (user_line(user)) }
                            }
                            span.val-fact.val-wide {
                                @if keys > 0 {
                                    a href={ "/settings/keys#user-" (user.id) } {
                                        (listing::count(keys, "key", "keys"))
                                    }
                                } @else { "no keys" }
                            }
                            (if user.disabled { state("off", "Disabled") } else { state("on", "Active") })
                        }
                    }
                }
            }
        }))
        (agent_user_dialog(data))
    }
}

fn agent_user_dialog(data: &UsersData) -> Markup {
    listing::dialog(
        "new-agent-user",
        data.error.is_some(),
        html! {
            form method="post" action="/settings/users/agents" data-busy="Adding\u{2026}" {
                input type="hidden" name="request_id" value=(data.request_id);
                (listing::dialog_parts("new-agent-user", "New agent user",
                    "It has no password and acts only through its keys.", html! {
                    section {
                        div.field {
                            label.label for="agent-user-name" { "Name" }
                            input.input #agent-user-name type="text" name="name" required maxlength="100"
                                value=(data.typed.as_deref().unwrap_or("")) placeholder="ci-bot"
                                autocomplete="off" spellcheck="false"
                                aria-describedby=[data.error.is_some().then_some("agent-user-name-error")]
                                aria-invalid=[data.error.is_some().then_some("true")];
                            (field_error("agent-user-name", data.error.as_deref()))
                        }
                    }
                    footer {
                        (listing::cancel())
                        button.btn type="submit" { "Add agent user" }
                    }
                }))
            }
        },
    )
}

/// A limit of 0 is off.
fn limit(count: u32) -> Markup {
    html! { @if count == 0 { (state("off", "Off")) } @else { strong { (count) } } }
}

fn access(data: &AccessData) -> Markup {
    let limits = &data.limits;
    let window = format!("in {} minutes", data.signin_window_minutes);
    let note = |count: u32, words: &str| html! { @if count > 0 { (words) } };
    html! {
        (card("sign-in-heading", "Sign-in", None, "How people and programs get in", at_start(), html! {
            section {
                dl.set-facts #access-sign-in {
                    (fact("access-method", "People", html! { "Name and password" },
                        html! { "at least " (data.min_password_chars) " characters" }, None))
                    (fact("access-agents", "Programs", html! { "API keys" },
                        html! { a href="/settings/keys" { "see API keys" } }, None))
                    (fact("access-session", "A session ends",
                        html! { "After " (data.session_days) " days" }, html! { "without use" }, None))
                    (fact("access-secure-cookies", "Secure cookie", on_off(data.secure_cookies),
                        html! { "follows the https address" }, None))
                    (fact("access-hsts", "Strict transport security", on_off(data.hsts),
                        html! { "on with TLS" }, Some("--tls-cert, --tls-key")))
                }
            }
        }))
        (card("rate-limits-heading", "Limits", None,
            "What stops guessing and flooding; a restart resets the counts", at_start(), html! {
            section {
                dl.set-facts #access-limits {
                    (fact("limit-signin-user", "Failed sign-ins, per user", limit(limits.signin_per_user),
                        note(limits.signin_per_user, &window), Some("--signin-failures-per-user")))
                    (fact("limit-signin-address", "Failed sign-ins, per address",
                        limit(limits.signin_per_address), note(limits.signin_per_address, &window),
                        Some("--signin-failures-per-address")))
                    (fact("limit-api-key", "API calls, per key", limit(limits.api_per_key),
                        note(limits.api_per_key, "a minute"), Some("--api-rate-per-key")))
                    (fact("limit-api-address", "API calls, without a key", limit(limits.api_per_address),
                        note(limits.api_per_address, "a minute, per address"), Some("--api-rate-per-address")))
                }
            }
        }))
    }
}

/// One tab of Settings, with the shared head and its "How it works". `page`
/// is what the script picks its behaviour from.
pub(super) fn tab(page: &'static str, user: &User, tab: &str, panel: Markup) -> Markup {
    let name = tab_named(tab).map_or("", |tab| tab.name);
    let title = format!("{name} \u{b7} Settings");
    framed(
        Frame::new(&title, page),
        user,
        tab,
        html! {
            // The list names the section for the eye.
            h2.sr-only #settings-tab-heading { (name) }
            div.val-stack { (panel) }
        },
    )
}

/// A page under a tab that keeps its own title and heading: Teams.
pub(super) fn tab_page(
    title: &str,
    page: &'static str,
    user: &User,
    tab: &str,
    panel: Markup,
) -> Markup {
    framed(Frame::new(title, page), user, tab, panel)
}

/// The head of a page under a tab: the heading the panel is labelled by,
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

fn framed<'a>(mut frame: Frame<'a>, user: &'a User, tab: &str, panel: Markup) -> Markup {
    let owner = user.role == Role::Owner;
    let about = if owner {
        "This server and who may use it"
    } else {
        "Your keys, your look and what you can connect"
    };
    frame.user = Some(user);
    frame.sky = tab == "appearance";
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.cards-page.settings-page {
                (listing::head("Settings", Some(html! { (about) }), how_button()))
                div.set-page {
                    (section_list(tab, owner))
                    section.settings-panel data-tab=(tab) aria-labelledby="settings-tab-heading" {
                        a.window-back.phone-only href={ "#" (SECTIONS) } { (shell::icon(ICON_BACK)) "Settings" }
                        (panel)
                    }
                }
                (how_dialog(tab))
            }
        },
    )
}

pub fn page(data: &PageData) -> Markup {
    let panel = if let Some(network_data) = &data.network {
        network(network_data)
    } else if let Some(access_data) = &data.access {
        access(access_data)
    } else if let Some(users_data) = &data.users {
        users(&data.user, users_data)
    } else if let Some(mcp_data) = &data.mcp {
        mcp(mcp_data)
    } else {
        super::artifact_settings::view(data)
    };
    tab("settings", &data.user, data.tab, panel)
}
