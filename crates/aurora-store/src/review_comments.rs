//! Comments on a review: ordinary comments of the task (the body rules,
//! mentions, edits and events of [`crate::comments`]) that also name the
//! review, and threads of them that can be resolved.
//!
//! * **General or anchored.** A thread starts with a top-level comment that
//!   is either general (on the review) or anchored to a line of the reviewed
//!   revision's diff: a file path, a side (`old` for a removed line, `new`
//!   for any other) and the line number on that side, the same three parts
//!   the diff view's line anchors carry. A reply belongs to the thread of a
//!   live top-level comment of the same review and takes its anchor.
//! * **Who may write.** Anyone whose key may write may add a comment or a
//!   reply; the author or the owner edits one ([`crate::comments::edit_comment`]).
//!   Comments may be added to the review of any revision, so a thread can go
//!   on after a newer revision arrived.
//! * **Resolving.** A thread is resolved or reopened by a reviewer requested
//!   on the review, the revision's author (the run's agent or the person who
//!   started the run), the thread's own author, or the owner. Resolving a
//!   resolved thread, or reopening an open one, changes nothing.
//! * **Notifications.** A new comment or reply notifies, once each, the
//!   person who started the revision's run, the people requested to review,
//!   and the people already in the thread; never the writer, never an agent
//!   (agents are reached by mentions, as on any comment).
//! * The comment, its mentions, its notifications and its events are written
//!   in one transaction; repeating a request is answered by the request log.
//!
//! The comments of a review are left out of the task's own discussion
//! ([`crate::comments::list_comments`]) and stay with the card when it is
//! merged into another.
//!
//! # Events
//!
//! * `comment.created` as for any comment, with `review_id` and `anchor`
//!   (`{path, side, line}` or null) added.
//! * `review.thread_resolved` and `review.thread_reopened`, entity `review`,
//!   `{issue_id, number, change_id, comment_id}` (`comment_id` the thread's
//!   first comment).

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::auth::Principal;
use crate::comments::{self, COMMENT_SELECT, Comment, ReviewPlace, comment_row, mentions_of};
use crate::notifications;
use crate::projects::{Rejection, emit_as, get_project, invalid, not_found};
use crate::reviews::{self, Found};

/// The longest file path an anchor keeps.
pub const MAX_PATH_CHARS: usize = 1000;
const MESSAGE_SNIPPET_CHARS: usize = 120;

/// The side of the diff a line is on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    /// A removed line, numbered in the old file.
    Old,
    /// An added or unchanged line, numbered in the new file.
    New,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Side::Old => "old",
            Side::New => "new",
        }
    }

    pub fn parse(text: &str) -> Option<Side> {
        match text {
            "old" => Some(Side::Old),
            "new" => Some(Side::New),
            _ => None,
        }
    }
}

/// The line of the diff a thread is about.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Anchor {
    pub path: String,
    pub side: Side,
    pub line: i64,
}

/// A thread: its first comment (with its replies in `comment.replies`), where
/// it sits, and whether it is resolved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Thread {
    pub review_id: i64,
    /// `None` for a general comment on the review.
    pub anchor: Option<Anchor>,
    /// Unix milliseconds; `None` while open.
    pub resolved: Option<i64>,
    pub resolved_by: Option<i64>,
    pub comment: Comment,
}

/// A comment or a reply to add to a review. A reply (`parent` set) names no
/// anchor; a top-level comment names all of `path`, `side` and `line`, or
/// none of them for a general comment.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewReviewComment {
    pub body: String,
    #[serde(default)]
    pub parent: Option<i64>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub side: Option<Side>,
    #[serde(default)]
    pub line: Option<i64>,
}

fn clean_anchor(new: &NewReviewComment) -> Result<Option<Anchor>, StoreError> {
    let path = new.path.as_deref().map(str::trim).filter(|p| !p.is_empty());
    match (path, new.side, new.line) {
        (None, None, None) => Ok(None),
        (Some(path), Some(side), Some(line)) => {
            if path.chars().count() > MAX_PATH_CHARS {
                return Err(invalid(format!(
                    "a file path is at most {MAX_PATH_CHARS} characters"
                )));
            }
            if line < 1 {
                return Err(invalid("a line number starts at 1"));
            }
            Ok(Some(Anchor {
                path: path.to_string(),
                side,
                line,
            }))
        }
        _ => Err(invalid(
            "a line comment names the file (path), the side (old or new) and the line",
        )),
    }
}

