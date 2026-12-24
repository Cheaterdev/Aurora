//! The window of one worker on the Workers page: how it does, what happened to
//! it, and its settings. The settings are one form over several sections, so a
//! save sends all of them.

use std::collections::BTreeSet;
use std::fmt::Display;

use aurora_store::workers::{self, HeldRun, SignedIn, Tool, ToolStatus};
use maud::{Markup, html};

use super::forms::flash;
use super::project_settings_view::{ICON_SLIDERS, block, row_arrow, row_link};
use super::runs_view::ICON_CHECK;
use super::window::{self, Entry, Section, Window};
use super::workers::{HistoryEntry, PageData, WorkerState, WorkerView};
use super::workers_view::{state_name, tool_word, when};
use super::{listing, shell};

const OVERVIEW: &str = "overview";
pub(super) const LIMITS: &str = "limits";
/// More places than this are only counted, not drawn.
const MAX_DRAWN: u32 = 12;
const ICON_GAUGE: &str = "M4 18a8.500 8.500 0 1 1 16 0 M12 14l4-4";

pub(super) fn id(worker: i64) -> String {
    format!("worker-window-{worker}")
}

fn section(name: &str, title: &str, about: Markup, shown: &str, body: Markup) -> Markup {
    let section = Section {
        name,
        title,
        about,
        tools: html! {},
        list: "Worker",
    };
    window::section(&section, shown, body)
}

pub(super) fn window(data: &PageData, view: &WorkerView) -> Markup {
    let worker = &view.worker;
    let id = id(worker.id);
    let form = format!("{id}-form");
    let refused = data.open_settings == Some(worker.id);
    let shown = if refused { LIMITS } else { OVERVIEW };
    let hue = match view.state() {
        WorkerState::Online => 1,
        WorkerState::Offline => 6,
        WorkerState::Paused => 2,
    };
    let list = html! {
        (window::group("Worker", &[
            Entry::new(OVERVIEW, "Overview", ICON_GAUGE),
            Entry::new("history", "History", listing::ICON_LOG),
        ], shown))
        (window::group("Settings", &[
            Entry::new(LIMITS, "Limits", ICON_SLIDERS),
            Entry::new("runs", "What it runs", listing::ICON_BOT),
            Entry::new("tools", "Tools", listing::ICON_WRENCH).counting(view.tools.len()),
            Entry::new("folders", "Folders", listing::ICON_FOLDERS),
        ], shown))
    };
    let sections = html! {
        form.window-section id=(form) method="post" action={ "/workers/" (worker.id) "/settings" }
            data-busy="Saving\u{2026}" data-keep {
            input type="hidden" name="request_id" value=(data.request_id);
            input type="hidden" name="version" value=(view.settings.version);
            @if refused { (flash(None, data.error.as_deref())) }
            (overview(data, view, shown))
            (section("history", "History", html! { "The newest first." }, shown, history(view, data.now)))
            (limits(view, &id, shown))
            (scope(data, view, shown))
            (tools(data, view, shown))
            (folders(data, view, &id, shown))
        }
    };
    window::window(&Window {
        id: &id,
        label: &format!("Worker {}", worker.name),
        size: None,
        open: refused,
        about: window::about(
            listing::tile(hue, shell::ICON_WORKERS),
            &worker.name,
            html! { (state_name(view.state())) },
        ),
        list,
        sections,
        form: Some(&form),
    })
}

// ---- how it does ----

