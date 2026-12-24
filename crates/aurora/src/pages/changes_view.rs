//! A task's Changes tab: the revisions of its change, the pair to compare
//! (a plain form, so it works without script), the file summary and the diff,
//! one collapsible block per file. Every piece of file text goes through
//! maud's escaping.

use aurora_store::changes::{Change, Revision};
use aurora_store::integration::{Attempt, AttemptState};
use aurora_store::review_gate::Standing;
use maud::{Markup, html};

use super::contexts::fresh_request_id;
use super::data::ChangesData;
use super::diff_view::{Layout, LineNotes, diff_files};
use super::forms;
use super::project_settings_view::head_text;
use super::review_threads::{self, Notes};
use super::review_view::review_part;
use super::runs_view::diffstat;
use super::time::when_tag;
use super::view::{Frame, layout};
use super::{listing, shell};
use crate::gitwork::diff::{BASE, ChangeDiff, DiffError};

/// The tabs of a task: its page and its Changes tab, one address each.
pub(super) fn issue_tabs(key: &str, number: i64, current: &str, artifacts: i64) -> Markup {
    html! {
        nav.issue-tabs aria-label="Task sections" {
            a href={ "/p/" (key) "/" (number) } aria-current=[(current == "task").then_some("page")] {
                "Task"
            }
            a href={ "/p/" (key) "/" (number) "/changes" }
                aria-current=[(current == "changes").then_some("page")] {
                "Changes"
            }
            a href={ "/p/" (key) "/" (number) "/artifacts" }
                aria-current=[(current == "artifacts").then_some("page")] {
                "Artifacts"
                span.tab-count { " (" (artifacts) ")" }
            }
        }
    }
}

/// The first characters of a revision id, enough to tell revisions apart.
fn short(revision: &str) -> &str {
    revision.get(..10).unwrap_or(revision)
}

fn ordinal(change: &Change, revision: &str) -> Option<usize> {
    change
        .revisions
        .iter()
        .position(|r| r.revision == revision)
        .map(|at| at + 1)
}

fn revision_row(key: &str, n: usize, revision: &Revision, shown: bool) -> Markup {
    html! {
        li.change-revision aria-current=[shown.then_some("true")] {
            span.change-revision-name { "Revision " (n) }
            " "
            code title=(revision.revision) { (short(&revision.revision)) }
            @if let Some(subject) = &revision.subject {
                " " span.change-subject { (subject) }
            }
            span.meta {
                a href={ "/p/" (key) "/runs/" (revision.run_id) } { "run " (revision.run_id) }
                ", " (revision.files_changed) " file(s), "
                (when_tag(revision.created))
                @if revision.remote { " " span.badge data-variant="outline" { "on a worker" } }
            }
        }
    }
}

fn pair_form(change: &Change, from: &str, to: &str) -> Markup {
    html! {
        form.change-pair method="get" {
            div.field {
                label for="change-from" { "From" }
                select.select #change-from name="from" {
                    option value=(BASE) selected[from == BASE] { "Base of the run" }
                    @for (at, revision) in change.revisions.iter().enumerate() {
                        option value=(revision.revision) selected[from == revision.revision] {
                            "Revision " (at + 1) " (" (short(&revision.revision)) ")"
                        }
                    }
                }
            }
            div.field {
                label for="change-to" { "To" }
                select.select #change-to name="to" {
                    @for (at, revision) in change.revisions.iter().enumerate() {
                        option value=(revision.revision) selected[to == revision.revision] {
                            "Revision " (at + 1) " (" (short(&revision.revision)) ")"
                        }
                    }
                }
            }
            button.btn data-variant="outline" type="submit" { "Show" }
        }
    }
}

/// Links to the same pair in each layout; following one also remembers the
/// choice in this browser. Plain links, so they work without script.
fn layout_toggle(data: &ChangesData, diff: &ChangeDiff) -> Markup {
    let from = if diff.from_label == BASE {
        BASE
    } else {
        diff.from.as_str()
    };
    html! {
        nav.diff-layout-toggle aria-label="Diff layout" {
            span.meta { "Layout:" }
            @for (layout, label) in [(Layout::Unified, "Unified"), (Layout::Split, "Side by side")] {
                a.btn data-variant="ghost" data-size="sm"
                    href={
                        "/p/" (data.project.key) "/" (data.issue.number)
                        "/changes?from=" (from) "&to=" (diff.to)
                        "&layout=" (layout.as_str()) "#change-diff"
                    }
                    aria-current=[(data.layout == layout).then_some("true")] {
                    (label)
                }
            }
        }
    }
}

