//! "Why this is blocked" on the card page and the run page: every block the
//! execution gates hold now, each with its plain reason, the part of Aurora
//! that owns the rule, whether it clears by itself and who may lift it.
//! Server-rendered; it needs no script.

use aurora_store::gates::{Lasting, Lift, Owner};
use aurora_store::why_blocked::{About, ActiveBlock};
use maud::{Markup, html};

use super::listing;
use super::shell;

fn owner_text(owner: Owner) -> &'static str {
    match owner {
        Owner::Runner => "the run queue",
        Owner::Areas => "areas",
        Owner::Workflow => "the workflow",
        Owner::Intake => "intake readiness",
        Owner::Completion => "the completion policy",
        Owner::Agent => "the agent's settings",
        Owner::VersionControl => "version control",
        Owner::Review => "review",
        Owner::Validation => "validation",
        Owner::Cycles => "cycles",
        Owner::Coordinator => "the coordinator",
    }
}

fn lasting_text(lasting: Lasting) -> &'static str {
    match lasting {
        Lasting::Temporary => "clears by itself",
        Lasting::Permanent => "stays until someone acts",
    }
}

fn lift_text(lift: &Lift) -> String {
    match lift {
        Lift::Nobody => "nobody can lift it; the cause must change".to_string(),
        Lift::Person => "a person can lift it".to_string(),
        Lift::PersonOrAgentWith(right) => {
            format!("a person, or an agent with the {right} right, can lift it")
        }
    }
}

/// What the block stops, in words; the run is a link.
fn about(block: &ActiveBlock, key: &str) -> Markup {
    match &block.about {
        About::Run { run_id, agent } => html! {
            "Starting "
            a href={ "/p/" (key) "/runs/" (run_id) } { "run " (run_id) }
            " of " (agent)
        },
        About::Firing { workflow, link, .. } => html! {
            "Workflow " (workflow) ", link " (link)
        },
        About::Move { column, agent, .. } => html! {
            (agent) " moving it to " (column)
        },
        About::Integration { target, .. } => html! {
            "Integrating its change into " (target)
        },
    }
}

/// The list, or nothing when no gate holds anything.
pub(super) fn section(blocks: &[ActiveBlock], key: &str) -> Markup {
    html! {
        @if !blocks.is_empty() {
            div.alert #why-blocked role="status" aria-labelledby="why-blocked-heading" {
                (shell::icon(listing::ICON_HAND))
                h2 #why-blocked-heading { "Why this is blocked" }
                section {
                    ul.why-blocked {
                        @for block in blocks {
                            li data-gate=(block.gate) {
                                p {
                                    strong { (about(block, key)) ": " }
                                    (block.block.reason)
                                }
                                p.meta {
                                    "Owned by " (owner_text(block.block.owner))
                                    " · " (lasting_text(block.block.lasting))
                                    " · " (lift_text(&block.block.lift))
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