/// The thread's first comment of `review_id` that a reply may hang off.
fn live_root(tx: &Transaction<'_>, review_id: i64, parent: i64) -> Result<(), StoreError> {
    let found: Option<(Option<i64>, Option<i64>, Option<i64>)> = tx
        .query_row(
            "SELECT review_id, parent_id, deleted FROM comment WHERE id = ?1",
            [parent],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    match found {
        Some((Some(review), None, None)) if review == review_id => Ok(()),
        Some((review, _, _)) if review != Some(review_id) => {
            Err(invalid("the comment to reply to is not on this review"))
        }
        Some((_, Some(_), _)) => Err(invalid(
            "replies nest one level: reply to the thread's first comment",
        )),
        Some(_) => Err(invalid("the comment to reply to was deleted")),
        None => Err(invalid(format!("comment {parent} not found"))),
    }
}

/// The person who started the run of the reviewed revision, and the user of
/// the run's agent.
fn revision_authors(conn: &Connection, run_id: i64) -> Result<(Option<i64>, i64), StoreError> {
    Ok(conn.query_row(
        "SELECT r.created_by, a.user_id FROM run r JOIN agent a ON a.id = r.agent_id
         WHERE r.id = ?1",
        [run_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

fn requested(conn: &Connection, review_id: i64) -> Result<Vec<i64>, StoreError> {
    let mut stmt =
        conn.prepare("SELECT user_id FROM review_reviewer WHERE review_id = ?1 ORDER BY user_id")?;
    let ids = stmt
        .query_map([review_id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(ids)
}

/// The people to tell about a new comment in the thread `root` (the new
/// comment itself when it starts one), people only, the writer left out.
fn recipients(
    tx: &Transaction<'_>,
    found: &Found,
    root: i64,
    writer: i64,
) -> Result<Vec<i64>, StoreError> {
    let mut users = Vec::new();
    let (started_by, _) = revision_authors(tx, found.run_id)?;
    users.extend(started_by);
    users.extend(requested(tx, found.id)?);
    let mut stmt = tx.prepare(
        "SELECT DISTINCT author_id FROM comment
         WHERE (id = ?1 OR parent_id = ?1) AND deleted IS NULL",
    )?;
    let in_thread: Vec<i64> = stmt
        .query_map([root], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    users.extend(in_thread);
    let mut people = Vec::new();
    for user in users {
        if user == writer || people.contains(&user) {
            continue;
        }
        let person: bool = tx
            .query_row(
                "SELECT kind = 'human' FROM user WHERE id = ?1",
                [user],
                |row| row.get(0),
            )
            .optional()?
            .unwrap_or(false);
        if person {
            people.push(user);
        }
    }
    Ok(people)
}

fn message(writer: &str, reply: bool, anchor: Option<&Anchor>, body: &str) -> String {
    let verb = if reply { "replied" } else { "commented" };
    let place = match anchor {
        Some(a) => format!(" on {} line {} ({})", a.path, a.line, a.side.as_str()),
        None => String::new(),
    };
    let mut snippet: String = body.chars().take(MESSAGE_SNIPPET_CHARS).collect();
    if body.chars().count() > MESSAGE_SNIPPET_CHARS {
        snippet.push('\u{2026}');
    }
    format!("{writer} {verb} in the review{place}: {snippet}")
}

/// Adds a comment, or a reply when `new.parent` is set, to a review of the
/// task's change; returns the thread it is in.
pub fn add(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    number: i64,
    review_id: i64,
    new: NewReviewComment,
) -> Result<Thread, StoreError> {
    reviews::may_write(actor)?;
    let body = comments::clean_body(&new.body)?;
    let found = reviews::find(tx, key, number, review_id)?;
    reviews::agent_may_act(tx, actor, &found)?;
    let anchor = clean_anchor(&new)?;
    if let Some(parent) = new.parent {
        if anchor.is_some() {
            return Err(invalid(
                "a reply takes its thread's line; leave out path, side and line",
            ));
        }
        live_root(tx, found.id, parent)?;
    }
    let project = get_project(tx, key)?;
    let place = ReviewPlace {
        review_id: found.id,
        anchor: anchor
            .as_ref()
            .map(|a| (a.path.clone(), a.side.as_str(), a.line)),
    };
    let team_speaks = crate::agents::is_uncalled_team(tx, actor.user_id, now)?;
    let comment = comments::insert(
        tx,
        now,
        actor,
        &project,
        found.issue_id,
        new.parent,
        &body,
        Some(&place),
        None,
        team_speaks,
    )?;
    let root = new.parent.unwrap_or(comment.id);
    let thread = thread(tx, key, found.id, root)?;
    let people = recipients(tx, &found, root, actor.user_id)?;
    let text = message(
        &comment.author.name,
        new.parent.is_some(),
        thread.anchor.as_ref(),
        &body,
    );
    notifications::add_for_review_comment(tx, now, comment.id, found.issue_id, &people, &text)?;
    Ok(thread)
}

/// Replaces the body of a live comment of the review. Only its author and
/// the owner may; see [`crate::comments::edit_comment`].
#[allow(clippy::too_many_arguments)]
pub fn edit(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    number: i64,
    review_id: i64,
    comment_id: i64,
    body: &str,
) -> Result<Thread, StoreError> {
    reviews::may_write(actor)?;
    let found = reviews::find(tx, key, number, review_id)?;
    let root = root_of(tx, found.id, comment_id)?;
    comments::edit_comment(tx, now, actor, key, comment_id, body)?;
    thread(tx, key, found.id, root)
}

/// The thread's first comment for a comment of the review.
fn root_of(conn: &Connection, review_id: i64, comment_id: i64) -> Result<i64, StoreError> {
    let (parent,): (Option<i64>,) = conn
        .query_row(
            "SELECT parent_id FROM comment WHERE id = ?1 AND review_id = ?2",
            params![comment_id, review_id],
            |row| Ok((row.get(0)?,)),
        )
        .optional()?
        .ok_or_else(|| not_found("comment"))?;
    Ok(parent.unwrap_or(comment_id))
}

/// Whether `actor` may resolve or reopen a thread written by `thread_author`
/// on the review.
fn may_resolve(
    conn: &Connection,
    actor: &Principal,
    found: &Found,
    thread_author: i64,
) -> Result<bool, StoreError> {
    if actor.is_owner() || actor.user_id == thread_author {
        return Ok(true);
    }
    let (started_by, agent_user) = revision_authors(conn, found.run_id)?;
    if started_by == Some(actor.user_id) || agent_user == actor.user_id {
        return Ok(true);
    }
    Ok(requested(conn, found.id)?.contains(&actor.user_id))
}

/// Resolves (`resolved` true) or reopens a thread of the review, named by its
/// first comment or any reply in it. Setting the state it already has
/// changes nothing.
#[allow(clippy::too_many_arguments)]
pub fn set_resolved(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    number: i64,
    review_id: i64,
    comment_id: i64,
    resolved: bool,
) -> Result<Thread, StoreError> {
    reviews::may_write(actor)?;
    let found = reviews::find(tx, key, number, review_id)?;
    reviews::agent_may_act(tx, actor, &found)?;
    let root = root_of(tx, found.id, comment_id)?;
    let (author, was): (i64, Option<i64>) = tx.query_row(
        "SELECT author_id, resolved FROM comment WHERE id = ?1",
        [root],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    if !may_resolve(tx, actor, &found, author)? {
        return Err(Rejection::Forbidden(
            "only a requested reviewer, the revision's author, the thread's author or the \
             owner can resolve or reopen a thread"
                .into(),
        )
        .into());
    }
    if was.is_some() != resolved {
        let (at, by, kind) = if resolved {
            (Some(now), Some(actor.user_id), "review.thread_resolved")
        } else {
            (None, None, "review.thread_reopened")
        };
        tx.execute(
            "UPDATE comment SET resolved = ?1, resolved_by = ?2 WHERE id = ?3",
            params![at, by, root],
        )?;
        emit_as(
            tx,
            now,
            Some(actor.user_id),
            Some(found.project_id),
            "review",
            found.id,
            kind,
            &json!({
                "issue_id": found.issue_id,
                "number": found.number,
                "change_id": found.change_id,
                "comment_id": root,
            }),
        )?;
    }
    thread(tx, key, found.id, root)
}

struct Extra {
    anchor: Option<Anchor>,
    resolved: Option<i64>,
    resolved_by: Option<i64>,
}

fn extras(conn: &Connection, review_id: i64) -> Result<HashMap<i64, Extra>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, anchor_path, anchor_side, anchor_line, resolved, resolved_by
         FROM comment WHERE review_id = ?1 AND parent_id IS NULL",
    )?;
    let rows = stmt.query_map([review_id], |row| {
        let path: Option<String> = row.get(1)?;
        let side: Option<String> = row.get(2)?;
        let line: Option<i64> = row.get(3)?;
        let anchor = match (path, side.as_deref().and_then(Side::parse), line) {
            (Some(path), Some(side), Some(line)) => Some(Anchor { path, side, line }),
            _ => None,
        };
        Ok((
            row.get::<_, i64>(0)?,
            Extra {
                anchor,
                resolved: row.get(4)?,
                resolved_by: row.get(5)?,
            },
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn load_threads(conn: &Connection, key: &str, review_id: i64) -> Result<Vec<Thread>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "{COMMENT_SELECT} WHERE c.review_id = ?1 ORDER BY c.id"
    ))?;
    let all = stmt
        .query_map([review_id], |row| comment_row(row, key))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut mentions = mentions_of(
        conn,
        "SELECT m.comment_id, u.id, u.name FROM comment_mention m
         JOIN comment c ON c.id = m.comment_id
         JOIN user u ON u.id = m.user_id
         WHERE c.review_id = ?1 ORDER BY m.comment_id, m.position",
        review_id,
    )?;
    let mut extras = extras(conn, review_id)?;
    let mut top: Vec<Comment> = Vec::new();
    let mut replies: HashMap<i64, Vec<Comment>> = HashMap::new();
    for mut comment in all {
        if comment.deleted.is_none() {
            comment.mentions = mentions.remove(&comment.id).unwrap_or_default();
        }
        match comment.parent {
            Some(parent) if comment.deleted.is_none() => {
                replies.entry(parent).or_default().push(comment);
            }
            Some(_) => {}
            None => top.push(comment),
        }
    }
    let mut threads = Vec::new();
    for mut comment in top {
        comment.replies = replies.remove(&comment.id).unwrap_or_default();
        if comment.deleted.is_some() && comment.replies.is_empty() {
            continue;
        }
        let extra = extras.remove(&comment.id).unwrap_or(Extra {
            anchor: None,
            resolved: None,
            resolved_by: None,
        });
        threads.push(Thread {
            review_id,
            anchor: extra.anchor,
            resolved: extra.resolved,
            resolved_by: extra.resolved_by,
            comment,
        });
    }
    Ok(threads)
}

fn thread(conn: &Connection, key: &str, review_id: i64, root: i64) -> Result<Thread, StoreError> {
    load_threads(conn, key, review_id)?
        .into_iter()
        .find(|t| t.comment.id == root)
        .ok_or_else(|| not_found("comment"))
}

/// The threads of a review, oldest first, each with its replies oldest
/// first. A deleted first comment stays only while a live reply hangs off
/// it; deleted replies are left out.
pub fn threads(
    conn: &Connection,
    key: &str,
    number: i64,
    review_id: i64,
) -> Result<Vec<Thread>, StoreError> {
    let found = reviews::find(conn, key, number, review_id)?;
    load_threads(conn, key, found.id)
}

/// Whether `actor` may resolve or reopen threads of the review in general
/// (a thread's own author may always resolve theirs).
pub fn may_resolve_any(
    conn: &Connection,
    actor: &Principal,
    key: &str,
    number: i64,
    review_id: i64,
) -> Result<bool, StoreError> {
    if !actor.scope.allows_writes() {
        return Ok(false);
    }
    let found = reviews::find(conn, key, number, review_id)?;
    may_resolve(conn, actor, &found, -1)
}

/// How many threads are open (not resolved).
pub fn open_count(threads: &[Thread]) -> usize {
    threads.iter().filter(|t| t.resolved.is_none()).count()
}
