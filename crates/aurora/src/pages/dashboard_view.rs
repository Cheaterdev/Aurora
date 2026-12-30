//! Markup of the live dashboard (`/dashboard`): four figures, what runs and
//! waits, a chart of the runs that ended, the last ones, and each agent's day.
//! Bars are SVG with sizes in attributes, so the page needs no inline style.

use aurora_store::dashboard::{Bucket, Dashboard, Outcome};
use aurora_store::plans::Overview;
use aurora_store::runs::{RunStatus, UsageTotals};
use maud::{Markup, html};

use super::data::DashboardData;
use super::listing;
use super::plans_view;
use super::runs_view::{ICON_CHECK, ICON_X, short_count};
use super::shell;
use super::time::{utc_iso, utc_text, when_tag};
use super::view::{Frame, cost_text, duration_text, elapsed, layout};

pub(super) const ICON_DOLLAR: &str = "M12 3v18 M16.5 7.5c0-1.7-2-3-4.5-3s-4.5 1.3-4.5 3 2 2.7 4.5 3 4.5 1.3 4.5 3-2 3-4.5 3-4.5-1.3-4.5-3";
pub(super) const ICON_DASHBOARDS: &str = "M3 3h8v10H3z M13 3h8v6h-8z M13 11h8v10h-8z M3 15h8v6H3z";
pub(super) const ICON_GAUGE: &str = "M4 18a8 8 0 1 1 16 0 M12 18l4-6";

pub fn dashboard_page(data: &DashboardData) -> Markup {
    let mut frame = Frame::new("Dashboard", "dashboard");
    frame.user = Some(&data.user);
    frame.last_event = Some(data.last_event);
    layout(
        &frame,
        html! {
            section.page.projects-page.dash-page {
                (listing::head("Dashboard", Some(html! {
                    span.dash-pulse aria-hidden="true" {}
                    span #dash-summary { (summary_words(&data.plans)) }
                }), html! {
                    a.btn data-variant="outline" href="/dashboards" {
                        (shell::icon(ICON_DASHBOARDS)) "Dashboards"
                    }
                    a.btn data-variant="outline" href="/runs" {
                        (shell::icon(listing::ICON_PLAY)) "All runs"
                    }
                    (plans_view::new_idea_button())
                }))
                (dashboard_fragment(&data.dashboard, &data.plans))
                (plans_view::new_idea_dialog(&data.projects))
            }
        },
    )
}

fn summary_words(plans: &Overview) -> String {
    let words = plans_view::summary(plans)
        .unwrap_or_else(|| "what the agents are doing right now".to_string());
    format!("Live \u{b7} {words}")
}

/// Everything that changes: the page script replaces this element when a run
/// changes. The `elapsed` spans carry their start time for the script's clock.
pub fn dashboard_fragment(d: &Dashboard, plans: &Overview) -> Markup {
    html! {
        div #dashboard.dashboard data-now=(d.now) data-summary=(summary_words(plans)) {
            (plans_view::blocks(plans))
            (figures(d))
            div.card.dash-now {
                (working(d))
                (waiting(d))
            }
            (throughput(d))
            div.dash-row {
                (recent(d))
                (agents(d))
            }
        }
    }
}

