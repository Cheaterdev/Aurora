//! Markup of the live dashboard (`/dashboard`): four figures over all
//! projects, what each project needs from the reader, and a chart of the runs
//! that ended. What happens inside a project is on its board. Bars are SVG with sizes in attributes, so the page needs no inline style.

use std::collections::HashSet;

use aurora_store::dashboard::{Bucket, Dashboard};
use aurora_store::inbox::{Item, Kind, SubjectKind};
use aurora_store::plans::{OpenCycle, Plan, PlanChat};
use aurora_store::projects::{Project, StateType};
use maud::{Markup, html};

use super::data::DashboardData;
use super::ideas_view::{self, Act, ICON_ASK, sentence};
use super::inbox::kind_parts;
use super::listing;
use super::plans_view;
use super::runs_view::ICON_CHECK;
use super::shell;
use super::time::{utc_iso, when_tag};
use super::view::{Frame, cost_text, layout, project_hue, state_icon};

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
                    span #dash-summary { (summary_words(data)) }
                }), html! {
                    a.btn data-variant="outline" href="/dashboards" {
                        (shell::icon(ICON_DASHBOARDS)) "Dashboards"
                    }
                    a.btn data-variant="outline" href="/runs" {
                        (shell::icon(listing::ICON_PLAY)) "All runs"
                    }
                    (plans_view::new_idea_button())
                }))
                (dashboard_fragment(data))
                (plans_view::new_idea_dialog(&data.projects))
            }
        },
    )
}

fn summary_words(data: &DashboardData) -> String {
    let projects = listing::count(data.projects.len(), "project", "projects");
    format!("Live \u{b7} {projects}")
}

/// Everything that changes: the page script replaces this element when a run
/// or a card changes.
pub fn dashboard_fragment(data: &DashboardData) -> Markup {
    let d = &data.dashboard;
    let mut projects: Vec<OfProject<'_>> = data
        .projects
        .iter()
        .map(|project| OfProject::of(data, project))
        .collect();
    projects.sort_by_key(|project| project.needs.is_empty());
    html! {
        div #dashboard.dashboard data-now=(d.now) data-summary=(summary_words(data)) {
            (figures(d, &projects))
            section.ideas.surface-card aria-labelledby="needs-h" {
                header {
                    h2 #needs-h { "Projects" }
                    span.badge data-variant="secondary" { (projects.len()) }
                }
                @if projects.is_empty() {
                    div.need-project {
                        (quiet(listing::ICON_FOLDERS, html! {
                            "There is no project yet. " a href="/" { "Create one" } "."
                        }))
                    }
                }
                @for project in &projects { (project_line(project)) }
            }
            (throughput(d))
        }
    }
}

/// Needs shown of a project before the rest is left to a link.
const NEEDS: usize = 3;

/// One thing a project waits for the reader with.
struct Need {
    icon: &'static str,
    words: String,
    title: String,
    label: String,
    since: Option<i64>,
    button: &'static str,
    href: String,
}

struct OfProject<'a> {
    project: &'a Project,
    /// The plans come first; the inbox does not list them.
    needs: Vec<Need>,
    /// How many of them are plans.
    plans: usize,
    ideas: usize,
    busy: usize,
    cycle: Option<&'a OpenCycle>,
}

impl<'a> OfProject<'a> {
    fn of(data: &'a DashboardData, project: &'a Project) -> Self {
        let own = |card: &&Plan| card.project == project.key;
        let ideas = data.plans.ideas.iter().map(|i| (&i.card, i.chat.as_ref()));
        let open: Vec<(&Plan, Option<&PlanChat>)> = ideas
            .chain(data.plans.plans.iter().map(|plan| (plan, None)))
            .filter(|(card, _)| own(card))
            .collect();
        let mut needs: Vec<Need> = open
            .iter()
            .filter_map(|(card, chat)| plan_need(card, *chat))
            .collect();
        let plans = needs.len();
        let items = data.needs.iter().filter(|item| item.project == project.key);
        needs.extend(items.map(item_need));
        let busy: HashSet<i64> = data
            .dashboard
            .active
            .iter()
            .filter(|run| run.project == project.key)
            .map(|run| run.issue_number)
            .collect();
        OfProject {
            project,
            needs,
            plans,
            ideas: open.len(),
            busy: busy.len(),
            cycle: data.plans.cycles.iter().find(|c| c.project == project.key),
        }
    }
}

fn plan_need(card: &Plan, chat: Option<&PlanChat>) -> Option<Need> {
    let (words, act) = ideas_view::plan_waits(card, chat)?;
    let Act::Open {
        words: button,
        number,
        part,
        ..
    } = act
    else {
        return None;
    };
    Some(Need {
        icon: listing::ICON_DOC,
        words,
        title: card.title.clone(),
        label: format!("{}-{}", card.project, card.number),
        since: chat.and_then(|chat| chat.said),
        button,
        href: format!("/p/{}#card-{number}/{part}", card.project),
    })
}

fn item_need(item: &Item) -> Need {
    let asks = matches!(item.kind, Kind::CoordinatorQuestion | Kind::NeedsPerson);
    let button = match item.kind {
        Kind::CoordinatorQuestion | Kind::NeedsPerson => "Answer",
        Kind::RunFailed | Kind::CheckFailed | Kind::ValidationFailed => "See what failed",
        Kind::Confirmation
        | Kind::CoordinatorProposal
        | Kind::ReviewRequest
        | Kind::OutsidePaths
        | Kind::LinkConfirmation
        | Kind::IdeaBreakdown => "Review",
        Kind::WorkflowLimit | Kind::Held | Kind::IdeaQuestions => "Open",
    };
    Need {
        icon: if asks {
            ICON_ASK
        } else {
            kind_parts(item.kind).1
        },
        words: sentence(&item.reason),
        title: item.title.clone(),
        label: item.label.clone(),
        since: Some(item.since),
        button,
        href: match item.subject {
            SubjectKind::Card => format!("/p/{}#card-{}/task", item.project, item.number),
            SubjectKind::Idea => item.link.clone(),
        },
    }
}

