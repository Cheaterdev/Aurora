//! The page that lists every run, and its live part: the runs going on now as
//! cards, with their plan, changed lines and last action, then the finished
//! ones as rows the script sorts into days.

use aurora_store::run_list::{Filter, Row};
use aurora_store::runs::{self, BudgetLimit, Progress, QueueEntry, RunStatus};
use maud::{Markup, html};

use super::data::RunListData;
use super::encode_component;
use super::ideas_view::sentence;
use super::listing;
use super::shell;
use super::time::when_tag;
use super::view::{Frame, cost_text, duration_text, layout, picker_at};

const STATUSES: [RunStatus; 7] = [
    RunStatus::Queued,
    RunStatus::Starting,
    RunStatus::Running,
    RunStatus::Succeeded,
    RunStatus::Failed,
    RunStatus::Interrupted,
    RunStatus::Canceled,
];

pub(super) const ICON_CHECK: &str = "M5 12l5 5L20 7";
pub(super) const ICON_X: &str = "M18 6L6 18 M6 6l12 12";

fn address(filter: &Filter, page: i64) -> String {
    let mut parts = Vec::new();
    if let Some(status) = filter.status {
        parts.push(format!("status={}", status.as_str()));
    }
    if let Some(agent) = filter.agent_id {
        parts.push(format!("agent={agent}"));
    }
    if let Some(project) = &filter.project {
        parts.push(format!("project={}", encode_component(project)));
    }
    if page > 1 {
        parts.push(format!("page={page}"));
    }
    if parts.is_empty() {
        "/runs".to_string()
    } else {
        format!("/runs?{}", parts.join("&"))
    }
}

/// A picker of the filter form with its name before it.
pub(super) fn filter_picker(
    id: &str,
    name: &str,
    label: &str,
    options: &[(String, Markup)],
    chosen: &str,
) -> Markup {
    html! {
        div.filter-pick {
            span.filter-pick-label id={ (id) "-label" } { (label) }
            (picker_at(id, name, options, chosen))
        }
    }
}

fn filters(data: &RunListData) -> Markup {
    let filter = &data.filter;
    let any = |word: &str| (String::new(), html! { (word) });
    let mut statuses = vec![any("Any")];
    statuses.extend(STATUSES.map(|s| (s.as_str().to_string(), html! { (s.as_str()) })));
    let mut agents = vec![any("All")];
    agents.extend(
        data.listing
            .agents
            .iter()
            .map(|(id, name)| (id.to_string(), html! { (name) })),
    );
    let mut projects = vec![any("All")];
    projects.extend(
        data.listing
            .projects
            .iter()
            .map(|(key, name)| (key.clone(), html! { span.ident { (key) } " " (name) })),
    );
    html! {
        (listing::filter("Filter runs", "Filter the runs shown by card, title or team"))
        // A choice reloads the list at once (the script sends the form).
        form.run-filters method="get" action="/runs" data-autosubmit {
            (filter_picker("runs-status", "status", "Status",
                &statuses, filter.status.map_or("", |s| s.as_str())))
            (filter_picker("runs-agent", "agent", "Team",
                &agents, &filter.agent_id.map(|a| a.to_string()).unwrap_or_default()))
            (filter_picker("runs-project", "project", "Project",
                &projects, filter.project.as_deref().unwrap_or("")))
            button.sr-only type="submit" { "Apply the filters" }
            @if !filter.is_empty() {
                a.btn data-variant="ghost" href="/runs" { "Clear filters" }
            }
        }
    }
}

