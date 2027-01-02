//! The comment threads of the newest revision's review on the Changes tab:
//! general threads below the diff, line threads under their line, a comment
//! box under a line opened by its number (a plain link, so it works without
//! script), and reply, edit, resolve and reopen as plain form posts drawn
//! only for someone the store's rules let use them. A resolved thread is
//! drawn collapsed.

use aurora_store::auth::Role;
use aurora_store::comments::Comment;
use aurora_store::review_comments::{self, Anchor, Thread};
use maud::{Markup, html};

use super::contexts::fresh_request_id;
use super::data::{ChangesData, Earlier};
use super::diff_view::{LineNotes, Side, line_anchor};
use super::forms;
use super::time::when_tag;
use super::view::body_pieces;
use crate::gitwork::carry::Placement;

fn store_side(side: Side) -> review_comments::Side {
    match side {
        Side::Old => review_comments::Side::Old,
        Side::New => review_comments::Side::New,
    }
}

fn page_side(side: review_comments::Side) -> Side {
    match side {
        review_comments::Side::Old => Side::Old,
        review_comments::Side::New => Side::New,
    }
}

fn tab(data: &ChangesData) -> String {
    format!("/p/{}/{}/changes", data.project.key, data.issue.number)
}

fn newest_revision(data: &ChangesData) -> Option<&str> {
    data.change
        .as_ref()
        .and_then(|c| c.revisions.last())
        .map(|r| r.revision.as_str())
}

fn owner(data: &ChangesData) -> bool {
    data.user.role == Role::Owner
}

/// The anchor of a line thread on the page.
pub fn anchor_id(anchor: &Anchor) -> String {
    let line = u64::try_from(anchor.line).unwrap_or(0);
    line_anchor(&anchor.path, page_side(anchor.side), line)
}

fn place(anchor: &Anchor) -> String {
    let side = match anchor.side {
        review_comments::Side::Old => "removed",
        review_comments::Side::New => "new",
    };
    format!("{} line {} ({side})", anchor.path, anchor.line)
}

/// A new comment, or a reply when `parent` is set; `anchor` for a line.
fn comment_form(
    data: &ChangesData,
    anchor: Option<&Anchor>,
    parent: Option<i64>,
    submit: &str,
) -> Markup {
    let Some(revision) = newest_revision(data) else {
        return html! {};
    };
    let field = match (parent, anchor) {
        (Some(p), _) => format!("reply-{p}"),
        (None, Some(a)) => format!("line-{}", anchor_id(a)),
        (None, None) => "general-comment".to_string(),
    };
    html! {
        form.review-comment-form method="post" action={ (tab(data)) "/comments" } {
            input type="hidden" name="request_id" value=(fresh_request_id());
            input type="hidden" name="revision" value=(revision);
            @if let Some(parent) = parent {
                input type="hidden" name="parent" value=(parent);
            }
            @if let Some(anchor) = anchor {
                input type="hidden" name="path" value=(anchor.path);
                input type="hidden" name="side" value=(anchor.side.as_str());
                input type="hidden" name="line" value=(anchor.line);
            }
            div.field {
                label for=(field) { (submit) }
                textarea.textarea id=(field) name="body" rows="3" required {}
            }
            button.btn data-size="sm" type="submit" { (submit) }
        }
    }
}

fn change_form(data: &ChangesData, review: i64, comment: i64, action: &str, label: &str) -> Markup {
    html! {
        form.review-thread-action method="post" action={ (tab(data)) "/comments/" (comment) } {
            input type="hidden" name="request_id" value=(fresh_request_id());
            input type="hidden" name="review" value=(review);
            button.btn data-variant="outline" data-size="sm" type="submit"
                name="action" value=(action) { (label) }
        }
    }
}

