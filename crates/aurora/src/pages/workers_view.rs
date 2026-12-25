//! Markup of the Workers page (see `workers.rs`). Every value is escaped by
//! maud; what the owner typed comes back only inside inputs and textareas.

use aurora_store::workers::{PAIRING_CODE_LIFETIME_MS, Tool, ToolStatus, Worker};
use maud::{Markup, html};

use super::forms::flash;
use super::settings_parts::{self, card, open_button, quiet};
use super::time::{ago, utc_iso, utc_text};
use super::workers::{FreshCode, PageData, WorkerState, WorkerView};
use super::{listing, settings_view, shell, worker_program, worker_window};

pub(super) fn when(now: i64, time: i64) -> Markup {
    html! {
        time datetime=(utc_iso(time)) title=(utc_text(time)) { (ago(now, time)) }
    }
}

fn state_word(state: WorkerState) -> &'static str {
    match state {
        WorkerState::Online => "online",
        WorkerState::Offline => "offline",
        WorkerState::Paused => "paused",
    }
}

pub(super) fn state_name(state: WorkerState) -> &'static str {
    match state {
        WorkerState::Online => "Online",
        WorkerState::Offline => "Offline",
        WorkerState::Paused => "Paused",
    }
}

pub(super) fn tool_word(tool: &Tool) -> &'static str {
    match tool.status {
        ToolStatus::Ok => "Found",
        ToolStatus::Missing => "Missing",
        ToolStatus::Broken => "Broken",
    }
}

fn revoke_dialog(data: &PageData, worker: &Worker) -> Markup {
    let id = format!("revoke-worker-{}", worker.id);
    html! {
        dialog.dialog.confirm-dialog id=(id) aria-labelledby={ (id) "-title" } aria-describedby={ (id) "-about" } {
            form method="post" action={ "/workers/" (worker.id) "/revoke" } data-busy="Working\u{2026}" {
                input type="hidden" name="request_id" value=(data.request_id);
                (listing::dialog_parts(&id, &format!("Revoke \u{201c}{}\u{201d}?", worker.name),
                    "Its key stops working at once and its runs end as interrupted. This cannot be undone.",
                    html! {
                    footer {
                        (listing::cancel())
                        button.btn data-variant="destructive" type="submit" { "Revoke worker" }
                    }
                }))
            }
        }
    }
}

fn worker_row(data: &PageData, view: &WorkerView) -> Markup {
    let worker = &view.worker;
    let state = view.state();
    let (hue, kind) = match state {
        WorkerState::Online => (1, "on"),
        WorkerState::Offline => (6, "off"),
        WorkerState::Paused => (2, "wait"),
    };
    let menu_id = format!("worker-menu-{}", worker.id);
    let window = worker_window::id(worker.id);
    html! {
        li id={ "worker-" (worker.id) } data-worker-id=(worker.id) data-state=(state_word(state)) {
            (listing::tile(hue, shell::ICON_WORKERS))
            div.val-what {
                button.val-open type="button" data-action="open-dialog" data-dialog=(window)
                    aria-controls=(window) { (worker.name) }
                span.val-meta {
                    "seen "
                    @if let Some(seen) = worker.last_seen { (when(data.now, seen)) } @else { "never" }
                    " \u{b7} version " (worker.version)
                }
            }
            div.val-chips.val-wide {
                @for (tool, _) in &view.tools {
                    @if tool.status == ToolStatus::Ok {
                        span.val-chip { (tool.name) " " (tool.version) }
                    } @else {
                        span.val-chip data-bad {
                            (shell::icon(listing::ICON_WARN)) (tool.name) " "
                            (tool_word(tool).to_lowercase())
                        }
                    }
                }
            }
            span.val-fact.val-wide {
                @if state != WorkerState::Offline || !view.runs.is_empty() {
                    (view.runs.len()) " of "
                    (listing::count(usize::try_from(view.settings.settings.max_runs).unwrap_or(0), "run", "runs"))
                }
            }
            (settings_parts::state(kind, state_name(state)))
            (listing::menu(&menu_id, &worker.name, html! {
                button role="menuitem" type="button" data-action="open-dialog"
                    data-dialog=(window) data-at=(worker_window::LIMITS) {
                    (shell::icon(listing::ICON_WRENCH)) "Settings"
                }
                hr role="separator";
                button.danger role="menuitem" type="button" data-action="open-dialog"
                    data-dialog={ "revoke-worker-" (worker.id) } {
                    (shell::icon(listing::ICON_BAN)) "Revoke"
                }
            }))
            (worker_window::window(data, view))
            (revoke_dialog(data, worker))
        }
    }
}