pub fn page(data: &RunListData) -> Markup {
    let mut frame = Frame::new("Runs", "runs");
    frame.user = Some(&data.user);
    frame.last_event = Some(data.last_event);
    let count = |status: RunStatus| {
        data.listing
            .rows
            .iter()
            .filter(|r| r.status == status)
            .count()
    };
    let running = count(RunStatus::Running) + count(RunStatus::Starting);
    let queued = count(RunStatus::Queued);
    let summary = if running + queued > 0 {
        html! { (running) " running · " (queued) " queued" }
    } else {
        html! { "Every agent run, newest first. The list updates by itself." }
    };
    layout(
        &frame,
        html! {
            section.page.projects-page.list-page.runs-page #list-page {
                (listing::head("Runs", Some(summary), filters(data)))
                (fragment(data))
            }
        },
    )
}

/// "31.2k", "980".
pub(super) fn short_count(n: i64) -> String {
    if n < 1_000 {
        n.max(0).to_string()
    } else if n < 1_000_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    }
}

fn tokens(run: &Row) -> Option<i64> {
    match (run.input_tokens, run.output_tokens) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
    }
}

/// `+12 −3`: lines added and removed, a side that is zero left out.
pub(super) fn diffstat(added: i64, removed: i64) -> Markup {
    html! {
        span.diffstat {
            @if added > 0 { ins { "+" (added) } }
            @if added > 0 && removed > 0 { " " }
            @if removed > 0 { del { "\u{2212}" (removed) } }
        }
    }
}

fn changed(progress: &Progress) -> bool {
    progress.lines_added > 0 || progress.lines_removed > 0
}

fn file_count(n: i64) -> String {
    listing::count(usize::try_from(n).unwrap_or(0), "file", "files")
}

/// The plan as a bar of steps and the step worked on, in words.
pub(super) fn plan_bar(progress: &Progress) -> Markup {
    let plan = progress.plan.as_deref().unwrap_or_default();
    html! {
        span.plan-bar aria-hidden="true" {
            @if plan.is_empty() {
                i {}
            }
            @for (i, step) in plan.iter().enumerate() {
                i data-s=(if step.done() {
                    "done"
                } else if plan[..i].iter().all(|s| s.done()) {
                    "now"
                } else {
                    "todo"
                }) {}
            }
        }
    }
}

fn plan_line(progress: &Progress, queued: bool) -> Markup {
    let place = progress.plan_place();
    let current = progress
        .plan
        .as_deref()
        .and_then(|plan| plan.iter().find(|s| !s.done()).or(plan.last()));
    html! {
        div.plan-line {
            (plan_bar(progress))
            span.plan-row {
                span.plan-text {
                    @if let (Some((at, of)), Some(step)) = (place, current) {
                        b { "Step " (at) " of " (of) } " · " (step.text)
                    } @else if queued {
                        "Not started"
                    } @else {
                        "No plan yet"
                    }
                }
                @if changed(progress) {
                    (diffstat(progress.lines_added, progress.lines_removed))
                }
            }
        }
    }
}

fn ident(run: &Row) -> String {
    format!("{}-{}", run.project, run.issue_number)
}

fn filter_words(run: &Row) -> String {
    format!(
        "{} {} {} {}",
        ident(run),
        run.title,
        run.agent,
        run.status.as_str()
    )
    .to_lowercase()
}

fn run_href(run: &Row) -> String {
    format!("/p/{}/runs/{}", run.project, run.run_id)
}

/// Why a queued run has not started.
pub(super) fn held_by(run: &QueueEntry) -> String {
    match run.waiting_on {
        "context" => format!("Held back by its context ({})", runs::CONTEXT_BUSY),
        "area" => format!("Held back by an overlap ({})", run.reason),
        "blocked" | "cycle" | "coordinator" | "worker" => sentence(&run.reason),
        "agent" => "Held back by the agent's own limit".to_string(),
        _ => "Waits for a free slot; it starts by itself, oldest first".to_string(),
    }
}