fn comment_item(data: &ChangesData, review: i64, comment: &Comment) -> Markup {
    let deleted = comment.deleted.is_some();
    let agent = comment.author.kind != "human";
    let may_edit =
        data.may_comment && !deleted && (comment.author.id == data.user.id || owner(data));
    html! {
        li.comment.reply[comment.parent.is_some()] id={ "rc-" (comment.id) } data-comment-id=(comment.id) {
            div.comment-head {
                strong { (comment.author.name) }
                @if agent { " " span.badge data-variant="outline" { "agent" } }
                " " (when_tag(comment.created))
                @if comment.edited.is_some() && !deleted {
                    " " span.comment-edited { "edited" }
                }
            }
            @if deleted {
                p.comment-deleted { "This comment was deleted." }
            } @else {
                p.comment-text {
                    @for (is_mention, piece) in body_pieces(comment, &comment.body) {
                        @if is_mention { span.mention { (piece) } } @else { (piece) }
                    }
                }
            }
            @if may_edit {
                details.review-edit {
                    summary { "Edit" }
                    form method="post" action={ (tab(data)) "/comments/" (comment.id) } {
                        input type="hidden" name="request_id" value=(fresh_request_id());
                        input type="hidden" name="review" value=(review);
                        div.field {
                            label for={ "edit-" (comment.id) } { "Comment" }
                            textarea.textarea id={ "edit-" (comment.id) } name="body" rows="3" required {
                                (comment.body)
                            }
                        }
                        button.btn data-size="sm" type="submit" name="action" value="edit" { "Save" }
                    }
                }
            }
        }
    }
}

/// The ordinal of `revision` among the change's revisions, from 1.
fn ordinal(data: &ChangesData, revision: &str) -> usize {
    data.change
        .as_ref()
        .and_then(|c| c.revisions.iter().position(|r| r.revision == revision))
        .map_or(0, |at| at + 1)
}

/// `earlier` is set for a thread of an earlier revision's review: it says so,
/// and takes no replies, since a reply lands on the newest revision's review.
fn thread_block(data: &ChangesData, thread: &Thread, earlier: Option<&Earlier>) -> Markup {
    let root = &thread.comment;
    let resolved = thread.resolved.is_some();
    let outdated = earlier.and_then(|e| match &e.placement {
        Some(Placement::Outdated { why }) => Some(*why),
        _ => None,
    });
    let may_resolve =
        data.may_comment && (data.may_resolve || root.author.id == data.user.id || owner(data));
    let replies = root.replies.len();
    html! {
        details.review-thread id={ "rt-" (root.id) }
            data-state=(if resolved { "resolved" } else { "open" }) open[!resolved] {
            summary {
                @if resolved {
                    span.badge data-variant="secondary" { "resolved" }
                } @else {
                    span.badge data-variant="outline" { "open" }
                }
                " " strong { (root.author.name) }
                @if let Some(anchor) = &thread.anchor {
                    " on " span.diff-path { (place(anchor)) }
                }
                @if replies > 0 {
                    " " span.meta { (replies) " " (if replies == 1 { "reply" } else { "replies" }) }
                }
                @if let Some(e) = earlier {
                    " " span.meta { "from revision " (ordinal(data, &e.revision)) }
                }
                @if outdated.is_some() {
                    " " span.badge.review-outdated data-variant="secondary" { "outdated" }
                }
            }
            @if let (Some(why), Some(e), Some(anchor)) = (outdated, earlier, &thread.anchor) {
                p.hint.review-outdated-why {
                    (why.text()) " "
                    a href={ (tab(data)) "?to=" (e.revision) "#" (anchor_id(anchor)) } {
                        "See the line in revision " (ordinal(data, &e.revision))
                    }
                }
            }
            ol.comments.review-comments {
                (comment_item(data, thread.review_id, root))
                @for reply in &root.replies {
                    (comment_item(data, thread.review_id, reply))
                }
            }
            div.review-thread-tools {
                @if may_resolve {
                    @if resolved {
                        (change_form(data, thread.review_id, root.id, "reopen", "Reopen"))
                    } @else {
                        (change_form(data, thread.review_id, root.id, "resolve", "Resolve"))
                    }
                }
                @if data.may_comment && root.deleted.is_none() && earlier.is_none() {
                    details.review-reply {
                        summary { "Reply" }
                        (comment_form(data, None, Some(root.id), "Reply"))
                    }
                }
            }
        }
    }
}

/// How many threads are open: the newest revision's review's and those of
/// earlier revisions (only their open ones are loaded).
pub fn open_threads(data: &ChangesData) -> usize {
    review_comments::open_count(&data.threads) + data.earlier.len()
}

/// Where an earlier thread's line sits in the newest revision, when it
/// carried over.
fn carried_to(earlier: &Earlier) -> Option<&Anchor> {
    match &earlier.placement {
        Some(Placement::Carried { anchor }) => Some(anchor),
        _ => None,
    }
}