fn waiting(data: &PageData) -> Markup {
    card(
        "waiting-title",
        "Waiting for a worker",
        Some(data.waiting.len()),
        "Runs no machine has taken yet",
        html! {},
        html! {
            section {
                ul.val-rows.set-notes {
                    @for entry in &data.waiting {
                        li data-run-id=(entry.run_id) {
                            (listing::tile(2, listing::ICON_PAUSE))
                            div.val-what {
                                span.val-name {
                                    a href={ "/p/" (entry.project) "/runs/" (entry.run_id) } { (entry.issue) }
                                    " for " (entry.agent)
                                }
                                span.val-meta { (entry.reason) }
                            }
                            span.val-fact { "queued " (when(data.now, entry.queued_at)) }
                        }
                    }
                }
            }
        },
    )
}

fn revoked(data: &PageData) -> Markup {
    html! {
        @if !data.revoked.is_empty() {
            details.val-more.set-more {
                summary { (listing::count(data.revoked.len(), "revoked worker", "revoked workers")) }
                ul {
                    @for worker in &data.revoked {
                        li.hint data-worker-id=(worker.id) {
                            (worker.name)
                            @if let Some(at) = worker.revoked { ", revoked " (when(data.now, at)) }
                        }
                    }
                }
            }
        }
    }
}

/// The download, or why there is none and how to add it.
fn download(present: bool) -> Markup {
    html! {
        @if present {
            p {
                a.btn data-variant="outline" data-size="sm" href=(worker_program::DOWNLOAD_PATH)
                    download=(worker_program::FILE_NAME) { "Download worker (Windows)" }
            }
        } @else {
            p.hint data-worker-program="missing" {
                "This server has no worker program to download. Put the Windows "
                code { (worker_program::FILE_NAME) }
                " of the same version beside the server program, or point "
                code { "AURORA_WORKER_PROGRAM" } " at it, and reload this page."
            }
        }
    }
}

fn add_dialog(data: &PageData) -> Markup {
    listing::dialog(
        "add-worker",
        false,
        html! {
            form method="post" action="/workers/pairing-codes" data-busy="Making a code\u{2026}" {
                input type="hidden" name="request_id" value=(data.request_id);
                (listing::dialog_parts("add-worker", "Add a worker",
                    "A one-time code pairs one machine. It is shown once and works for ten minutes.",
                    html! {
                    section {
                        p {
                            "Download the worker on the machine, then run the command shown next. "
                            "The machine's name becomes the worker's name."
                        }
                    }
                    footer {
                        (listing::cancel())
                        button.btn data-variant="primary" type="submit" { "Make a pairing code" }
                    }
                }))
            }
        },
    )
}

/// The one line to paste in PowerShell. A browser saves to the Downloads
/// folder; without a program to download the owner has their own copy.
fn setup_command(fresh: &FreshCode, present: bool) -> String {
    let program = if present {
        "& \"$HOME\\Downloads\\aurora-worker.exe\""
    } else {
        ".\\aurora-worker.exe"
    };
    let allow = if plain_http_elsewhere(&fresh.address) {
        " --allow-http"
    } else {
        ""
    };
    format!("{program} setup {} {}{allow}", fresh.address, fresh.code)
}