fn need_words(n: usize) -> String {
    format!("{n} {} you", if n == 1 { "needs" } else { "need" })
}

fn project_line(of: &OfProject<'_>) -> Markup {
    let key = &of.project.key;
    let rest = of.needs.len().saturating_sub(NEEDS);
    html! {
        div.need-project data-project=(key) {
            div.need-head {
                span.project-tile data-hue=(project_hue(key)) aria-hidden="true" { (key) }
                div {
                    h3 { a href={ "/p/" (key) } { (of.project.name) } }
                    p.meta {
                        (listing::count(of.ideas, "open idea", "open ideas")) " \u{b7} "
                        @if of.busy == 0 { "nothing at work" }
                        @else { (listing::count(of.busy, "task", "tasks")) " at work" }
                    }
                }
                div.idea-bar {
                    @if let Some(cycle) = of.cycle {
                        (ideas_view::meter(cycle.done, cycle.running, cycle.waits, cycle.total))
                        p.meta {
                            a href={ "/p/" (key) "/cycles/" (cycle.id) } { (cycle.name) }
                            " \u{b7} " (cycle.done) " of "
                            (listing::count(cycle.total, "card", "cards")) " done"
                        }
                    } @else {
                        p.meta { "No cycle is open" }
                    }
                }
                @if of.needs.is_empty() {
                    span.meta.need-calm { (state_icon(StateType::Completed)) "Needs nothing" }
                } @else {
                    span.badge data-variant="secondary" { (need_words(of.needs.len())) }
                }
            }
            @if !of.needs.is_empty() {
                ul.need-list {
                    @for need in of.needs.iter().take(NEEDS) {
                        li {
                            (shell::icon(need.icon))
                            div {
                                p { (need.words) }
                                p.meta {
                                    (need.title) " \u{b7} " (need.label)
                                    @if let Some(at) = need.since { " \u{b7} " (when_tag(at)) }
                                }
                            }
                            a.btn data-variant="outline" data-size="sm" href=(need.href) {
                                (need.button) span.sr-only { ": " (need.title) }
                            }
                        }
                    }
                    @if rest > 0 {
                        li {
                            span {}
                            @if of.plans > NEEDS {
                                a.meta href={ "/p/" (key) } { (rest) " more on the board" }
                            } @else {
                                a.meta href={ "/inbox?project=" (key) } { (rest) " more in the inbox" }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn figures(d: &Dashboard, projects: &[OfProject<'_>]) -> Markup {
    let today = &d.cost_today.total;
    let succeeded = d.throughput.daily.last().map_or(0, |b| b.succeeded);
    let did_not = (today.runs - succeeded).max(0);
    let teams: HashSet<i64> = d.active.iter().map(|run| run.agent_id).collect();
    let needs: usize = projects.iter().map(|p| p.needs.len()).sum();
    let asking = projects.iter().filter(|p| !p.needs.is_empty()).count();
    let (week_runs, week_cost) = d.agents.iter().fold((0, 0), |(runs, cost), agent| {
        (
            runs + agent.week.runs_with_cost,
            cost + agent.week.cost_micros,
        )
    });
    html! {
        ul.dash-figures aria-label="Summary" {
            li.card.dash-figure {
                div.dash-figure-top { span { "Needs you" } (mark(2, ICON_ASK)) }
                strong { (needs) }
                p.dash-sub {
                    @if needs == 0 { "nothing waits for you" }
                    @else { "in " (asking) " of " (listing::count(projects.len(), "project", "projects")) }
                }
            }
            li.card.dash-figure {
                div.dash-figure-top { span { "Working now" } (mark(0, listing::ICON_PLAY)) }
                strong { (d.active.len()) }
                p.dash-sub {
                    @if teams.is_empty() { "no team busy" }
                    @else { (listing::count(teams.len(), "team busy", "teams busy")) }
                    @if d.queued_total > 0 {
                        " \u{b7} "
                        a href="/runs?status=queued" {
                            (plural(d.queued_total, "run waits", "runs wait")) " for a slot"
                        }
                    }
                }
            }
            li.card.dash-figure {
                div.dash-figure-top { span { "Ended today" } (mark(1, ICON_CHECK)) }
                strong { (today.runs) }
                @if today.runs == 0 {
                    p.dash-sub { "No run has ended today." }
                } @else {
                    (meter(&[(succeeded, "dash-ok"), (did_not, "dash-other")], today.runs,
                        &format!("{succeeded} succeeded, {did_not} did not")))
                    p.dash-sub { (succeeded) " succeeded \u{b7} " (did_not) " did not" }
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
                    @if today.runs_with_cost > 0 && today.runs_with_cost < today.runs {
                        (today.runs_with_cost) " of " (plural(today.runs, "run", "runs"))
                        " reported a cost \u{b7} "
                    }
                    @if week_runs > 0 { (cost_text(week_cost)) " in the last 7 days" }
                    @else if today.runs > 0 { "no run reported a cost" }
                    @else { "nothing to add up yet" }
                }
            }
        }
    }
}

pub(super) fn plural(n: i64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The coloured square of a figure or a quiet message, in a project-tile hue.
pub(super) fn mark(hue: usize, icon: &str) -> Markup {
    html! { span.dash-mark data-hue=(hue) aria-hidden="true" { (shell::icon(icon)) } }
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