fn overview(data: &PageData, view: &WorkerView, shown: &str) -> Markup {
    let worker = &view.worker;
    let s = &view.settings.settings;
    let used = u32::try_from(view.runs.len()).unwrap_or(u32::MAX);
    let about = html! {
        "Last seen "
        @if let Some(seen) = worker.last_seen { (when(data.now, seen)) } @else { "never" }
        @if let Some(address) = &worker.last_address { " from " code { (address) } }
    };
    let body = html! {
        div.window-switches {
            label {
                span {
                    strong { "Takes new runs" }
                    span.meta {
                        @if view.state() == WorkerState::Paused && view.online {
                            "Still connected. It finishes its runs and claims nothing new."
                        } @else {
                            "Off means paused: it finishes what it has and claims nothing new."
                        }
                    }
                }
                input.input type="checkbox" role="switch" name="state" value="enabled" checked[s.enabled];
            }
            // What is sent when the switch is off; the switch comes first.
            input type="hidden" name="state" value="paused";
        }
        (block("Runs now", &format!("{used} of {} used", listing::count(
            usize::try_from(s.max_runs).unwrap_or(0), "place", "places")), html! {
            @if s.max_runs <= MAX_DRAWN {
                div.window-slots aria-hidden="true" {
                    @for n in 0..s.max_runs { i data-on[n < used] {} }
                }
            }
            @if !view.runs.is_empty() {
                ul.window-rows.rows-held { @for run in &view.runs { (held(run)) } }
            }
        }))
        section.window-block {
            h3 { "This worker" }
            dl.window-facts {
                div { dt { "Version" } dd { (worker.version) } }
                div { dt { "Key starts with" } dd { code { (worker.key_prefix) } } }
                div { dt { "Paired" } dd { (when(data.now, worker.created)) } }
            }
        }
        div.window-pinned {
            div {
                strong { "Revoke this worker" }
                span.meta { "Its key stops working at once and its runs end as interrupted." }
            }
            button.btn data-variant="destructive" data-size="sm" type="button" data-action="open-dialog"
                data-dialog={ "revoke-worker-" (worker.id) } { "Revoke" }
        }
    };
    section(OVERVIEW, "Overview", about, shown, body)
}

fn held(run: &HeldRun) -> Markup {
    html! {
        li {
            div {
                span.row-name {
                    (row_link(&format!("/p/{}/runs/{}", run.project, run.run_id), &format!("Run {}", run.run_id)))
                }
                span.meta.row-line {
                    (run.project) "-" (run.issue_number) " \u{b7} " (run.agent) " \u{b7} " (run.status)
                }
            }
            (row_arrow())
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
                .map(|changed| changed.keys().map(|key| field_name(key)).collect())
                .unwrap_or_default();
            if fields.is_empty() {
                "Settings saved".to_string()
            } else {
                format!("Changed {}", fields.join(", "))
            }
        }
        other => other.to_string(),
    }
}

/// A setting as this window calls it.
fn field_name(key: &str) -> &str {
    match key {
        "enabled" => "whether it takes runs",
        "max_runs" => "runs at once",
        "tool_runs" => "runs at once per tool",
        "agents" => "the agents it runs",
        "projects" => "the projects it runs",
        "work_dir" => "the working folder",
        "tool_paths" => "the copies of tools",
        "custom_tools" => "its own tools",
        "lease_secs" => "the lease",
        "clone_urls" => "the clone addresses",
        other => other,
    }
}

fn history(view: &WorkerView, now: i64) -> Markup {
    let icon = |kind: &str| match kind {
        "worker.settings_changed" => ICON_SLIDERS,
        "worker.revoked" => listing::ICON_BAN,
        _ => listing::ICON_KEY,
    };
    html! {
        @if view.history.is_empty() {
            p.meta { "Nothing yet." }
        } @else {
            ol.window-rows.rows-history {
                @for entry in &view.history {
                    li data-kind=(entry.event.kind) {
                        (shell::icon(icon(&entry.event.kind)))
                        span {
                            (history_text(entry))
                            @if let Some(actor) = &entry.actor { span.meta { " by " (actor) } }
                        }
                        span.meta { (when(now, entry.event.created)) }
                    }
                }
            }
        }
    }
}

// ---- its settings ----

/// A line of a list with a name for each value; an empty value is left out.
fn named(field: &str, name: &str, value: Markup) -> Markup {
    html! {
        div {
            span { (name) }
            input type="hidden" name={ (field) ".name" } value=(name);
            (value)
        }
    }
}

