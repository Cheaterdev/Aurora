//! Markup of the Workers page (see `workers.rs`). Every value is escaped by
//! maud; what the owner typed comes back only inside inputs and textareas.

use std::collections::BTreeMap;

use aurora_store::workers::{self, HeldRun, SignedIn, Tool, ToolStatus, Worker};
use maud::{Markup, html};

use super::forms::{flash, label_text};
use super::settings_parts::{self, card, open_button, quiet};
use super::time::{ago, utc_iso, utc_text};
use super::workers::{FreshCode, HistoryEntry, PageData, WorkerState, WorkerView};
use super::{listing, settings_view, shell};

fn when(now: i64, time: i64) -> Markup {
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

fn state_name(state: WorkerState) -> &'static str {
    match state {
        WorkerState::Online => "Online",
        WorkerState::Offline => "Offline",
        WorkerState::Paused => "Paused",
    }
}

fn tool_word(tool: &Tool) -> &'static str {
    match tool.status {
        ToolStatus::Ok => "Found",
        ToolStatus::Missing => "Missing",
        ToolStatus::Broken => "Broken",
    }
}

fn signed_in(tool: &Tool) -> &'static str {
    match tool.signed_in {
        SignedIn::Yes => "signed in",
        SignedIn::No => "not signed in",
        SignedIn::Unknown => "sign-in not known",
    }
}

fn tool_rows(view: &WorkerView, now: i64) -> Markup {
    html! {
        @if view.tools.is_empty() {
            p.hint { "None reported yet. The worker reports them when it connects." }
        } @else {
            ul.val-rows.set-notes {
                @for (tool, checked) in &view.tools {
                    @let ok = tool.status == ToolStatus::Ok;
                    li data-tool=(tool.name) {
                        (listing::tile(if ok { 1 } else { 3 },
                            if ok { super::runs_view::ICON_CHECK } else { listing::ICON_WARN }))
                        div.val-what {
                            span.val-name { (tool.name) " " (tool.version) }
                            span.val-command title=(tool.path) { (tool.path) }
                            span.val-meta { "checked " (when(now, *checked)) }
                        }
                        span.val-fact data-bad[!ok] {
                            @if ok { (signed_in(tool)) } @else { (tool_word(tool)) }
                        }
                    }
                }
            }
        }
    }
}

fn run_link(run: &HeldRun) -> Markup {
    html! {
        li {
            a href={ "/p/" (run.project) "/runs/" (run.run_id) } {
                "Run " (run.run_id) ": " (run.project) "-" (run.issue_number)
            }
            span.hint { " \u{b7} " (run.agent) " \u{b7} " (run.status) }
        }
    }
}

/// What a `worker.*` event says, in words.
fn history_text(entry: &HistoryEntry) -> String {
    let payload = &entry.event.payload;
    match entry.event.kind.as_str() {
        "worker.paired" => {
            let mut text = format!(
                "Paired, version {}",
                payload["version"].as_str().unwrap_or("unknown")
            );
            if let Some(address) = payload["address"].as_str() {
                text.push_str(&format!(", from {address}"));
            }
            text
        }
        "worker.revoked" => {
            let runs = payload["interrupted_runs"]
                .as_array()
                .map_or(0, |runs| runs.len());
            match runs {
                0 => "Revoked".to_string(),
                1 => "Revoked; 1 run was interrupted".to_string(),
                n => format!("Revoked; {n} runs were interrupted"),
            }
        }
        "worker.settings_changed" => {
            let fields: Vec<&str> = payload["new"]
                .as_object()
                .map(|changed| changed.keys().map(String::as_str).collect())
                .unwrap_or_default();
            let version = payload["version"].as_i64().unwrap_or(0);
            if fields.is_empty() {
                format!("Settings changed (version {version})")
            } else {
                format!(
                    "Settings changed (version {version}): {}",
                    fields.join(", ")
                )
            }
        }
        other => other.to_string(),
    }
}

fn history(view: &WorkerView, now: i64) -> Markup {
    html! {
        @if view.history.is_empty() {
            p.hint { "Nothing yet." }
        } @else {
            ol {
                @for entry in &view.history {
                    li.hint data-kind=(entry.event.kind) {
                        (history_text(entry)) ", " (when(now, entry.event.created))
                        @if let Some(actor) = &entry.actor { " by " (actor) }
                    }
                }
            }
        }
    }
}