fn diff_part(data: &ChangesData, change: &Change, diff: &Result<ChangeDiff, DiffError>) -> Markup {
    match diff {
        Err(why) => html! {
            div.alert role="note" {
                h3 { "The diff cannot be shown" }
                section { p { (why.message()) } }
            }
        },
        Ok(diff) => {
            let from = if diff.from_label == BASE {
                "the base of the run".to_string()
            } else {
                format!("revision {}", ordinal(change, &diff.from).unwrap_or(0))
            };
            let to = ordinal(change, &diff.to).unwrap_or(0);
            // A line comment names a line of the newest revision, or a
            // removed line numbered in the run's base, so new-side lines take
            // comments whenever the newest revision is shown and removed
            // lines only against the base.
            let newest = change.revisions.last().map(|r| r.revision.as_str());
            let notes = (newest == Some(diff.to.as_str())).then_some(Notes {
                data,
                old_side: diff.from_label == BASE,
                pair: if diff.from_label == BASE {
                    String::new()
                } else {
                    format!("from={}&to={}&", diff.from, diff.to)
                },
            });
            html! {
                p.meta {
                    "From " (from) " to revision " (to) ": "
                    (diff.files.len()) " file(s) "
                    (diffstat(
                        i64::try_from(diff.added).unwrap_or(i64::MAX),
                        i64::try_from(diff.removed).unwrap_or(i64::MAX),
                    ))
                }
                @if diff.files.is_empty() {
                    p.empty { "No differences between these two." }
                } @else {
                    (layout_toggle(data, diff))
                    (diff_files(diff, notes.as_ref().map(|n| n as &dyn LineNotes), data.layout))
                }
            }
        }
    }
}

/// The files the newest revision changes outside its context's paths, and the
/// owner's way past that. Shown whether or not integration is on: approval
/// waits for it too.
fn outside_paths_part(data: &ChangesData, change: &Change) -> Markup {
    let (Some(outside), Some(newest)) = (&data.outside_paths, change.revisions.last()) else {
        return html! {};
    };
    let n = ordinal(change, &newest.revision).unwrap_or(0);
    html! {
        (super::view::outside_paths_note(outside, n))
        @if outside.allowed.is_none() && change.state.is_active() && data.may_override {
            details.change-override {
                summary.btn data-variant="ghost" data-size="sm" { "Allow these files\u{2026}" }
                form method="post"
                    action={ "/p/" (data.project.key) "/" (data.issue.number) "/changes/override" } {
                    input type="hidden" name="request_id" value=(fresh_request_id());
                    input type="hidden" name="revision" value=(newest.revision);
                    input type="hidden" name="gate" value="paths";
                    p.hint {
                        "Confirming lets revision " (n) " be approved and integrated with these "
                        "files and records this on the task under your name."
                    }
                    div.field {
                        label for="paths-override-reason" { "Reason (optional)" }
                        textarea.textarea #paths-override-reason name="reason" rows="2"
                            maxlength=(aurora_store::review_gate::MAX_REASON_CHARS) {}
                    }
                    button.btn data-variant="destructive" type="submit" {
                        "Confirm: allow outside the paths"
                    }
                }
            }
        }
    }
}

const INTEGRATE_FORM: &str = "change-integrate";

fn can_integrate(data: &ChangesData, change: &Change) -> bool {
    data.may_integrate
        && data.integration_allowed
        && change.state.is_active()
        && !change.revisions.is_empty()
}

/// The newest attempt to integrate, the reason the last press did nothing,
/// and the form of the Integrate button: a plain form post, drawn only for someone who
/// may integrate, while the project allows it and the change is worked on.
fn integration_part(data: &ChangesData, change: &Change) -> Markup {
    let key = data.project.key.as_str();
    let number = data.issue.number;
    let can_press = can_integrate(data, change);
    html! {
        section aria-labelledby="change-integration" {
            h2 #change-integration { "Integration" }
            @if let Some(attempt) = &data.integration {
                (attempt_part(change, attempt))
            }
            (forms::flash(None, data.notice.as_deref()))
            (outside_paths_part(data, change))
            @if can_press {
                // Its button is at the head of the tab.
                form.change-integrate id=(INTEGRATE_FORM) method="post"
                    action={ "/p/" (key) "/" (number) "/changes/integrate" } {
                    input type="hidden" name="request_id" value=(fresh_request_id());
                    p.hint {
                        "Integrate joins the newest revision into the project's base branch on this server. "
                        "When a file conflicts, nothing changes and the files are listed here."
                    }
                }
            } @else if !data.integration_allowed {
                p.hint {
                    "Integration is off for this project. The owner can turn it on in the project's settings."
                }
            } @else if !data.may_integrate && change.state.is_active() {
                p.hint { "Only a person or a coordinator agent can integrate a change." }
            }
            @if can_press {
                (override_part(data, change))
                (validation_override_part(data, change))
            }
        }
    }
}

