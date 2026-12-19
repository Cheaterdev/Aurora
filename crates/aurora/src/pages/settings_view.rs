//! Markup of the Settings page (see `settings.rs`). The tab bar is a row of
//! links, one address per tab; the current one is marked `aria-current`.

use aurora_store::settings::AddressSource;
use maud::{Markup, html};

use super::forms::{empty_box, field_error, flash, label_text};
use aurora_store::auth::User;

use super::settings::{NetworkData, PageData, TABS, visible_tabs};
use super::view::{Frame, layout};
use super::{listing, shell};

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

/// The tabs whose cards have not landed yet, with the page that does the
/// job meanwhile.
fn placeholder(tab: &str) -> Markup {
    let elsewhere = match tab {
        "mcp" => Some(("/mcp-setup", "MCP page")),
        "appearance" => Some(("/appearance", "Appearance page")),
        _ => None,
    };
    empty_box(html! {
        "This section is not here yet."
        @if let Some((href, name)) = elsewhere {
            " Until it is, use the " a href=(href) { (name) } "."
        }
    })
}

/// The Settings frame around one tab's panel. The panel holds the
/// `settings-tab-heading` the panel section is labelled by.
pub(super) fn frame(user: &User, tab: &str, owner: bool, panel: Markup) -> Markup {
    let mut frame = Frame::new("Settings", "settings");
    frame.user = Some(user);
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
        true,
        html! {
            h2 #settings-tab-heading { (name) }
            @match &data.network {
                Some(network_data) => (network(network_data)),
                None => (placeholder(data.tab)),
            }
        },
    )
}