/// The worker refuses plain http to another machine unless told otherwise.
fn plain_http_elsewhere(address: &str) -> bool {
    address.strip_prefix("http://").is_some_and(|rest| {
        let host = rest.split('/').next().unwrap_or_default();
        let host = match host.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or_default(),
            None => host.split(':').next().unwrap_or_default(),
        };
        !(host.eq_ignore_ascii_case("localhost")
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback()))
    })
}

fn code_dialog(fresh: &FreshCode, present: bool) -> Markup {
    let command = setup_command(fresh, present);
    html! {
        dialog.dialog.key-dialog #pairing-ready aria-labelledby="pairing-ready-title"
            aria-describedby="pairing-ready-about" data-open-on-load {
            div {
                header {
                    h2 #pairing-ready-title { "Pairing code" }
                    p #pairing-ready-about {
                        strong { "It is shown only now" } " and works once, for "
                        (PAIRING_CODE_LIFETIME_MS / 60_000) " minutes."
                    }
                }
                section {
                    div.secret-line {
                        code.secret #pairing-code { (fresh.code) }
                        button.btn data-variant="outline" data-size="sm" type="button" data-action="copy-text"
                            data-copy="pairing-code" { (shell::icon(listing::ICON_COPY)) "Copy code" }
                    }
                    (download(present))
                    p { "Then paste this into PowerShell on that Windows machine:" }
                    pre.connect-text { code #pairing-command { (command) } }
                    button.btn data-variant="outline" data-size="sm" type="button" data-action="copy-text"
                        data-copy="pairing-command" { (shell::icon(listing::ICON_COPY)) "Copy command" }
                    p.hint {
                        "It copies the worker to its own folder, pairs it and starts it at sign-in. "
                        "Windows may warn about an unsigned program. "
                        @if present {
                            "If your browser saved the file elsewhere, open PowerShell there and start "
                            "the line with " code { ".\\aurora-worker.exe" } " instead. "
                        }
                        "On Linux or macOS use " code { "aurora-worker pair" } " with the same address and code."
                    }
                    @if plain_http_elsewhere(&fresh.address) {
                        p.hint {
                            "This address is plain http, so the command allows it: the worker's key "
                            "crosses the network unencrypted."
                        }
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

pub fn page(data: &PageData) -> Markup {
    let add = || open_button("add-worker", "Add worker");
    let empty = data.workers.is_empty();
    settings_view::tab(
        "workers",
        &data.user,
        "workers",
        html! {
            (flash(data.notice, data.error.as_deref()))
            @if !data.public_url {
                div.alert role="note" {
                    (shell::icon(listing::ICON_WARN))
                    h3 { "Set the public address first" }
                    section {
                        p {
                            "Runs are not handed to workers until this server has one. "
                            a href="/settings/network" { "Open Network" }
                        }
                    }
                }
            }
            (card("workers-heading", "Workers", (!empty).then_some(data.workers.len()),
                "Other machines that run agents for this server",
                html! {
                    @if data.program {
                        a.btn data-variant="outline" data-size="sm" href=(worker_program::DOWNLOAD_PATH)
                            download=(worker_program::FILE_NAME) { "Download worker" }
                    }
                    @if !empty { (add()) }
                }, html! {
                section {
                    @if empty {
                        (quiet(shell::ICON_WORKERS, html! {
                            strong { "No workers yet" }
                            "A worker is a second machine that takes runs from this server and sends the "
                            "results back."
                        }, add()))
                    } @else {
                        ul.val-rows.set-workers {
                            @for view in &data.workers { (worker_row(data, view)) }
                        }
                    }
                    (revoked(data))
                    @if !data.program { (download(false)) }
                }
            }))
            @if !data.waiting.is_empty() { (waiting(data)) }
            (add_dialog(data))
            @if let Some(fresh) = &data.fresh { (code_dialog(fresh, data.program)) }
        },
    )
}
