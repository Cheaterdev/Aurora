//! A task's Changes tab: the revisions of its change, the pair to compare
//! (a plain form, so it works without script), the file summary and the diff,
//! one collapsible block per file. Every piece of file text goes through
//! maud's escaping.

use aurora_store::changes::{Change, Revision};
use maud::{Markup, html};

use super::data::ChangesData;
use super::runs_view::diffstat;
use super::time::when_tag;
use super::view::{Frame, layout};
use crate::gitwork::diff::{BASE, ChangeDiff, DiffError, FileDiff};

/// The tabs of a task: its page and its Changes tab, one address each.
pub(super) fn issue_tabs(key: &str, number: i64, current: &str) -> Markup {
    html! {
        nav.issue-tabs aria-label="Task sections" {
            a href={ "/p/" (key) "/" (number) } aria-current=[(current == "task").then_some("page")] {
                "Task"
            }
            a href={ "/p/" (key) "/" (number) "/changes" }
                aria-current=[(current == "changes").then_some("page")] {
                "Changes"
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

fn status_word(status: &str) -> &str {
    match status {
        "type_changed" => "type changed",
        other => other,
    }
}

fn file_name(file: &FileDiff) -> Markup {
    html! {
        @if let Some(from) = &file.from {
            span.diff-path { (from) } " \u{2192} "
        }
        span.diff-path { (file.path) }
    }
}

fn lines(file: &FileDiff) -> Markup {
    html! {
        @if file.binary {
            span.meta { "binary" }
        } @else {
            (diffstat(
                i64::try_from(file.added.unwrap_or(0)).unwrap_or(i64::MAX),
                i64::try_from(file.removed.unwrap_or(0)).unwrap_or(i64::MAX),
            ))
        }
    }
}

fn summary_table(diff: &ChangeDiff) -> Markup {
    html! {
        div.table-scroll {
            table.table.change-files {
                thead {
                    tr {
                        th scope="col" { "File" }
                        th scope="col" { "Status" }
                        th scope="col" { "Lines" }
                    }
                }
                tbody {
                    @for (at, file) in diff.files.iter().enumerate() {
                        tr {
                            td { a href={ "#file-" (at + 1) } { (file_name(file)) } }
                            td { (status_word(file.status)) }
                            td { (lines(file)) }
                        }
                    }
                }
            }
        }
    }
}

fn line_kind(line: &str) -> &'static str {
    match line.as_bytes().first() {
        Some(b'+') => "add",
        Some(b'-') => "del",
        Some(b'@') => "hunk",
        Some(b'\\') => "note",
        _ => "context",
    }
}

fn file_block(at: usize, file: &FileDiff) -> Markup {
    html! {
        details.diff-file #{ "file-" (at + 1) } open {
            summary {
                (file_name(file))
                " "
                span.badge data-variant="secondary" { (status_word(file.status)) }
                " "
                (lines(file))
            }
            @if let Some(note) = file.note {
                p.meta.diff-note { (note.text()) }
            }
            @if let Some(patch) = &file.patch {
                div.diff-scroll tabindex="0" role="region" aria-label={ "Diff of " (file.path) } {
                    pre.diff {
                        code {
                            @for line in patch.lines() {
                                span data-kind=(line_kind(line)) { (line) "\n" }
                            }
                        }
                    }
                }
            } @else if file.note.is_none() {
                p.meta.diff-note { "No line changes." }
            }
        }
    }
}

fn diff_part(change: &Change, diff: &Result<ChangeDiff, DiffError>) -> Markup {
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
                    (summary_table(diff))
                    @for (at, file) in diff.files.iter().enumerate() {
                        (file_block(at, file))
                    }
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
    let shown = diff.and_then(|d| d.as_ref().ok());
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
                (issue_tabs(key, issue.number, "changes"))
                @match (&data.change, diff) {
                    (Some(change), Some(diff)) => {
                        p.meta {
                            span.badge data-variant="secondary" { (change.state.as_str()) }
                            " " (change.provider) " " code { (change.identifier) }
                        }
                        section aria-labelledby="change-revisions" {
                            h2 #change-revisions { "Revisions" }
                            ol.change-revisions {
                                @for (at, revision) in change.revisions.iter().enumerate() {
                                    (revision_row(key, at + 1, revision,
                                        shown.is_some_and(|d| d.to == revision.revision)))
                                }
                            }
                        }
                        section aria-labelledby="change-diff" {
                            h2 #change-diff { "Diff" }
                            @let from = shown.map_or(BASE, |d| if d.from_label == BASE { BASE } else { d.from.as_str() });
                            @let to = shown.map_or_else(
                                || change.revisions.last().map_or("", |r| r.revision.as_str()),
                                |d| d.to.as_str(),
                            );
                            (pair_form(change, from, to))
                            (diff_part(change, diff))
                        }
                    }
                    _ => {
                        p.empty {
                            "No change yet. When a run on this task commits work, its revision shows here."
                        }
                    }
                }
            }
        },
    )
}