fn now_card(now: i64, run: &Row, held: Option<&String>) -> Markup {
    let queued = run.status == RunStatus::Queued;
    let menu_id = format!("run-{}-menu", run.run_id);
    let tokens_so_far = tokens(run);
    html! {
        article.card.now-card data-run=(run.run_id) data-filter=(filter_words(run)) {
            header {
                @if queued {
                    (listing::tile(6, listing::ICON_CLOCK))
                } @else {
                    (listing::tile(0, listing::ICON_PLAY))
                }
                div.now-title {
                    h3 {
                        span.ident { (ident(run)) }
                        " "
                        a.run-open href=(run_href(run)) {
                            (run.title)
                            span.sr-only { ", run " (run.run_id) }
                        }
                    }
                    p.line {
                        @match (run.status, run.started) {
                            (RunStatus::Queued, _) => {
                                "Queued "
                                @if let Some(at) = run.queued_at { (when_tag(at)) }
                            }
                            (_, Some(started)) => {
                                span.running {
                                    span.work-dot aria-hidden="true" {}
                                    (run.status.as_str()) " for "
                                    span.elapsed data-since=(started) { (duration_text(now - started)) }
                                }
                            }
                            _ => { (run.status.as_str()) }
                        }
                    }
                }
                (listing::menu(&menu_id, &format!("Run {}", run.run_id), html! {
                    a role="menuitem" href=(run_href(run)) {
                        (shell::icon(listing::ICON_TERMINAL)) "Open the run"
                    }
                    a role="menuitem" href={ "/p/" (run.project) "/" (run.issue_number) } {
                        (shell::icon(listing::ICON_DOC)) "Open " (ident(run))
                    }
                    hr role="separator";
                    button.danger-item role="menuitem" type="button" data-action="cancel-run"
                        data-run-id=(run.run_id) {
                        (shell::icon(listing::ICON_BAN)) "Cancel the run"
                    }
                }))
            }
            section {
                (plan_line(&run.progress, queued))
                @if queued {
                    div.tail.wait {
                        (shell::icon(listing::ICON_PAUSE))
                        span { (held.map_or("Waits to start", String::as_str)) }
                    }
                } @else {
                    div.tail {
                        (shell::icon(listing::ICON_TERMINAL))
                        span {
                            @if let Some(activity) = &run.progress.activity {
                                (activity)
                            } @else {
                                "Starting up…"
                            }
                        }
                    }
                }
            }
            footer.line {
                span.avatar.avatar-sm.avatar-agent aria-hidden="true" { (shell::icon(listing::ICON_BOT)) }
                (run.agent) " · "
                @if let Some(n) = tokens_so_far {
                    (short_count(n)) " tokens so far"
                } @else if queued {
                    "waiting"
                } @else {
                    "tokens not reported yet"
                }
            }
        }
    }
}

/// How a finished run ended: the tile's colour and icon.
fn ending(run: &Row) -> (usize, &'static str) {
    match run.status {
        RunStatus::Succeeded => (1, ICON_CHECK),
        RunStatus::Failed => (3, ICON_X),
        RunStatus::Interrupted => (2, listing::ICON_PAUSE),
        _ => (6, listing::ICON_BAN),
    }
}

