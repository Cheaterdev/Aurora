//! The firing log of the rules, as the Workflows page shows it. Every value is
//! escaped by maud.

use aurora_store::automations::Firing;
use maud::{Markup, html};

use super::time::{ago, utc_iso, utc_text};

fn outcome_chip(outcome: &str) -> Markup {
    let variant = match outcome {
        "fired" => "secondary",
        _ => "destructive",
    };
    html! { span.badge data-variant=(variant) data-outcome=(outcome) { (outcome) } }
}

fn when(now: i64, time: i64) -> Markup {
    html! {
        time datetime=(utc_iso(time)) title=(utc_text(time)) { (ago(now, time)) }
    }
}

/// The firing log as a table, with a link to the older entries if `older`.
pub(super) fn firing_table(now: i64, firings: &[Firing], older: Option<String>) -> Markup {
    html! {
        div.table-container {
            table.table {
                caption.sr-only { "What the rules did, newest first" }
                thead {
                    tr {
                        th scope="col" { "When" }
                        th scope="col" { "Rule" }
                        th scope="col" { "Outcome" }
                        th scope="col" { "Reason" }
                        th scope="col" { "Triggered by" }
                        th scope="col" { "Chain depth" }
                    }
                }
                tbody {
                    @for firing in firings {
                        (firing_row(now, firing))
                    }
                }
            }
        }
        @if let Some(href) = older {
            p.older {
                a.btn data-variant="outline" data-size="sm" href=(href) { "Older firings" }
            }
        }
    }
}

fn firing_row(now: i64, firing: &Firing) -> Markup {
    html! {
        tr data-firing-id=(firing.id) data-outcome=(firing.outcome) {
            td { (when(now, firing.time)) }
            th scope="row" { (firing.rule_name) }
            td { (outcome_chip(&firing.outcome)) }
            td { (firing.reason) }
            td { "event " (firing.event_id) }
            td { (firing.depth) }
        }
    }
}
