//! Markup of the Workers page (see `workers.rs`). Every value is escaped by
//! maud; what the owner typed comes back only inside inputs and textareas.

use std::collections::BTreeMap;

use aurora_store::workers::{self, HeldRun, SignedIn, Tool, ToolStatus, Worker};
use maud::{Markup, html};

use super::forms::{empty_box, flash, label_text};
use super::time::{ago, utc_iso, utc_text};
use super::view::{Frame, layout};
use super::workers::{FreshCode, HistoryEntry, PageData, WorkerState, WorkerView};
use super::{listing, shell};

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

fn state_badge(state: WorkerState) -> Markup {
    let (variant, text) = match state {
        WorkerState::Online => ("primary", "Online"),
        WorkerState::Offline => ("secondary", "Offline"),
        WorkerState::Paused => ("outline", "Paused"),
    };
    html! {
        span.badge.worker-state data-variant=(variant) data-state=(state_word(state)) {
            @if state == WorkerState::Paused { (shell::icon(listing::ICON_PAUSE)) }
            (text)
        }
    }
}

fn tool_status(tool: &Tool) -> Markup {
    match tool.status {
        ToolStatus::Ok => html! { span.badge data-variant="secondary" { "Found" } },
        ToolStatus::Missing => html! {
            span.badge data-variant="destructive" { (shell::icon(listing::ICON_WARN)) "Missing" }
        },
        ToolStatus::Broken => html! {
            span.badge data-variant="destructive" { (shell::icon(listing::ICON_WARN)) "Broken" }
        },
    }
}

fn signed_in(tool: &Tool) -> &'static str {
    match tool.signed_in {
        SignedIn::Yes => "yes",
        SignedIn::No => "no",
        SignedIn::Unknown => "unknown",
    }
}