/// The open threads of earlier revisions: general ones and outdated ones in
/// full, carried line threads as links to their new line.
fn earlier_part(data: &ChangesData) -> Markup {
    if data.earlier.is_empty() {
        return html! {};
    }
    html! {
        section.review-earlier aria-labelledby="change-earlier-heading" {
            h4 #change-earlier-heading { "Open threads from earlier revisions" }
            @for e in &data.earlier {
                @match carried_to(e) {
                    Some(anchor) => {
                        p.review-carried data-state="carried" {
                            a href={ "#rt-" (e.thread.comment.id) } { (place(anchor)) }
                            " " span.meta {
                                "carried over from revision " (ordinal(data, &e.revision))
                            }
                        }
                    }
                    None => { (thread_block(data, &e.thread, Some(e))) }
                }
            }
        }
    }
}

/// The general threads, links to the line threads, and the box for a new
/// general comment; drawn below the diff.
pub fn comments_part(data: &ChangesData) -> Markup {
    let general: Vec<&Thread> = data.threads.iter().filter(|t| t.anchor.is_none()).collect();
    let lines: Vec<&Thread> = data.threads.iter().filter(|t| t.anchor.is_some()).collect();
    html! {
        section.review-comments-part #change-comments aria-labelledby="change-comments-heading" {
            h3 #change-comments-heading {
                "Comments " span.meta { "(" (open_threads(data)) " open)" }
            }
            (forms::flash(None, data.comment_notice.as_deref()))
            @for thread in &general {
                (thread_block(data, thread, None))
            }
            (earlier_part(data))
            @if !lines.is_empty() {
                ul.review-line-threads aria-label="Comments on lines" {
                    @for thread in &lines {
                        @if let Some(anchor) = &thread.anchor {
                            li data-state=(if thread.resolved.is_some() { "resolved" } else { "open" }) {
                                a href={ "#rt-" (thread.comment.id) } { (place(anchor)) }
                                " " span.meta {
                                    @if thread.resolved.is_some() { "resolved" } @else { "open" }
                                }
                            }
                        }
                    }
                }
            }
            @if data.may_comment {
                (comment_form(data, None, None, "Comment"))
                p.hint { "To comment on a line, choose its number in the diff." }
            } @else if general.is_empty() && lines.is_empty() && data.earlier.is_empty() {
                p.meta { "No comments yet." }
            }
        }
    }
}

/// Line threads under their line and the comment box of the chosen line.
pub struct Notes<'a> {
    pub data: &'a ChangesData,
    /// Removed lines are numbered as in the run's base.
    pub old_side: bool,
    /// The pair of revisions shown, kept in a line's link (`from=…&to=…&`),
    /// or empty for the base and the newest revision.
    pub pair: String,
}

impl LineNotes for Notes<'_> {
    fn href(&self, path: &str, side: Side, line: u64) -> Option<String> {
        if side == Side::Old && !self.old_side {
            return None;
        }
        let anchor = line_anchor(path, side, line);
        Some(format!(
            "{}?{}path={}&side={}&line={line}#{anchor}",
            tab(self.data),
            self.pair,
            super::encode_component(path),
            store_side(side).as_str(),
        ))
    }

    fn below(&self, path: &str, side: Side, line: u64) -> Option<Markup> {
        if side == Side::Old && !self.old_side {
            return None;
        }
        let here = |a: &Anchor| {
            a.path == path && a.side == store_side(side) && u64::try_from(a.line).ok() == Some(line)
        };
        let threads: Vec<&Thread> = self
            .data
            .threads
            .iter()
            .filter(|t| t.anchor.as_ref().is_some_and(here))
            .collect();
        let carried: Vec<&Earlier> = self
            .data
            .earlier
            .iter()
            .filter(|e| carried_to(e).is_some_and(here))
            .collect();
        let compose = self
            .data
            .compose
            .as_ref()
            .filter(|a| self.data.may_comment && here(a));
        if threads.is_empty() && carried.is_empty() && compose.is_none() {
            return None;
        }
        Some(html! {
            @for e in &carried {
                (thread_block(self.data, &e.thread, Some(e)))
            }
            @for thread in &threads {
                (thread_block(self.data, thread, None))
            }
            @if let Some(anchor) = compose {
                (comment_form(self.data, Some(anchor), None, "Comment on this line"))
            }
        })
    }
}
