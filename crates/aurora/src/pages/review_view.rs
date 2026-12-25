//! The review panel of the Changes tab: which revision the review is for,
//! its state, the reviewers and the decisions, and the buttons to decide,
//! each drawn only for someone the store's rules let use it. A plain form
//! post, so it works without script.

use aurora_store::changes::Change;
use aurora_store::reviews::{ActorKind, Review, ReviewState, Verdict};
use maud::{Markup, html};

use super::contexts::fresh_request_id;
use super::data::ChangesData;
use super::forms;
use super::time::when_tag;

fn short(revision: &str) -> &str {
    revision.get(..10).unwrap_or(revision)
}

fn ordinal(change: &Change, revision_id: i64) -> usize {
    change
        .revisions
        .iter()
        .position(|r| r.id == revision_id)
        .map_or(0, |at| at + 1)
}

fn state_badge(state: ReviewState) -> Markup {
    let (word, variant) = match state {
        ReviewState::Open => ("open", "secondary"),
        ReviewState::Approved => ("approved", "default"),
        ReviewState::ChangesRequested => ("changes requested", "outline"),
        ReviewState::Rejected => ("rejected", "destructive"),
    };
    html! { span.badge data-variant=(variant) data-state=(state.as_str()) { (word) } }
}

fn verdict_words(verdict: Verdict) -> &'static str {
    match verdict {
        Verdict::Approve => "approved",
        Verdict::RequestChanges => "asked for changes",
        Verdict::Reject => "rejected",
    }
}

fn agent_badge(kind: ActorKind) -> Markup {
    html! {
        @if kind == ActorKind::Agent {
            " " span.badge data-variant="outline" { "agent" }
        }
    }
}