/// The same way past the validation gate.
fn validation_override_part(data: &ChangesData, change: &Change) -> Markup {
    let Some(newest) = change.revisions.last() else {
        return html! {};
    };
    let n = ordinal(change, &newest.revision).unwrap_or(0);
    if data.validation.required_before_integration && data.validation.overridden {
        return html! {
            p.meta.change-overridden {
                "The owner allowed revision " (n) " to be integrated without passed validation."
            }
        };
    }
    if !(data.validation_blocks && data.may_override) {
        return html! {};
    }
    html! {
        details.change-override {
            summary.btn data-variant="ghost" data-size="sm" { "Override the validation\u{2026}" }
            form method="post"
                action={ "/p/" (data.project.key) "/" (data.issue.number) "/changes/override" } {
                input type="hidden" name="request_id" value=(fresh_request_id());
                input type="hidden" name="revision" value=(newest.revision);
                input type="hidden" name="gate" value="validation";
                p.hint {
                    "Revision " (n) " (" code { (short(&newest.revision)) } ") has not passed "
                    "validation. Confirming lets it be integrated anyway and records this on the "
                    "task under your name. It does not integrate it: press Integrate afterwards."
                }
                div.field {
                    label for="validation-override-reason" { "Reason (optional)" }
                    textarea.textarea #validation-override-reason name="reason" rows="2"
                        maxlength=(aurora_store::review_gate::MAX_REASON_CHARS) {}
                }
                button.btn data-variant="destructive" type="submit" {
                    "Confirm: allow without validation"
                }
            }
        }
    }
}

/// The owner's way past the review gate for the revision shown: a folded
/// form, so that opening it is one step and confirming another.
fn override_part(data: &ChangesData, change: &Change) -> Markup {
    let Some(newest) = change.revisions.last() else {
        return html! {};
    };
    let n = ordinal(change, &newest.revision).unwrap_or(0);
    match data.review_standing {
        Standing::Overridden => html! {
            p.meta.change-overridden {
                "The owner allowed revision " (n) " to be integrated without an approval."
            }
        },
        Standing::Blocked if data.may_override => html! {
            details.change-override {
                summary.btn data-variant="ghost" data-size="sm" { "Override the review\u{2026}" }
                form method="post"
                    action={ "/p/" (data.project.key) "/" (data.issue.number) "/changes/override" } {
                    input type="hidden" name="request_id" value=(fresh_request_id());
                    input type="hidden" name="revision" value=(newest.revision);
                    p.hint {
                        "Revision " (n) " (" code { (short(&newest.revision)) } ") has no approval. "
                        "Confirming lets it be integrated anyway and records this on the task "
                        "under your name. It does not integrate it: press Integrate afterwards."
                    }
                    div.field {
                        label for="override-reason" { "Reason (optional)" }
                        textarea.textarea #override-reason name="reason" rows="2"
                            maxlength=(aurora_store::review_gate::MAX_REASON_CHARS) {}
                    }
                    button.btn data-variant="destructive" type="submit" {
                        "Confirm: allow without approval"
                    }
                }
            }
        },
        _ => html! {},
    }
}

fn attempt_part(change: &Change, attempt: &Attempt) -> Markup {
    let revision = html! {
        "revision " (ordinal(change, &attempt.revision).unwrap_or(0))
        " (" code title=(attempt.revision) { (short(&attempt.revision)) } ")"
    };
    html! {
        div.change-attempt data-state=(attempt.state.as_str()) {
            @match attempt.state {
                AttemptState::Integrated => {
                    p {
                        span.badge { "integrated" } " "
                        (revision) " into " code { (attempt.target) } ", "
                        (when_tag(attempt.updated)) "."
                    }
                    p.meta {
                        "The branch is now at "
                        code title=[attempt.result.as_deref()] {
                            (attempt.result.as_deref().map_or("", short))
                        } "."
                    }
                }
                AttemptState::Conflict => {
                    p {
                        span.badge data-variant="destructive" { "conflict" } " "
                        (revision) " was not integrated into " code { (attempt.target) }
                        ": " (attempt.files.len()) " file(s) conflict. Nothing changed. "
                        (when_tag(attempt.updated))
                    }
                    ul.change-conflicts aria-label="Conflicting files" {
                        @for file in &attempt.files {
                            li { span.diff-path { (file) } }
                        }
                    }
                }
                AttemptState::Failed | AttemptState::Pending => {
                    p {
                        span.badge data-variant="secondary" { (attempt.state.as_str()) } " "
                        (revision) " was not integrated into " code { (attempt.target) } ". "
                        (when_tag(attempt.updated))
                    }
                    @if let Some(message) = &attempt.message {
                        p.meta { (message) }
                    }
                }
            }
        }
    }
}