fn text_value(field: &str, name: &str, value: Option<&String>, empty: &str) -> Markup {
    named(
        field,
        name,
        html! {
            input.input.mono name={ (field) ".value" } aria-label=(name) value=[value] placeholder=(empty)
                maxlength="1000" spellcheck="false" autocomplete="off";
        },
    )
}

fn number_field(
    id: &str,
    name: &str,
    label: &str,
    about: &str,
    range: (u32, u32),
    value: u32,
    unit: impl Display,
) -> Markup {
    html! {
        div.field {
            label.label for=(id) { (label) }
            span.window-number {
                input.input id=(id) name=(name) type="number" min=(range.0) max=(range.1) required
                    inputmode="numeric" value=(value);
                span.meta { (unit) }
            }
            @if !about.is_empty() { p.hint { (about) } }
        }
    }
}

/// Every tool this worker is known to have or has a setting for.
fn tool_names(view: &WorkerView) -> BTreeSet<&str> {
    let s = &view.settings.settings;
    view.tools
        .iter()
        .map(|(tool, _)| tool.name.as_str())
        .chain(s.tool_runs.keys().map(String::as_str))
        .chain(s.tool_paths.keys().map(String::as_str))
        .chain(s.custom_tools.iter().map(|tool| tool.name.as_str()))
        .collect()
}

fn limits(view: &WorkerView, id: &str, shown: &str) -> Markup {
    let s = &view.settings.settings;
    let names = tool_names(view);
    let body = html! {
        (number_field(&format!("{id}-max-runs"), "max_runs", "Runs at once", "",
            (1, workers::MAX_RUNS), s.max_runs, "runs"))
        (block("Runs at once per tool", "A tool without its own number is limited by the one above.", html! {
            @if names.is_empty() {
                p.meta { "The worker reports its tools when it connects." }
            } @else {
                div.window-named {
                    @for name in names {
                        (named("tool_runs", name, html! {
                            span.window-number {
                                input.input name="tool_runs.value" type="number" min="1" max=(workers::MAX_RUNS)
                                    inputmode="numeric" aria-label={ "Runs at once with " (name) }
                                    value=[s.tool_runs.get(name)];
                                span.meta { "runs" }
                            }
                        }))
                    }
                }
            }
        }))
        (block("When it goes silent", "", html! {
            (number_field(&format!("{id}-lease"), "lease_secs", "Lease",
                "How long a claimed run stays with this worker when it goes silent.",
                (workers::MIN_LEASE_SECS, workers::MAX_LEASE_SECS), s.lease_secs, "seconds"))
        }))
    };
    section(
        LIMITS,
        "Limits",
        html! { "How much it does at the same time." },
        shown,
        body,
    )
}

/// Any of them, or only the ones ticked. The ticks show once they count.
fn picks(name: &str, legend: &str, any: &str, only: bool, list: Markup) -> Markup {
    html! {
        section.window-block {
            h3 { (legend) }
            fieldset.window-choice {
                legend.sr-only { (legend) }
                label { input.input type="radio" name=(name) value="any" checked[!only]; (any) }
                label { input.input type="radio" name=(name) value="only" checked[only]; "Only the ones picked" }
            }
            div.chips.window-picks { (list) }
        }
    }
}

fn scope(data: &PageData, view: &WorkerView, shown: &str) -> Markup {
    let s = &view.settings.settings;
    let agents = html! {
        @if data.agents.is_empty() { p.meta { "No agent is placed on a worker yet." } }
        @for agent in &data.agents {
            label {
                input.input type="checkbox" name="agent" value=(agent.id)
                    checked[s.agents.as_ref().is_some_and(|ids| ids.contains(&agent.id))];
                (agent.name)
            }
        }
    };
    let projects = html! {
        @for project in &data.projects {
            label title=(project.name) {
                input.input type="checkbox" name="project" value=(project.key)
                    checked[s.projects.as_ref().is_some_and(|keys| keys.contains(&project.key))];
                (project.key)
            }
        }
    };
    section(
        "runs",
        "What it runs",
        html! { "Which agents and projects may use this machine." },
        shown,
        html! {
            (picks("agents_scope", "Agents", "Any agent placed on a worker", s.agents.is_some(), agents))
            (picks("projects_scope", "Projects", "Any project", s.projects.is_some(), projects))
        },
    )
}