fn plural(n: i64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

pub(super) fn agent_avatar(name: &str) -> Markup {
    html! {
        span.avatar.avatar-sm.avatar-agent title=(name) aria-hidden="true" {
            (shell::icon(listing::ICON_BOT))
        }
    }
}

/// The coloured square of a figure or a quiet message, in a project-tile hue.
pub(super) fn mark(hue: usize, icon: &str) -> Markup {
    html! { span.dash-mark data-hue=(hue) aria-hidden="true" { (shell::icon(icon)) } }
}

fn issue_title(project: &str, number: i64, issue: &str, title: &str) -> Markup {
    html! {
        a.dash-key href={ "/p/" (project) "/" (number) } { (issue) }
        span.dash-title { (title) }
    }
}

/// Parts laid end to end on a 100-unit track, `most` filling it.
pub(super) fn meter(parts: &[(i64, &str)], most: i64, label: &str) -> Markup {
    let most = most.max(1);
    let mut at = 0;
    let placed: Vec<(i64, i64, &str)> = parts
        .iter()
        .map(|(value, class)| {
            let width = value.max(&0) * 100 / most;
            let start = at;
            at += width;
            (start, width, *class)
        })
        .collect();
    html! {
        svg.dash-meter viewBox="0 0 100 6" preserveAspectRatio="none" role="img" aria-label=(label) {
            rect.dash-track x="0" y="0" width="100" height="6" {}
            @for (x, width, class) in placed {
                rect class=(class) x=(x) y="0" width=(width) height="6" {}
            }
        }
    }
}

fn figures(d: &Dashboard) -> Markup {
    let today = &d.cost_today.total;
    let ended = d.throughput.daily.last();
    let succeeded = ended.map_or(0, |b| b.succeeded);
    let did_not = today.runs - succeeded;
    let mut busy: Vec<(i64, &str)> = d
        .active
        .iter()
        .map(|r| (r.agent_id, r.agent.as_str()))
        .collect();
    busy.sort_unstable();
    busy.dedup();
    let longest = d.queued.iter().map(|q| q.queued_at).min();
    html! {
        ul.dash-figures aria-label="Summary" {
            li.card.dash-figure {
                div.dash-figure-top { span { "Running now" } (mark(0, listing::ICON_PLAY)) }
                strong { (d.active.len()) }
                p.dash-sub {
                    @if busy.is_empty() {
                        "no team busy"
                    } @else {
                        span.dash-faces {
                            @for (_, name) in busy.iter().take(4) { (agent_avatar(name)) }
                        }
                        (plural(i64::try_from(busy.len()).unwrap_or(0), "team busy", "teams busy"))
                    }
                }
            }
            li.card.dash-figure {
                div.dash-figure-top { span { "Waiting" } (mark(2, listing::ICON_INBOX)) }
                strong { (d.queued_total) }
                p.dash-sub {
                    @if let Some(since) = longest {
                        "longest " (elapsed(d.now, since))
                    } @else {
                        "nothing queued"
                    }
                }
            }
            li.card.dash-figure {
                div.dash-figure-top { span { "Ended today" } (mark(1, ICON_CHECK)) }
                strong { (today.runs) }
                @if today.runs == 0 {
                    p.dash-sub { "No run has ended today." }
                } @else {
                    (meter(&[(succeeded, "dash-ok"), (did_not.max(0), "dash-other")], today.runs,
                        &format!("{succeeded} succeeded, {} did not", did_not.max(0))))
                    p.dash-sub { (succeeded) " succeeded \u{b7} " (did_not.max(0)) " did not" }
                }
            }
            li.card.dash-figure {
                div.dash-figure-top { span { "Cost today" } (mark(4, ICON_DOLLAR)) }
                // Unknown is never shown as 0.
                @if today.runs == 0 {
                    strong { "\u{2013}" }
                } @else if today.runs_with_cost == 0 {
                    strong.not-reported { "not reported" }
                } @else {
                    strong { (cost_text(today.cost_micros)) }
                }
                p.dash-sub {
                    @if today.runs > 0 && today.runs_with_cost < today.runs {
                        (today.runs_with_cost) " of " (plural(today.runs, "run", "runs")) " reported a cost"
                    } @else if today.runs > 0 {
                        "from " (plural(today.runs, "run", "runs"))
                    } @else {
                        "nothing to add up yet"
                    }
                }
            }
        }
    }
}

/// A calm box for a part with nothing in it.
pub(super) fn quiet(icon: &str, words: Markup) -> Markup {
    html! {
        div.dash-quiet {
            (mark(6, icon))
            p { (words) }
        }
    }
}

pub(super) fn card_head(id: &str, title: &str, count: Option<i64>, tools: Markup) -> Markup {
    html! {
        header {
            h2 #(id) {
                (title)
                @if let Some(n) = count { " " span.badge data-variant="secondary" { (n) } }
            }
            (tools)
        }
    }
}