fn tools_table(view: &WorkerView, now: i64) -> Markup {
    html! {
        @if view.tools.is_empty() {
            p.meta { "No tools reported yet. The worker reports them when it connects." }
        } @else {
            div.table-container {
                table.table.worker-tools {
                    caption.sr-only { "Tools found on " (view.worker.name) }
                    thead {
                        tr {
                            th scope="col" { "Tool" }
                            th scope="col" { "Version" }
                            th scope="col" { "Path" }
                            th scope="col" { "State" }
                            th scope="col" { "Signed in" }
                            th scope="col" { "Checked" }
                        }
                    }
                    tbody {
                        @for (tool, checked) in &view.tools {
                            tr data-tool=(tool.name) {
                                th scope="row" { code { (tool.name) } }
                                td { (tool.version) }
                                td { code.worker-path { (tool.path) } }
                                td { (tool_status(tool)) }
                                td { (signed_in(tool)) }
                                td { (when(now, *checked)) }
                            }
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
            span.meta { " · " (run.agent) " · " (run.status) }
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
        details.worker-history {
            summary { "History (" (view.history.len()) ")" }
            @if view.history.is_empty() {
                p.meta { "Nothing yet." }
            } @else {
                ol.worker-events {
                    @for entry in &view.history {
                        li data-kind=(entry.event.kind) {
                            (when(now, entry.event.created))
                            " · " (history_text(entry))
                            @if let Some(actor) = &entry.actor { span.meta { " · by " (actor) } }
                        }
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

fn worker_row(data: &PageData, view: &WorkerView) -> Markup {
    let worker = &view.worker;
    let state = view.state();
    let hue = match state {
        WorkerState::Online => 0,
        WorkerState::Offline => 6,
        WorkerState::Paused => 3,
    };
    let menu_id = format!("worker-menu-{}", worker.id);
    html! {
        article.item.worker-row data-variant="outline" id={ "worker-" (worker.id) }
            data-worker-id=(worker.id) data-state=(state_word(state))
            aria-labelledby={ "worker-" (worker.id) "-name" } {
            figure { (listing::tile(hue, shell::ICON_WORKERS)) }
            section {
                h2 id={ "worker-" (worker.id) "-name" } { (worker.name) (state_badge(state)) }
                p.meta {
                    "Last seen "
                    @if let Some(seen) = worker.last_seen { (when(data.now, seen)) } @else { "never" }
                    @if let Some(address) = &worker.last_address { " from " code { (address) } }
                    " · version " (worker.version)
                    " · key starts with " code { (worker.key_prefix) }
                }
                @if state == WorkerState::Paused && view.online {
                    p.meta { "Still connected; it finishes its runs and claims nothing new." }
                }
                h3 { "Runs now" }
                @if view.runs.is_empty() {
                    p.meta { "None." }
                } @else {
                    ul.worker-runs { @for run in &view.runs { (run_link(run)) } }
                }
                h3 { "Tools" }
                (tools_table(view, data.now))
                (history(view, data.now))
            }
            aside {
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
                (settings_sheet(data, view))
                (revoke_dialog(data, worker))
            }
        }
    }
}

fn waiting(data: &PageData) -> Markup {
    html! {
        section.list-section.worker-waiting aria-labelledby="waiting-title" {
            h2 #waiting-title { "Why runs wait" }
            @if data.waiting.is_empty() {
                p.meta { "No run is waiting for a worker." }
            } @else {
                ul.worker-waits {
                    @for entry in &data.waiting {
                        li data-run-id=(entry.run_id) {
                            a href={ "/p/" (entry.project) "/runs/" (entry.run_id) } { (entry.issue) }
                            " · " (entry.agent) ": " strong { (entry.reason) }
                            span.meta { " · queued " (when(data.now, entry.queued_at)) }
                        }
                    }
                }
            }
        }
    }
}

fn revoked(data: &PageData) -> Markup {
    html! {
        @if !data.revoked.is_empty() {
            details.list-section.worker-revoked {
                summary { "Revoked workers (" (data.revoked.len()) ")" }
                ul {
                    @for worker in &data.revoked {
                        li data-worker-id=(worker.id) {
                            (worker.name)
                            @if let Some(at) = worker.revoked { span.meta { " · revoked " (when(data.now, at)) } }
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
    let mut frame = Frame::new("Workers", "workers");
    frame.user = Some(&data.user);
    let count = |state: WorkerState| data.workers.iter().filter(|w| w.state() == state).count();
    let summary = html! {
        (count(WorkerState::Online)) " online · "
        (count(WorkerState::Offline)) " offline · "
        (count(WorkerState::Paused)) " paused"
    };
    let tools = html! {
        button.btn type="button" data-action="open-dialog" data-dialog="add-worker" aria-controls="add-worker" {
            (shell::icon(listing::ICON_PLUS)) "Add worker"
        }
    };
    layout(
        &frame,
        html! {
            section.page.list-page.narrow-page.workers-page #list-page {
                (listing::head("Workers", Some(summary), tools))
                (listing::about("A worker runs agents on another machine", html! {
                    "It asks this server for runs, runs them with its own tools and sends the "
                    "results back. A worker is online when it asked within the last 30 seconds."
                }))
                @if !data.public_url {
                    div.alert role="note" {
                        (shell::icon(listing::ICON_WARN))
                        h2 { "No public address is set" }
                        section {
                            p {
                                "Runs are not handed to workers until the server has one. Set it in "
                                a href="/settings/network" { "Settings \u{203a} Network" } "."
                            }
                        }
                    }
                }
                (flash(data.notice, data.error.as_deref()))
                @if data.workers.is_empty() {
                    (empty_box(html! { "No workers yet. Add one to run agents on another machine." }))
                } @else {
                    div.item-group.worker-list {
                        @for view in &data.workers { (worker_row(data, view)) }
                    }
                }
                (waiting(data))
                (revoked(data))
                (add_dialog(data))
                @if let Some(fresh) = &data.fresh { (code_dialog(fresh, data.now)) }
            }
        },
    )
}