/// A link to the diff from the revision the reader last decided on or
/// commented on to the newest one, or a note that it is the one shown.
fn since_review(data: &ChangesData, change: &Change, from: &str, to: &str) -> Markup {
    let (Some(since), Some(newest)) = (data.since_review.as_deref(), change.revisions.last())
    else {
        return html! {};
    };
    let n = ordinal(change, since).unwrap_or(0);
    html! {
        p.review-since {
            @if from == since && to == newest.revision {
                "Showing the changes since your last review (revision " (n) ")."
            } @else {
                a href={
                    "/p/" (data.project.key) "/" (data.issue.number)
                    "/changes?from=" (since) "&to=" (newest.revision) "#change-diff"
                } {
                    "Changes since your last review (revision " (n) ")"
                }
            }
        }
    }
}

/// `diff` is `None` when the task has no change or no revision yet.
pub fn changes_page(data: &ChangesData, diff: Option<&Result<ChangeDiff, DiffError>>) -> Markup {
    let key = data.project.key.as_str();
    let issue = &data.issue;
    let title = format!("{} Changes", issue.identifier);
    let mut frame = Frame::new(&title, "changes");
    frame.user = Some(&data.user);
    frame.project = Some(&data.project);
    layout(
        &frame,
        html! {
            article.issue.changes-page {
                nav.breadcrumb.crumbs aria-label="Breadcrumb" {
                    ol {
                        li { a href={ "/p/" (key) } { (data.project.name) } }
                        li aria-hidden="true" { "\u{a0}/\u{a0}" }
                        li { a href={ "/p/" (key) "/" (issue.number) } { (issue.identifier) } }
                        li aria-hidden="true" { "\u{a0}/\u{a0}" }
                        li { span aria-current="page" { "Changes" } }
                    }
                }
                div.issue-head {
                    h1 { span.ident { (issue.identifier) } " " (issue.title) }
                }
                (issue_tabs(key, issue.number, "changes", data.artifact_count))
                (part(data, diff))
            }
        },
    )
}

/// What the tab holds. The card's window on the board takes this out of the
/// page and shows it as its Changes section.
fn part(data: &ChangesData, diff: Option<&Result<ChangeDiff, DiffError>>) -> Markup {
    let key = data.project.key.as_str();
    let shown = diff.and_then(|d| d.as_ref().ok());
    let (Some(change), Some(diff)) = (&data.change, diff) else {
        return html! {
            div.window-section data-part {
                (head_text("Changes", html! {
                    "No change yet. When a run on this task commits work, its revision shows here."
                }, html! {}))
            }
        };
    };
    let about = html! {
        span.badge data-variant="secondary" { (change.state.as_str()) }
        " " (change.provider) " " code { (change.identifier) }
        " \u{b7} " (listing::count(change.revisions.len(), "revision", "revisions"))
    };
    let tools = html! {
        @if can_integrate(data, change) {
            div.window-tools {
                button.btn data-variant="primary" data-size="sm" type="submit" form=(INTEGRATE_FORM) {
                    (shell::icon(listing::ICON_BRANCH)) "Integrate"
                }
            }
        }
    };
    let from = shown.map_or(BASE, |d| {
        if d.from_label == BASE {
            BASE
        } else {
            d.from.as_str()
        }
    });
    let to = shown.map_or_else(
        || change.revisions.last().map_or("", |r| r.revision.as_str()),
        |d| d.to.as_str(),
    );
    html! {
        div.window-section data-part {
            (head_text("Changes", about, tools))
            section aria-labelledby="change-diff" {
                h2.sr-only #change-diff { "Diff" }
                (pair_form(change, from, to))
                (since_review(data, change, from, to))
                (diff_part(data, change, diff))
                (review_threads::comments_part(data))
            }
            (tests_part(data, change))
            (review_part(data, change))
            (integration_part(data, change))
            section aria-labelledby="change-revisions" {
                h2 #change-revisions { "Revisions" }
                ol.change-revisions {
                    @for (at, revision) in change.revisions.iter().enumerate() {
                        (revision_row(key, at + 1, revision,
                            shown.is_some_and(|d| d.to == revision.revision)))
                    }
                }
            }
        }
    }
}

/// How the newest revision did in the project's validation.
fn tests_part(data: &ChangesData, change: &Change) -> Markup {
    use aurora_store::validation_gate::Status;
    let validation = &data.validation;
    if validation.state == Status::NotRequired {
        return html! {};
    }
    html! {
        div.window-pinned data-state=(validation.state.as_str()) {
            div {
                strong {
                    "Tests on revision " (change.revisions.len()) ": " (validation.state.as_str())
                }
                @if !validation.failed.is_empty() {
                    span.meta { "Failed: " (validation.failed.join(", ")) }
                }
            }
            a.btn data-variant="outline" data-size="sm"
                href={ "/p/" (data.project.key) "/validation/runs" } { "See results" }
        }
    }
}