fn tool_row(tool: &Tool, own: bool) -> Markup {
    let ok = tool.status == ToolStatus::Ok;
    html! {
        li data-tool=(tool.name) {
            (listing::tile(if ok { 1 } else { 3 }, if ok { ICON_CHECK } else { listing::ICON_WARN }))
            div {
                span.row-name { (tool.name) }
                span.meta.row-line.mono title=(tool.path) { (tool.path) }
            }
            span.meta.wide-only { (tool.version) }
            span.meta data-bad[!ok] {
                @if !ok { (tool_word(tool)) }
                @else if own { "Your own" }
                @else {
                    @match tool.signed_in {
                        SignedIn::Yes => { "Signed in" }
                        SignedIn::No => { "Not signed in" }
                        SignedIn::Unknown => { "Ready" }
                    }
                }
            }
        }
    }
}

fn tools(data: &PageData, view: &WorkerView, shown: &str) -> Markup {
    let s = &view.settings.settings;
    let own = |name: &str| s.custom_tools.iter().any(|tool| tool.name == name);
    let names: Vec<&str> = tool_names(view).into_iter().filter(|n| !own(n)).collect();
    let checked = view.tools.iter().map(|(_, checked)| *checked).max();
    let about = html! {
        "The programs it found"
        @if let Some(checked) = checked { ", checked " (when(data.now, checked)) }
        "."
    };
    let custom = |name: &str, command: &str| {
        html! {
            div {
                input.input.mono name="custom_tools.name" value=(name) placeholder="Name" aria-label="Name of the tool"
                    maxlength="40" spellcheck="false" autocomplete="off";
                input.input.mono name="custom_tools.value" value=(command) placeholder="Command that shows it works"
                    aria-label="Command that shows it works" maxlength="1000" spellcheck="false" autocomplete="off";
            }
        }
    };
    let body = html! {
        @if view.tools.is_empty() {
            p.meta { "None reported yet. The worker reports them when it connects." }
        } @else {
            ul.window-rows.rows-tools {
                @for (tool, _) in &view.tools { (tool_row(tool, own(&tool.name))) }
            }
        }
        @if !names.is_empty() {
            (block("Use another copy", "When the one it found is not the one you want.", html! {
                div.window-named {
                    @for name in names {
                        (text_value("tool_paths", name, s.tool_paths.get(name), "Found by itself"))
                    }
                }
            }))
        }
        (block("Your own tools", "Looked for as well. Clear a line to take it off the list.", html! {
            div.window-named {
                @for tool in &s.custom_tools { (custom(&tool.name, &tool.test_command)) }
                (custom("", ""))
            }
        }))
    };
    section("tools", "Tools", about, shown, body)
}

fn folders(data: &PageData, view: &WorkerView, id: &str, shown: &str) -> Markup {
    let s = &view.settings.settings;
    let keys: BTreeSet<&String> = data
        .projects
        .iter()
        .map(|project| &project.key)
        .chain(s.clone_urls.keys())
        .collect();
    let body = html! {
        div.field {
            label.label for={ (id) "-work-dir" } { "Working folder" }
            input.input.mono id={ (id) "-work-dir" } name="work_dir" maxlength="400" spellcheck="false"
                autocomplete="off" placeholder="The worker\u{2019}s own default" value=[&s.work_dir];
        }
        (block("Clone addresses", "For a project this machine reaches another way than the server does.", html! {
            div.window-named {
                @for key in keys {
                    (text_value("clone_urls", key, s.clone_urls.get(key), "Same as the project"))
                }
            }
        }))
    };
    section(
        "folders",
        "Folders",
        html! { "Where it keeps working copies and where it gets them." },
        shown,
        body,
    )
}
