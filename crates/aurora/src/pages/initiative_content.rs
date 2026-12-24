//! The parts of an initiative's page for its sketch, requirements and links.

use aurora_store::ideas::{LinkKind, RequirementKind, RequirementStatus};
use aurora_store::initiatives::InitiativeStatus;
use maud::{Markup, html};

use crate::pages::data::InitiativeData;

/// The notice of a sketch, with the approval for those who may give it.
pub(super) fn sketch_notice(data: &InitiativeData) -> Markup {
    let initiative = &data.detail.view.initiative;
    let edited = initiative
        .approved_version
        .is_some_and(|approved| approved != initiative.version);
    let sketch = initiative.status == InitiativeStatus::Proposed;
    html! {
        @if sketch || edited {
            div.surface-card #initiative-sketch {
                p {
                    @if sketch {
                        "Sketch, version " (initiative.version) ". Not approved yet."
                    } @else {
                        "Edited since it was approved: version " (initiative.version)
                        ", approved " (initiative.approved_version.unwrap_or_default()) "."
                    }
                }
                @if initiative.status != InitiativeStatus::Canceled {
                    @if data.may_approve {
                        button.btn data-variant="primary" type="button" data-action="approve-initiative"
                            data-version=(initiative.version) { "Approve" }
                    } @else {
                        p.hint { "Only the owner or an approver of this project can approve it." }
                    }
                }
            }
        }
    }
}

fn kind_name(kind: RequirementKind) -> &'static str {
    match kind {
        RequirementKind::Must => "Must",
        RequirementKind::Should => "Should",
        RequirementKind::Question => "Question",
    }
}

fn move_button(id: i64, text: &str, direction: &str, label: &str) -> Markup {
    html! {
        button.btn data-variant="outline" type="button"
            data-action="move-initiative-requirement" data-id=(id) data-direction=(direction) {
            (label)
            span.sr-only { " " (text) }
        }
    }
}

pub(super) fn requirements_section(data: &InitiativeData) -> Markup {
    html! {
        section.surface-card #requirements aria-labelledby="requirements-heading" {
            details {
            summary { h2 #requirements-heading { "Requirements and open questions (" (data.detail.requirements.len()) ")" } }
            @if !data.detail.requirements.is_empty() {
                ul.links-list {
                    @for (index, item) in data.detail.requirements.iter().enumerate() {
                        li {
                            span.badge data-variant="secondary" { (kind_name(item.kind)) }
                            " " (item.text) " "
                            span.meta { (item.status.as_str()) }
                            " "
                            @if item.kind == RequirementKind::Question {
                                @let next = if item.status == RequirementStatus::Open {
                                    RequirementStatus::Answered
                                } else {
                                    RequirementStatus::Open
                                };
                                button.btn data-variant="outline" type="button"
                                    data-action="mark-initiative-requirement"
                                    data-id=(item.id) data-status=(next.as_str()) {
                                    @if next == RequirementStatus::Open { "Reopen" } @else { "Mark answered" }
                                    span.sr-only { " " (item.text) }
                                }
                                " "
                            }
                            @if index > 0 {
                                (move_button(item.id, &item.text, "up", "Move up"))
                                " "
                            }
                            @if index + 1 < data.detail.requirements.len() {
                                (move_button(item.id, &item.text, "down", "Move down"))
                                " "
                            }
                            button.btn.danger data-variant="outline" type="button"
                                data-action="remove-initiative-requirement" data-id=(item.id) {
                                "Remove"
                                span.sr-only { " " (item.text) }
                            }
                        }
                    }
                }
            }
            form data-form="initiative-requirement" {
                div.field {
                    label.label for="requirement-text" { "New requirement" }
                    textarea.textarea #requirement-text name="text" rows="2" required {}
                }
                div.row {
                    select.select name="kind" aria-label="Kind" {
                        @for kind in [RequirementKind::Must, RequirementKind::Should, RequirementKind::Question] {
                            option value=(kind.as_str()) { (kind_name(kind)) }
                        }
                    }
                    button.btn data-variant="outline" type="submit" { "Add" }
                }
                p.field-msg role="alert" {}
            }
            }
        }
    }
}

fn link_phrase(kind: LinkKind, outward: bool) -> &'static str {
    match (kind, outward) {
        (LinkKind::DependsOn, true) => "Depends on",
        (LinkKind::DependsOn, false) => "Needed by",
        (LinkKind::PartOf, true) => "Part of",
        (LinkKind::PartOf, false) => "Contains",
        (LinkKind::Refines, true) => "Refines",
        (LinkKind::Refines, false) => "Refined by",
        (LinkKind::ConflictsWith, _) => "Conflicts with",
    }
}

pub(super) fn links_section(data: &InitiativeData) -> Markup {
    let own = data.detail.view.initiative.id;
    let key = data.project.key.as_str();
    let name = |id: i64| {
        data.others
            .iter()
            .find(|other| other.id == id)
            .map_or("initiative", |other| other.name.as_str())
    };
    html! {
        section.surface-card aria-labelledby="initiative-links-heading" {
            h2 #initiative-links-heading { "Linked initiatives" }
            @if !data.detail.links.is_empty() {
                ul.links-list {
                    @for link in &data.detail.links {
                        @let other = if link.from == own { link.to } else { link.from };
                        li {
                            (link_phrase(link.kind, link.from == own)) " "
                            a href={ "/p/" (key) "/initiatives/" (other) } { (name(other)) }
                            " "
                            button.btn.danger data-variant="outline" type="button"
                                data-action="remove-initiative-link" data-id=(link.id) {
                                "Unlink"
                                span.sr-only { " " (name(other)) }
                            }
                        }
                    }
                }
            }
            @if data.others.len() > 1 {
                form data-form="initiative-link" {
                    div.row {
                        select.select name="kind" aria-label="Link kind" {
                            @for kind in [LinkKind::DependsOn, LinkKind::PartOf, LinkKind::ConflictsWith, LinkKind::Refines] {
                                option value=(kind.as_str()) { (link_phrase(kind, true)) }
                            }
                        }
                        select.select name="to" aria-label="Initiative" {
                            @for other in data.others.iter().filter(|other| other.id != own) {
                                option value=(other.id) { (other.name) }
                            }
                        }
                        button.btn data-variant="outline" type="submit" { "Link" }
                    }
                    p.field-msg role="alert" {}
                }
            }
        }
    }
}