fn working(d: &Dashboard) -> Markup {
    let count = i64::try_from(d.active.len()).unwrap_or(0);
    html! {
        section.dash-pane aria-labelledby="dash-active-h" {
            (card_head("dash-active-h", "Working now", (count > 0).then_some(count), html! {}))
            section {
                @if d.active.is_empty() {
                    (quiet(listing::ICON_BOT, html! {
                        strong { "No agent is running right now." }
                        " Start a run from a card or an "
                        a href="/settings/teams" { "agent team" } "."
                    }))
                } @else {
                    ul.dash-runs {
                        @for run in &d.active {
                            li.dash-run {
                                span.dash-spin.work-spin aria-hidden="true" {}
                                div.dash-what {
                                    p.dash-line { (issue_title(&run.project, run.issue_number, &run.issue, &run.title)) }
                                    p.dash-by {
                                        (agent_avatar(&run.agent))
                                        a href={ "/agents/" (run.agent_id) } { (run.agent) }
                                        a href={ "/p/" (run.project) "/runs/" (run.run_id) } { "Run " (run.run_id) }
                                        @if run.status == RunStatus::Starting {
                                            span.badge data-variant="outline" { "starting" }
                                        }
                                    }
                                }
                                span.dash-clock title="Running for" { (elapsed(d.now, run.since)) }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn held_by(waiting_on: &str, reason: &str) -> String {
    match waiting_on {
        "context" => format!(
            "held back by its context ({})",
            aurora_store::runs::CONTEXT_BUSY
        ),
        "area" => format!("held back by an overlap ({reason})"),
        "blocked" | "cycle" | "coordinator" => reason.to_string(),
        "agent" => "held back by the agent's own limit".to_string(),
        _ => "held back by the overall limit".to_string(),
    }
}

fn waiting(d: &Dashboard) -> Markup {
    html! {
        section.dash-pane aria-labelledby="dash-queue-h" {
            (card_head("dash-queue-h", "Waiting for a slot", (d.queued_total > 0).then_some(d.queued_total), html! {}))
            section {
                @if d.queued.is_empty() {
                    (quiet(listing::ICON_INBOX, html! { "Nothing is waiting for a slot." }))
                } @else {
                    ol.dash-queue {
                        @for run in &d.queued {
                            li {
                                span.dash-pos { (run.position) }
                                div.dash-what {
                                    p.dash-line { (issue_title(&run.project, run.issue_number, &run.issue, &run.title)) }
                                    p.dash-by {
                                        (agent_avatar(&run.agent))
                                        a href={ "/agents/" (run.agent_id) } { (run.agent) }
                                        span { (held_by(run.waiting_on, &run.reason)) }
                                    }
                                }
                                span.dash-clock title="Waiting for" { (elapsed(d.now, run.queued_at)) }
                            }
                        }
                    }
                    @if d.queued_total > i64::try_from(d.queued.len()).unwrap_or(i64::MAX) {
                        p.dash-sub { "Showing the oldest " (d.queued.len()) " of " (d.queued_total) "." }
                    }
                }
            }
        }
    }
}

const CHART_WIDTH: i64 = 960;
const CHART_HEIGHT: i64 = 180;
/// Room under the bars for the labels.
const CHART_FOOT: i64 = 20;
const CHART_TOP: i64 = 12;

/// Runs that ended per bucket: the part that succeeded at the bottom, the rest
/// above it, each bar's numbers in its `title` and the whole in the label.
fn bar_chart(buckets: &[Bucket], what: &str, label: fn(i64) -> String) -> Markup {
    let count = i64::try_from(buckets.len()).unwrap_or(1).max(1);
    let most = buckets.iter().map(|b| b.finished).max().unwrap_or(0).max(1);
    let total: i64 = buckets.iter().map(|b| b.finished).sum();
    let slot = CHART_WIDTH / count;
    let bar = (slot * 3 / 4).max(2);
    let base = CHART_HEIGHT - CHART_FOOT;
    let plot = base - CHART_TOP;
    let summary = format!("Runs that ended per {what}: {total} in all, at most {most} in one.");
    let middle = buckets.get(buckets.len() / 2).map_or(0, |b| b.start);
    html! {
        svg.dash-chart role="img" aria-label=(summary)
            viewBox={ "0 0 " (CHART_WIDTH) " " (CHART_HEIGHT) } {
            @for step in 0..=2 {
                @let y = base - plot * step / 2;
                line.dash-grid x1="0" y1=(y) x2=(CHART_WIDTH) y2=(y) {}
            }
            text.dash-axis x="0" y="9" { (most) }
            @for (index, bucket) in buckets.iter().enumerate() {
                @let x = i64::try_from(index).unwrap_or(0) * slot + (slot - bar) / 2;
                @let ok = bucket.succeeded * plot / most;
                @let all = (bucket.finished * plot / most).max(i64::from(bucket.finished > 0));
                g {
                    title {
                        (label(bucket.start)) ": " (plural(bucket.finished, "run", "runs"))
                        " ended, " (bucket.succeeded) " succeeded"
                    }
                    rect.dash-hit x=(x - (slot - bar) / 2) y="0" width=(slot) height=(base) {}
                    @if all > ok {
                        rect.dash-other x=(x) y=(base - all) width=(bar) height=(all - ok) rx="2" {}
                    }
                    @if ok > 0 {
                        rect.dash-ok x=(x) y=(base - ok) width=(bar) height=(ok) rx="2" {}
                    }
                }
            }
            text.dash-axis x="0" y=(CHART_HEIGHT - 4) { (label(buckets.first().map_or(0, |b| b.start))) }
            text.dash-axis x=(CHART_WIDTH / 2) y=(CHART_HEIGHT - 4) text-anchor="middle" { (label(middle)) }
            text.dash-axis x=(CHART_WIDTH) y=(CHART_HEIGHT - 4) text-anchor="end" {
                (label(buckets.last().map_or(0, |b| b.start)))
            }
        }
    }
}

fn hour_label(start: i64) -> String {
    let iso = utc_iso(start);
    format!("{} {} UTC", &iso[5..10], &iso[11..16])
}

fn day_label(start: i64) -> String {
    utc_iso(start)[..10].to_string()
}

fn throughput(d: &Dashboard) -> Markup {
    let t = &d.throughput;
    let ranges = [
        (
            "hours",
            "24 hours",
            &t.hourly,
            "hour",
            hour_label as fn(i64) -> String,
            "in the last 24 hours, by UTC hour",
            "No run ended in the last 24 hours.",
        ),
        (
            "days",
            "14 days",
            &t.daily,
            "day",
            day_label as fn(i64) -> String,
            "in the last 14 days, by UTC day",
            "No run ended in the last 14 days.",
        ),
    ];
    html! {
        section.card.dash-card.dash-wide aria-labelledby="dash-through-h" {
            (card_head("dash-through-h", "Runs that ended", None, html! {
                div.button-group.dash-range role="group" aria-label="Time shown" {
                    @for (key, words, ..) in &ranges {
                        @let selected = *key == "hours";
                        button.btn data-variant=(if selected { "secondary" } else { "outline" }) data-size="sm" type="button"
                            data-dash-range=(key) aria-pressed=(selected.to_string()) {
                            (words)
                        }
                    }
                }
            }))
            section.dash-ranges data-range="hours" {
                @for (key, _, buckets, what, label, said, none) in &ranges {
                    @let total: i64 = buckets.iter().map(|b| b.finished).sum();
                    div.dash-range-part data-range-of=(key) {
                        @if total == 0 {
                            (quiet(listing::ICON_CLOCK, html! { (none) }))
                        } @else {
                            (bar_chart(buckets, what, *label))
                            p.dash-legend {
                                span { i.dash-dot.dash-ok {} "succeeded" }
                                span { i.dash-dot.dash-other {} "failed, interrupted or canceled" }
                                span.dash-total { (plural(total, "run", "runs")) " " (said) }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The mark of how a run ended.
fn ending(outcome: Outcome) -> (&'static str, &'static str) {
    match outcome {
        Outcome::Finished => ("ok", ICON_CHECK),
        Outcome::Failed => ("failed", ICON_X),
        Outcome::Interrupted => ("stopped", listing::ICON_PAUSE),
        Outcome::LimitHit | Outcome::StoppedByBudget => ("stopped", listing::ICON_HAND),
        Outcome::Canceled => ("canceled", listing::ICON_BAN),
    }
}

fn recent(d: &Dashboard) -> Markup {
    html! {
        section.card.dash-card aria-labelledby="dash-recent-h" {
            (card_head("dash-recent-h", "Recently ended", None, html! {
                a.btn data-variant="ghost" data-size="sm" href="/runs" { "All runs" }
            }))
            section {
                @if d.recent.is_empty() {
                    (quiet(ICON_CHECK, html! {
                        "No run has ended yet. Runs appear here when they finish or fail."
                    }))
                } @else {
                    ul.dash-ended {
                        @for run in &d.recent {
                            @let (kind, icon) = ending(run.outcome);
                            li {
                                span.dash-end data-end=(kind) title=(run.outcome.label()) {
                                    (shell::icon(icon))
                                    span.sr-only { (run.outcome.label()) }
                                }
                                p.dash-line { (issue_title(&run.project, run.issue_number, &run.issue, &run.title)) }
                                span.dash-facts {
                                    span.dash-took {
                                        @if let Some(ms) = run.duration_ms { (duration_text(ms)) } @else { "never started" }
                                    }
                                    @if let Some(cost) = run.cost_micros {
                                        span.dash-cost { (cost_text(cost)) }
                                    } @else {
                                        span.dash-cost.not-reported title="cost not reported" {
                                            "\u{2013}" span.sr-only { "cost not reported" }
                                        }
                                    }
                                    (agent_avatar(&run.agent))
                                }
                                a.dash-when href={ "/p/" (run.project) "/runs/" (run.run_id) }
                                    title={ "Run " (run.run_id) } {
                                    (when_tag(run.finished))
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Working time, runs and tokens of a week, in a line. Tokens the agents did
/// not report are "not reported", never 0.
fn week_words(totals: &UsageTotals) -> Markup {
    html! {
        @if totals.runs == 0 {
            "no runs"
        } @else {
            (duration_text(totals.duration_ms)) " working, " (plural(totals.runs, "run", "runs"))
            @if totals.runs_with_tokens == 0 {
                ", tokens not reported"
            } @else {
                ", " (short_count(totals.input_tokens)) " in / " (short_count(totals.output_tokens)) " out tokens"
            }
        }
    }
}

fn agents(d: &Dashboard) -> Markup {
    let most_time = d
        .agents
        .iter()
        .map(|a| a.today.duration_ms)
        .max()
        .unwrap_or(0);
    let most_tokens = d
        .agents
        .iter()
        .map(|a| a.today.input_tokens + a.today.output_tokens)
        .max()
        .unwrap_or(0);
    html! {
        section.card.dash-card aria-labelledby="dash-agents-h" {
            (card_head("dash-agents-h", "Teams today", None, html! {}))
            section {
                @if d.agents.is_empty() {
                    (quiet(listing::ICON_BOT, html! { "No agent has finished a run in the last 7 days." }))
                } @else {
                    ul.dash-agents {
                        @for agent in &d.agents {
                            @let today = &agent.today;
                            @let working = d.active.iter().any(|r| r.agent_id == agent.agent_id);
                            li {
                                header {
                                    span.avatar.avatar-agent aria-hidden="true" { (shell::icon(listing::ICON_BOT)) }
                                    a href={ "/agents/" (agent.agent_id) } { (agent.agent) }
                                    @if working { span.badge data-variant="primary" { "working" } }
                                    @if agent.week.limit_hits > 0 {
                                        span.badge data-variant="destructive" {
                                            "usage limit hit " (agent.week.limit_hits) "\u{d7} this week"
                                        }
                                    }
                                }
                                @if today.runs == 0 {
                                    p.dash-sub { "No runs today." }
                                } @else {
                                    div.dash-gauge {
                                        span { (duration_text(today.duration_ms)) " working" }
                                        (meter(&[(today.duration_ms, "dash-time")], most_time, "Working time today"))
                                        span {
                                            (plural(today.runs, "run", "runs")) " \u{b7} "
                                            @if today.runs_with_cost == 0 {
                                                "cost not reported"
                                            } @else {
                                                (cost_text(today.cost_micros))
                                            }
                                        }
                                    }
                                    div.dash-gauge {
                                        span { "Tokens in / out" }
                                        @if today.runs_with_tokens == 0 {
                                            (meter(&[], 1, "Tokens not reported"))
                                            span { "not reported" }
                                        } @else {
                                            (meter(&[(today.input_tokens, "dash-in"), (today.output_tokens, "dash-out")],
                                                most_tokens, "Tokens in and out today"))
                                            span { (short_count(today.input_tokens)) " / " (short_count(today.output_tokens)) }
                                        }
                                    }
                                }
                                p.dash-sub {
                                    "Last 7 days: " (week_words(&agent.week))
                                    @if let Some(at) = agent.last_limit_hit {
                                        ". Usage limit last hit " (when_tag(at))
                                        @if let Some(reset) = agent.expected_reset {
                                            ", expected to reset "
                                            time datetime=(utc_iso(reset)) { (utc_text(reset)) }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
