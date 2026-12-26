//! The parts every Settings tab is built from: cards, facts, states, the
//! search over a list and the "How it works" dialog of each tab.

use aurora_store::auth::User;
use maud::{Markup, html};

use super::{listing, shell};

pub(super) const ICON_LOCK: &str = "M7 11h10a2 2 0 0 1 2 2v5a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2v-5a2 2 0 0 1 2-2z M8 11V8a4 4 0 0 1 8 0v3";
const ICON_LINK: &str = "M10 14a4 4 0 0 0 5.7 0l3-3a4 4 0 0 0-5.7-5.7l-1 1 M14 10a4 4 0 0 0-5.7 0l-3 3a4 4 0 0 0 5.7 5.7l1-1";

/// A card with its heading, one muted line and tools on the right. `inner` is
/// the card's `section` and, if it has actions, its `footer`.
pub(super) fn card(
    id: &str,
    title: &str,
    count: Option<usize>,
    about: &str,
    tools: Markup,
    inner: Markup,
) -> Markup {
    html! {
        section.card.dash-card.set-card aria-labelledby=(id) {
            header {
                div.set-title {
                    h2 id=(id) {
                        (title)
                        @if let Some(n) = count { span.badge data-variant="secondary" { (n) } }
                    }
                    p { (about) }
                }
                div.set-tools { (tools) }
            }
            (inner)
        }
    }
}

/// Shown on a card whose values are start flags.
pub(super) fn at_start() -> Markup {
    html! {
        span.val-chip title="Changes only with a restart. The flags are in How it works." {
            (shell::icon(ICON_LOCK)) "set at start-up"
        }
    }
}

/// One value: its name, the value, a small note under it and the start flag
/// that sets it, as the box's title.
pub(super) fn fact(
    id: &str,
    name: &str,
    value: Markup,
    note: Markup,
    flag: Option<&str>,
) -> Markup {
    html! {
        div #(id) title=[flag] {
            dt { (name) }
            dd { (value) }
            dd.set-note { (note) }
        }
    }
}

/// A dot and a word. `kind` is `on`, `run`, `wait` or `off`.
pub(super) fn state(kind: &str, word: &str) -> Markup {
    html! { span.set-state data-kind=(kind) { (word) } }
}

pub(super) fn on_off(on: bool) -> Markup {
    if on {
        state("on", "On")
    } else {
        state("off", "Off")
    }
}

/// The button that opens the dialog `dialog`, in a card's header.
pub(super) fn open_button(dialog: &str, words: &str) -> Markup {
    html! {
        button.btn data-size="sm" type="button" data-action="open-dialog" data-dialog=(dialog)
            aria-controls=(dialog) {
            (shell::icon(listing::ICON_PLUS)) (words)
        }
    }
}

/// The calm box of a card with nothing in it, with what to do about it.
pub(super) fn quiet(icon: &str, words: Markup, action: Markup) -> Markup {
    html! {
        div.dash-quiet {
            (listing::tile(6, icon))
            p { (words) }
            (action)
        }
    }
}

/// The round mark of a person,or a robot for an agent user.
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

struct How {
    title: &'static str,
    /// An icon, what it is about, and the rest of the sentence.
    steps: &'static [(&'static str, &'static str, &'static str)],
    flags: &'static [(&'static str, &'static str)],
}

