//! What the agent teams used: today's working time, cost and tokens of each,
//! the last seven days, and when a usage limit was hit.

use aurora_store::dashboard::Dashboard;
use aurora_store::runs::UsageTotals;
use maud::{Markup, html};

use super::dashboard_view::{card_head, meter, plural, quiet};
use super::runs_view::short_count;
use super::time::{utc_iso, utc_text, when_tag};
use super::view::{cost_text, duration_text};
use super::{listing, shell};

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

pub(super) fn card(d: &Dashboard) -> Markup {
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
        section.card.dash-card #team-usage aria-labelledby="dash-agents-h" {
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
