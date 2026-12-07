//! The page that lists every run, and its live part.

use aurora_store::run_list::{Filter, Row};
use aurora_store::runs::{BudgetLimit, RunStatus};
use maud::{Markup, html};

use super::data::RunListData;
use super::encode_component;
use super::forms::empty_box;
use super::time::when_tag;
use super::view::{Frame, duration_text, layout, run_variant, tokens_text};

const STATUSES: [RunStatus; 7] = [
    RunStatus::Queued,
    RunStatus::Starting,
    RunStatus::Running,
    RunStatus::Succeeded,
    RunStatus::Failed,
    RunStatus::Interrupted,
    RunStatus::Canceled,
];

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

pub fn page(data: &RunListData) -> Markup {
    let mut frame = Frame::new("Runs", "runs");
    frame.user = Some(&data.user);
    frame.last_event = Some(data.last_event);
    let filter = &data.filter;
    layout(
        &frame,
        html! {
            section.page.runs-page {
                h1 { "Runs" }
                p.hint { "Every agent run, newest first. The list updates by itself." }
                form.search-filters method="get" action="/runs" {
                    div.field {
                        label.label for="runs-status" { "Status" }
                        select.select #runs-status name="status" {
                            option value="" { "Any status" }
                            @for status in STATUSES {
                                option value=(status.as_str())
                                    selected[filter.status == Some(status)] {
                                    (status.as_str())
                                }
                            }
                        }
                    }
                    div.field {
                        label.label for="runs-agent" { "Agent" }
                        select.select #runs-agent name="agent" {
                            option value="" { "All agents" }
                            @for (id, name) in &data.listing.agents {
                                option value=(id) selected[filter.agent_id == Some(*id)] {
                                    (name)
                                }
                            }
                        }
                    }
                    div.field {
                        label.label for="runs-project" { "Project" }
                        select.select #runs-project name="project" {
                            option value="" { "All projects" }
                            @for (key, name) in &data.listing.projects {
                                option value=(key)
                                    selected[filter.project.as_deref() == Some(key.as_str())] {
                                    (key) " " (name)
                                }
                            }
                        }
                    }
                    button.btn data-variant="primary" type="submit" { "Filter" }
                    @if !filter.is_empty() {
                        a.btn data-variant="outline" href="/runs" { "Clear filters" }
                    }
                }
                (fragment(data))
            }
        },
    )
}

/// Everything that changes: the page script replaces this element.
pub fn fragment(data: &RunListData) -> Markup {
    let listing = &data.listing;
    html! {
        div #run-index data-now=(data.now) {
            @if !listing.rows.is_empty() {
                ul.run-index aria-label="Runs" {
                    @for run in &listing.rows { (row(data.now, run)) }
                }
            } @else if !listing.any {
                (empty_box(html! {
                    "No runs yet. Start one from an issue or an "
                    a href="/agents" { "agent's page" }
                    "."
                }))
            } @else if data.page > 1 {
                (empty_box(html! {
                    "No runs on this page. "
                    a href=(address(&data.filter, 1)) { "Go to the newest" }
                    "."
                }))
            } @else {
                (empty_box(html! {
                    "No runs match these filters. "
                    a href="/runs" { "Clear the filters" }
                    "."
                }))
            }
            @if data.page > 1 || listing.more {
                nav.pager aria-label="Run pages" {
                    @if data.page > 1 {
                        a.btn data-variant="outline" href=(address(&data.filter, data.page - 1)) { "Newer" }
                    }
                    span.pager-page { "Page " (data.page) }
                    @if listing.more {
                        a.btn data-variant="outline" href=(address(&data.filter, data.page + 1)) { "Older" }
                    }
                }
            }
        }
    }
}

fn row(now: i64, run: &Row) -> Markup {
    html! {
        li data-run=(run.run_id) {
            span.badge data-variant=(run_variant(run.status.as_str()))
                data-status=(run.status.as_str()) { (run.status.as_str()) }
            // The one link of a row; the stylesheet stretches it over the row.
            a.run-open href={ "/p/" (run.project) "/runs/" (run.run_id) } {
                span.key { (run.project) "-" (run.issue_number) }
                " "
                span.dash-title { (run.title) }
                span.sr-only { ", run " (run.run_id) }
            }
            span.meta { "Project " (run.project) }
            span.meta { "Agent " (run.agent) }
            span.meta {
                @if let Some(started) = run.started {
                    "started " (when_tag(started))
                } @else if let (RunStatus::Queued, Some(queued)) = (run.status, run.queued_at) {
                    "queued " (when_tag(queued))
                } @else {
                    "never started"
                }
            }
            @if let Some(ms) = run.duration_ms {
                span.meta { "took " (duration_text(ms)) }
            } @else if let (true, Some(started)) = (run.status.holds_slot(), run.started) {
                span.meta {
                    "running for "
                    span.elapsed data-since=(started) { (duration_text(now - started)) }
                }
            }
            @if let Some(tokens) = tokens_text(run.input_tokens, run.output_tokens) {
                span.meta { (tokens) }
            } @else if !run.status.is_active() && run.started.is_some() {
                span.meta { "tokens not reported" }
            }
            @if run.limit_hit {
                span.meta { "usage limit reached" }
            } @else if let Some(limit) = run.budget_stop {
                span.meta {
                    @match limit {
                        BudgetLimit::Cost => "stopped by the cost budget",
                        BudgetLimit::Duration => "stopped by the time budget",
                    }
                }
            }
        }
    }
}