fn how(tab: &str) -> How {
    match tab {
        "network" => How {
            title: "How the network settings work",
            steps: &[
                (
                    ICON_LINK,
                    "The public address",
                    "is what others type. Aurora puts it in links, worker pairing and MCP setup.",
                ),
                (
                    ICON_LOCK,
                    "Set at start-up",
                    "means a flag decides it. Change the start command and restart the server.",
                ),
            ],
            flags: &[
                ("Listen address", "--host"),
                ("Port", "--port"),
                ("Public address, instead of this page", "--public-url"),
                ("TLS", "--tls-cert, --tls-key"),
                ("Trust proxy", "--trust-proxy"),
            ],
        },
        "access" => How {
            title: "How access works",
            steps: &[
                (
                    listing::ICON_KEY,
                    "A forgotten password",
                    "is reset with \u{201c}aurora reset-password\u{201d} while the server is stopped. \
                     It ends that person's sessions.",
                ),
                (
                    ICON_LOCK,
                    "Set at start-up",
                    "means a flag decides it. 0 turns a limit off.",
                ),
            ],
            flags: &[
                ("Failed sign-ins, per user", "--signin-failures-per-user"),
                (
                    "Failed sign-ins, per address",
                    "--signin-failures-per-address",
                ),
                ("API calls, per key", "--api-rate-per-key"),
                ("API calls, without a key", "--api-rate-per-address"),
                ("Strict transport security", "--tls-cert, --tls-key"),
                ("Trust proxy", "--trust-proxy"),
            ],
        },
        "users" => How {
            title: "How users work",
            steps: &[
                (
                    listing::ICON_AT,
                    "People",
                    "sign in with a name and a password. They cannot be added here yet.",
                ),
                (
                    listing::ICON_BOT,
                    "Agent users",
                    "have no password and act only through their keys.",
                ),
                (
                    listing::ICON_INFO,
                    "Not possible yet:",
                    "changing a role, or switching a user off.",
                ),
            ],
            flags: &[],
        },
        "keys" => How {
            title: "How API keys work",
            steps: &[
                (
                    listing::ICON_KEY,
                    "A key acts as one user,",
                    "and its secret is shown once, when it is made or rotated.",
                ),
                (listing::ICON_EYE, "A read key", "can only look."),
                (
                    listing::ICON_BOT,
                    "Agents that Aurora starts",
                    "get their own key for each run and need none of these.",
                ),
            ],
            flags: &[],
        },
        "agents" => How {
            title: "How agents work",
            steps: &[
                (
                    listing::ICON_BOT,
                    "An agent",
                    "is a program with its own key, projects and limits.",
                ),
                (
                    listing::ICON_ZAP,
                    "It starts",
                    "when a card is given to it, by a workflow or by hand.",
                ),
                (
                    listing::ICON_BROOM,
                    "Housekeeping",
                    "lists kept working copies and what a crash left behind.",
                ),
            ],
            flags: &[],
        },
        "teams" => How {
            title: "How teams work",
            steps: &[
                (
                    listing::ICON_BOT,
                    "An agent team",
                    "is run by Aurora. It is made and edited as an agent.",
                ),
                (
                    listing::ICON_PEOPLE,
                    "A human team",
                    "does its cards with its members' own AI agents. Aurora starts nothing for it.",
                ),
                (
                    listing::ICON_INFO,
                    "A card",
                    "goes to one team; work for another team is a follow-up card.",
                ),
            ],
            flags: &[],
        },
        "workers" => How {
            title: "How workers work",
            steps: &[
                (
                    shell::ICON_WORKERS,
                    "A worker",
                    "asks this server for runs, runs them with its own tools and sends the results back.",
                ),
                (
                    listing::ICON_CLOCK,
                    "Online",
                    "means it asked within the last 30 seconds.",
                ),
                (
                    listing::ICON_PAUSE,
                    "Paused",
                    "means it finishes its runs and takes nothing new.",
                ),
            ],
            flags: &[],
        },
        "artifacts" => How {
            title: "How artifact space works",
            steps: &[
                (
                    super::view::ICON_ARCHIVE,
                    "An artifact",
                    "is a file an agent attached to a card, kept in revisions.",
                ),
                (
                    listing::ICON_BROOM,
                    "Over a limit, the oldest files go first,",
                    "those of completed cards before others, at the next upload or when you free \
                     space.",
                ),
                (
                    ICON_LOCK,
                    "Always kept:",
                    "approved revisions and the newest revision of every artifact. A removed \
                     revision keeps its hash, size and origin.",
                ),
            ],
            flags: &[],
        },
        "mcp" => How {
            title: "How MCP works",
            steps: &[
                (
                    listing::ICON_PLUG,
                    "On the computer that runs Aurora,",
                    "Connect adds it to the app for you.",
                ),
                (
                    listing::ICON_TERMINAL,
                    "On another computer,",
                    "run the script or paste the line, and press Allow in the browser if it asks.",
                ),
                (
                    listing::ICON_KEY,
                    "Every app has its own key,",
                    "made for you and listed in API keys. Revoke it there to end the access.",
                ),
            ],
            flags: &[],
        },
        _ => How {
            title: "How the look works",
            steps: &[
                (
                    listing::ICON_EYE,
                    "Yours alone.",
                    "Your choice follows you to every browser you sign in with.",
                ),
                (
                    listing::ICON_ZAP,
                    "Aurora",
                    "is dark with northern lights, sparkles and an accent line that moves slowly. \
                     They rest when your system asks to reduce motion, unless you turn them on here.",
                ),
            ],
            flags: &[],
        },
    }
}

pub(super) fn how_button() -> Markup {
    html! {
        button.btn data-variant="ghost" type="button" data-action="open-dialog"
            data-dialog="settings-how" aria-controls="settings-how" {
            (shell::icon(listing::ICON_INFO)) "How it works"
        }
    }
}

pub(super) fn how_dialog(tab: &str) -> Markup {
    let how = how(tab);
    html! {
        dialog.dialog #settings-how aria-labelledby="settings-how-title" {
            div {
                header { h2 #settings-how-title { (how.title) } }
                section {
                    ul.val-steps {
                        @for (icon, about, rest) in how.steps {
                            li {
                                span.project-tile aria-hidden="true" { (shell::icon(icon)) }
                                div { strong { (about) } p { (rest) } }
                            }
                        }
                    }
                    @if !how.flags.is_empty() {
                        dl.set-flags {
                            @for (name, flag) in how.flags {
                                div { dt { (name) } dd { code { (flag) } } }
                            }
                        }
                    }
                }
                footer { button.btn type="button" data-action="close-dialog" { "Done" } }
                button type="button" data-action="close-dialog" aria-label="Close" {
                    (shell::icon(listing::ICON_CLOSE))
                }
            }
        }
    }
}