/// `name = value` lines for a textarea.
fn pairs_text<V: std::fmt::Display>(map: &BTreeMap<String, V>) -> String {
    map.iter()
        .map(|(name, value)| format!("{name} = {value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn text_area(id: &str, name: &str, label: &str, hint: &str, text: &str) -> Markup {
    html! {
        div.field {
            label for=(id) { (label_text(label, false)) }
            // The newline first: a browser drops one at the start of a textarea.
            textarea.textarea.mono #(id) name=(name) rows="3" spellcheck="false" maxlength="20000"
                aria-describedby={ (id) "-hint" } { "\n" (text) }
            p.meta id={ (id) "-hint" } { (hint) }
        }
    }
}

fn scope_choice(id: &str, name: &str, legend: &str, any: &str, only: bool) -> Markup {
    html! {
        legend { (legend) }
        div.chips {
            label {
                input type="radio" name=(name) value="any" checked[!only] aria-describedby={ (id) "-hint" };
                (any)
            }
            label {
                input type="radio" name=(name) value="only" checked[only] aria-describedby={ (id) "-hint" };
                "Only those ticked"
            }
        }
    }
}

fn settings_sheet(data: &PageData, view: &WorkerView) -> Markup {
    let id = format!("settings-{}", view.worker.id);
    let s = &view.settings.settings;
    let custom: String = s
        .custom_tools
        .iter()
        .map(|tool| format!("{} = {}", tool.name, tool.test_command))
        .collect::<Vec<_>>()
        .join("\n");
    let open = data.open_settings == Some(view.worker.id);
    let field = |name: &str| format!("{id}-{name}");
    html! {
        dialog.sheet id=(id) data-side="right" aria-labelledby={ (id) "-title" }
            aria-describedby={ (id) "-about" } data-open-on-load[open] {
            form method="post" action={ "/workers/" (view.worker.id) "/settings" } data-busy="Saving\u{2026}" {
                (listing::dialog_parts(&id, &format!("Settings of {}", view.worker.name),
                    "The worker picks them up with its next poll.", html! {
                    section {
                        input type="hidden" name="request_id" value=(data.request_id);
                        input type="hidden" name="version" value=(view.settings.version);
                        fieldset.fieldset.choice {
                            legend { "State" }
                            label {
                                input type="radio" name="state" value="enabled" checked[s.enabled];
                                span { strong { "Takes runs" } span.meta { "Claims new runs when it has room" } }
                            }
                            label {
                                input type="radio" name="state" value="paused" checked[!s.enabled];
                                span { strong { "Paused" } span.meta { "Claims nothing new; its runs finish" } }
                            }
                        }
                        div.field {
                            label for=(field("max-runs")) { (label_text("Runs at once", true)) }
                            input.input #(field("max-runs")) type="number" name="max_runs" min="1" max=(workers::MAX_RUNS)
                                required inputmode="numeric" value=(s.max_runs);
                        }
                        (text_area(&field("tool-runs"), "tool_runs", "Runs at once per tool",
                            "One per line: claude = 1. A tool not listed is limited by the number above.",
                            &pairs_text(&s.tool_runs)))
                        fieldset.field {
                            (scope_choice(&field("agents"), "agents_scope", "Agents it runs",
                                "Any agent placed on a worker", s.agents.is_some()))
                            @if data.agents.is_empty() {
                                p.meta id={ (field("agents")) "-hint" } { "No agent is placed on a worker yet." }
                            } @else {
                                div.chips id={ (field("agents")) "-hint" } {
                                    @for agent in &data.agents {
                                        label {
                                            input type="checkbox" name="agent" value=(agent.id)
                                                checked[s.agents.as_ref().is_some_and(|ids| ids.contains(&agent.id))];
                                            (agent.name)
                                        }
                                    }
                                }
                            }
                        }
                        fieldset.field {
                            (scope_choice(&field("projects"), "projects_scope", "Projects it runs for",
                                "Any project", s.projects.is_some()))
                            div.chips id={ (field("projects")) "-hint" } {
                                @for project in &data.projects {
                                    label {
                                        input type="checkbox" name="project" value=(project.key)
                                            checked[s.projects.as_ref().is_some_and(|keys| keys.contains(&project.key))];
                                        (project.key)
                                    }
                                }
                            }
                        }
                        div.field {
                            label for=(field("work-dir")) { (label_text("Working folder", false)) }
                            input.input.mono #(field("work-dir")) type="text" name="work_dir" maxlength="400"
                                spellcheck="false" autocomplete="off" placeholder="The worker's own default"
                                value=(s.work_dir.as_deref().unwrap_or_default());
                        }
                        (text_area(&field("tool-paths"), "tool_paths", "Tool paths",
                            "One per line: claude = C:\\tools\\claude.exe, to use instead of the one found.",
                            &pairs_text(&s.tool_paths)))
                        (text_area(&field("custom-tools"), "custom_tools", "Custom tools",
                            "One per line: a name, an equals sign and the command that tests it.",
                            &custom))
                        div.field {
                            label for=(field("lease")) { (label_text("Lease, in seconds", true)) }
                            input.input #(field("lease")) type="number" name="lease_secs" min=(workers::MIN_LEASE_SECS)
                                max=(workers::MAX_LEASE_SECS)
                                required inputmode="numeric" value=(s.lease_secs)
                                aria-describedby={ (field("lease")) "-hint" };
                            p.meta id={ (field("lease")) "-hint" } {
                                "How long a claimed run stays this worker's without a heartbeat."
                            }
                        }
                        (text_area(&field("clone-urls"), "clone_urls", "Clone addresses",
                            "One per line: a project key, an equals sign and the address this worker clones from.",
                            &pairs_text(&s.clone_urls)))
                    }
                    footer {
                        (listing::cancel())
                        button.btn data-variant="primary" type="submit" { "Save settings" }
                    }
                }))
            }
        }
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

/// Everything known about a worker: its runs, its tools and what happened to it.
fn details_sheet(data: &PageData, view: &WorkerView) -> Markup {
    let worker = &view.worker;
    let id = format!("worker-details-{}", worker.id);
    html! {
        dialog.sheet id=(id) data-side="right" aria-labelledby={ (id) "-title" }
            aria-describedby={ (id) "-about" } {
            div {
                header {
                    h2 id={ (id) "-title" } { (worker.name) }
                    p id={ (id) "-about" } {
                        (state_name(view.state())) " \u{b7} last seen "
                        @if let Some(seen) = worker.last_seen { (when(data.now, seen)) } @else { "never" }
                        @if let Some(address) = &worker.last_address { " from " code { (address) } }
                        " \u{b7} version " (worker.version)
                        " \u{b7} key starts with " code { (worker.key_prefix) }
                    }
                }
                section.set-details {
                    @if view.state() == WorkerState::Paused && view.online {
                        p.hint { "Still connected; it finishes its runs and claims nothing new." }
                    }
                    div {
                        h3 { "Runs now" }
                        @if view.runs.is_empty() {
                            p.hint { "None." }
                        } @else {
                            ul { @for run in &view.runs { (run_link(run)) } }
                        }
                    }
                    div {
                        h3 { "Tools" }
                        (tool_rows(view, data.now))
                    }
                    div {
                        h3 { "History" }
                        (history(view, data.now))
                    }
                }
                footer {
                    button.btn data-variant="outline" type="button" data-action="open-dialog"
                        data-dialog={ "settings-" (worker.id) } {
                        (shell::icon(listing::ICON_WRENCH)) "Settings"
                    }
                    button.btn type="button" data-action="close-dialog" { "Done" }
                }
                button type="button" data-action="close-dialog" aria-label="Close" {
                    (shell::icon(listing::ICON_CLOSE))
                }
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
    let details = format!("worker-details-{}", worker.id);
    html! {
        li id={ "worker-" (worker.id) } data-worker-id=(worker.id) data-state=(state_word(state)) {
            (listing::tile(hue, shell::ICON_WORKERS))
            div.val-what {
                button.val-open type="button" data-action="open-dialog" data-dialog=(details)
                    aria-controls=(details) { (worker.name) }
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
                    data-dialog={ "settings-" (worker.id) } {
                    (shell::icon(listing::ICON_WRENCH)) "Settings"
                }
                hr role="separator";
                button.danger role="menuitem" type="button" data-action="open-dialog"
                    data-dialog={ "revoke-worker-" (worker.id) } {
                    (shell::icon(listing::ICON_BAN)) "Revoke"
                }
            }))
            (details_sheet(data, view))
            (settings_sheet(data, view))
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
                            "Install aurora-worker on the machine, then run the command shown next. "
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

fn code_dialog(fresh: &FreshCode, now: i64) -> Markup {
    let command = format!("aurora-worker pair {} {}", fresh.address, fresh.code);
    html! {
        dialog.dialog.key-dialog #pairing-ready aria-labelledby="pairing-ready-title"
            aria-describedby="pairing-ready-about" data-open-on-load {
            div {
                header {
                    h2 #pairing-ready-title { "Pairing code" }
                    p #pairing-ready-about {
                        strong { "It is shown only now" } " and works once, until "
                        (when(now, fresh.expires)) "."
                    }
                }
                section {
                    div.secret-line {
                        code.secret #pairing-code { (fresh.code) }
                        button.btn data-variant="outline" data-size="sm" type="button" data-action="copy-text"
                            data-copy="pairing-code" { (shell::icon(listing::ICON_COPY)) "Copy code" }
                    }
                    p { "Run this on the worker machine:" }
                    pre.connect-text { code #pairing-command { (command) } }
                    button.btn data-variant="outline" data-size="sm" type="button" data-action="copy-text"
                        data-copy="pairing-command" { (shell::icon(listing::ICON_COPY)) "Copy command" }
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
                html! { @if !empty { (add()) } }, html! {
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
                }
            }))
            @if !data.waiting.is_empty() { (waiting(data)) }
            (add_dialog(data))
            @if let Some(fresh) = &data.fresh { (code_dialog(fresh, data.now)) }
        },
    )
}