fn reviewers(review: &Review) -> Markup {
    html! {
        h3 { "Reviewers" }
        @if review.reviewers.is_empty() {
            p.meta { "Nobody has been asked to review yet." }
        } @else {
            ul.review-people {
                @for reviewer in &review.reviewers {
                    @let newest = review.decisions.iter().rev().find(|d| d.actor_id == reviewer.user_id);
                    li {
                        strong { (reviewer.name) }
                        (agent_badge(reviewer.kind))
                        " "
                        span.meta {
                            @match newest {
                                Some(d) => { (verdict_words(d.decision)) }
                                None => { "no decision yet" }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn decisions(review: &Review) -> Markup {
    html! {
        h3 { "Decisions" }
        @if review.decisions.is_empty() {
            p.meta { "None yet." }
        } @else {
            ol.review-decisions {
                @for d in &review.decisions {
                    li data-decision=(d.decision.as_str()) {
                        p {
                            strong { (d.actor_name) }
                            (agent_badge(d.actor_kind))
                            " " (verdict_words(d.decision)) " "
                            (when_tag(d.created))
                        }
                        @if let Some(note) = &d.note {
                            p.review-note { (note) }
                        }
                    }
                }
            }
            @if review.agent_approvals > 0 && review.person_approvals == 0 {
                p.hint {
                    "An agent's approval is recorded but does not approve the change; a person has to."
                }
            }
        }
    }
}

fn decide_form(data: &ChangesData, change: &Change) -> Markup {
    let key = data.project.key.as_str();
    let number = data.issue.number;
    let Some(newest) = change.revisions.last() else {
        return html! {};
    };
    let may = |verdict: Verdict| data.may_decide.contains(&verdict);
    html! {
        form.review-decide method="post" action={ "/p/" (key) "/" (number) "/changes/decide" } {
            input type="hidden" name="request_id" value=(fresh_request_id());
            input type="hidden" name="revision" value=(newest.revision);
            div.field {
                label for="review-note" { "Note (optional)" }
                textarea.textarea #review-note name="note" rows="3"
                    maxlength=(aurora_store::reviews::MAX_NOTE_CHARS) {}
            }
            p.hint {
                "Your decision is for revision " (ordinal(change, newest.id))
                " (" code { (short(&newest.revision)) } ")."
            }
            div.review-actions {
                @if may(Verdict::Approve) {
                    button.btn type="submit" name="decision" value="approve" { "Approve" }
                }
                @if may(Verdict::RequestChanges) {
                    button.btn data-variant="outline" type="submit" name="decision" value="request_changes" {
                        "Request changes"
                    }
                }
                @if may(Verdict::Reject) {
                    button.btn data-variant="destructive" type="submit" name="decision" value="reject" {
                        "Reject"
                    }
                }
            }
        }
    }
}

/// After a request for changes: a press that starts the agent that made the
/// revision. Nothing starts without it.
fn rework_form(data: &ChangesData, change: &Change) -> Markup {
    let (Some(offer), Some(newest)) = (&data.rework, change.revisions.last()) else {
        return html! {};
    };
    let key = data.project.key.as_str();
    let number = data.issue.number;
    html! {
        form.review-rework method="post" action={ "/p/" (key) "/" (number) "/changes/rework" } {
            input type="hidden" name="request_id" value=(fresh_request_id());
            input type="hidden" name="revision" value=(newest.revision);
            p.hint {
                "Changes were asked for. The run's first message carries the decision, "
                "its note and the open comment threads."
            }
            button.btn type="submit" { "Start " (offer.agent) " on the review notes" }
        }
    }
}

/// Why the reader sees no buttons.
fn no_buttons(change: &Change, current: Option<&Review>) -> &'static str {
    if !change.state.is_active() {
        "This change is no longer worked on, so it takes no more decisions."
    } else if current.is_some_and(|r| r.state == ReviewState::Rejected) {
        "This revision was rejected. A new revision starts a new review."
    } else {
        "Only a requested reviewer or the owner can approve or request changes, \
         and only the owner or a member with write access can reject. \
         Nobody approves a revision their own run made, and only the owner one \
         from a run they started."
    }
}

/// Who decided on or was asked to review the latest earlier revision that
/// has decisions, and has not decided on the newest one yet.
fn review_again<'a>(earlier: Option<&'a Review>, current: Option<&Review>) -> Vec<&'a str> {
    let Some(old) = earlier else {
        return Vec::new();
    };
    let decided_now =
        |id: i64| current.is_some_and(|r| r.decisions.iter().any(|d| d.actor_id == id));
    let mut seen = Vec::new();
    let mut names = Vec::new();
    let people = old
        .decisions
        .iter()
        .map(|d| (d.actor_id, d.actor_name.as_str()))
        .chain(old.reviewers.iter().map(|r| (r.user_id, r.name.as_str())));
    for (id, name) in people {
        if !seen.contains(&id) && !decided_now(id) {
            seen.push(id);
            names.push(name);
        }
    }
    names
}

/// The review of the newest revision, or a plain note that it has none.
pub fn review_part(data: &ChangesData, change: &Change) -> Markup {
    let Some(newest) = change.revisions.last() else {
        return html! {};
    };
    let n = ordinal(change, newest.id);
    let current = data.reviews.iter().find(|r| r.revision_id == newest.id);
    let earlier = data
        .reviews
        .iter()
        .rev()
        .find(|r| r.revision_id != newest.id && !r.decisions.is_empty());
    let undecided = current.is_none_or(|r| r.decisions.is_empty());
    html! {
        section.review-panel aria-labelledby="change-review" {
            h2 #change-review { "Review" }
            div.review-grid {
                div.review-state {
                    p {
                        "Review of revision " (n) " "
                        code title=(newest.revision) { (short(&newest.revision)) } " "
                        @match current {
                            Some(review) => { (state_badge(review.state)) }
                            None => { span.badge data-variant="secondary" { "not opened" } }
                        }
                    }
                    @if undecided {
                        p.review-pending {
                            "Revision " (n) " has no decision yet."
                            @if let Some(old) = earlier {
                                " The decisions on revision " (ordinal(change, old.revision_id))
                                " (" (state_badge(old.state)) ") do not carry over to it."
                            }
                        }
                        @let again = review_again(earlier, current);
                        @if !again.is_empty() {
                            p.review-again {
                                "To review again: " (again.join(", ")) "."
                            }
                        }
                    }
                    p.review-open-threads {
                        a href="#change-comments" {
                            (super::review_threads::open_threads(data)) " open comment thread(s)"
                        }
                    }
                    @if let Some(review) = current {
                        (reviewers(review))
                        (decisions(review))
                    }
                }
                div.review-act {
                    (forms::flash(None, data.review_notice.as_deref()))
                    (rework_form(data, change))
                    @if let Some(why) = &data.no_approval {
                        p.hint.review-no-approval { (why) }
                    }
                    @if !data.may_decide.is_empty() {
                        (decide_form(data, change))
                    } @else if data.no_approval.is_none() {
                        p.hint { (no_buttons(change, current)) }
                    }
                }
            }
        }
    }
}