fn row(run: &Row) -> Markup {
    let (hue, icon) = ending(run);
    let at = run.started.or(run.queued_at).unwrap_or(run.created);
    html! {
        article.item.run-row data-variant="outline" data-run=(run.run_id)
            data-filter=(filter_words(run)) {
            figure { (listing::tile(hue, icon)) }
            section {
                h2 {
                    span.ident { (ident(run)) }
                    " "
                    a.run-open href=(run_href(run)) {
                        (run.title)
                        span.sr-only { ", run " (run.run_id) }
                    }
                    " "
                    span.badge data-variant=(super::view::run_variant(run.status.as_str()))
                        data-status=(run.status.as_str()) { (run.status.as_str()) }
                    @if run.limit_hit {
                        span.chip.chip-warn { (shell::icon(listing::ICON_WARN)) "usage limit reached" }
                    } @else if let Some(limit) = run.budget_stop {
                        span.chip.chip-warn {
                            (shell::icon(listing::ICON_WARN))
                            @match limit {
                                BudgetLimit::Cost => "stopped by the cost budget",
                                BudgetLimit::Duration => "stopped by the time budget",
                            }
                        }
                    }
                }
                p {
                    span.avatar.avatar-sm.avatar-agent aria-hidden="true" { (shell::icon(listing::ICON_BOT)) }
                    (run.agent) " · "
                    @if run.started.is_some() { "started " } @else { "never started, queued " }
                    (when_tag(at))
                }
            }
            aside {
                @if changed(&run.progress) {
                    span title="Lines the run's file writes and edits changed" {
                        (diffstat(run.progress.lines_added, run.progress.lines_removed))
                        " " span.muted { (file_count(run.progress.files_edited.max(run.files_changed))) }
                    }
                } @else if run.files_changed > 0 {
                    span { (file_count(run.files_changed)) " changed" }
                } @else if run.ahead > 0 {
                    span { (listing::count(usize::try_from(run.ahead).unwrap_or(0), "commit", "commits")) }
                } @else if run.started.is_some() {
                    span.muted { "no changes" }
                }
                @if let Some(ms) = run.duration_ms {
                    span { "took " span.num { (duration_text(ms)) } }
                }
                @if let Some(n) = tokens(run) {
                    span { span.num { (short_count(n)) } " tokens" }
                } @else if run.started.is_some() {
                    span.muted { "tokens not reported" }
                }
                @if let Some(cost) = run.cost_micros {
                    span.num { (cost_text(cost)) }
                }
            }
        }
    }
}

/// Everything that changes: the page script replaces this element.
pub fn fragment(data: &RunListData) -> Markup {
    let listing = &data.listing;
    let (active, done): (Vec<&Row>, Vec<&Row>) =
        listing.rows.iter().partition(|r| r.status.is_active());
    html! {
        div #run-index data-now=(data.now) data-live[!active.is_empty()] {
            @if !active.is_empty() {
                section.list-section.now-section aria-labelledby="runs-now" {
                    h2.day-head #runs-now {
                        "Now " span.badge data-variant="secondary" { (active.len()) }
                    }
                    div.now-grid { @for run in &active { (now_card(data.now, run, data.held.get(&run.run_id))) } }
                }
            }
            @if !done.is_empty() {
                // The script sorts the rows into Today, Yesterday and Earlier.
                div.item-group #run-rows { @for run in &done { (row(run)) } }
            }
            @if !listing.rows.is_empty() {
                (listing::none_found("run", "Try other words, or clear the filter."))
            } @else if !listing.any {
                div.empty {
                    header {
                        figure { (shell::icon(listing::ICON_PLAY)) }
                        h2 { "No runs yet." }
                        p {
                            "Start one from a card or an "
                            a href="/settings/teams" { "agent team" }
                            ". Runs show up here as they start."
                        }
                    }
                }
            } @else if data.page > 1 {
                div.empty {
                    header {
                        figure { (shell::icon(listing::ICON_PLAY)) }
                        h2 { "No runs on this page." }
                        p { a href=(address(&data.filter, 1)) { "Go to the newest" } "." }
                    }
                }
            } @else {
                div.empty {
                    header {
                        figure { (shell::icon(listing::ICON_FILTER)) }
                        h2 { "No runs match these filters." }
                        p { a href="/runs" { "Clear the filters" } " to see every run." }
                    }
                }
            }
            @if data.page > 1 || listing.more {
                nav.pager aria-label="Run pages" {
                    @if data.page > 1 {
                        a.btn data-variant="outline" data-size="sm" href=(address(&data.filter, data.page - 1)) { "Newer" }
                    }
                    span.pager-page { "Page " (data.page) }
                    @if listing.more {
                        a.btn data-variant="outline" data-size="sm" href=(address(&data.filter, data.page + 1)) { "Older" }
                    }
                }
            }
        }
    }
}
