//! What a person is told about without asking: a run that ended `needs_person`,
//! `limit_reached`, `failed`, `interrupted` or `stopped_by_budget`, a workflow
//! link waiting for confirmation or stopped at a limit, a workflow that paused itself, and a card that waits too long for
//! triage (written by `triage::notify_stuck`). One row per person and run, firing
//! and kind, pause, or stay of a card, so repeating the write adds nothing.
//! There are no
//! per-project memberships, so the people who can act are every enabled owner
//! and member; the issue's assignee comes first. Questions about an idea
//! (written by `idea_planning::ask`) go to the owners and the project's idea
//! approvers. A comment on a review goes to the revision's author and the
//! review's reviewers, people only (written by `review_comments`).

use rusqlite::{Connection, Transaction, params};
use serde::Serialize;

use crate::StoreError;
use crate::outcome::RunOutcome;

pub const MAX_LISTED: i64 = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Notification {
    pub id: i64,
    /// A run's outcome (`needs_person`, `limit_reached`, `failed`,
    /// `interrupted` or `stopped_by_budget`), `confirmation`, `workflow_limit`,
    /// `workflow_paused`, `triage_stuck`, `removal_reminder`, `idea_questions`,
    /// `idea_breakdown`, `review_comment` or `mention`.
    pub kind: String,
    /// Present for the run kinds only, as is `outcome`.
    pub run_id: Option<i64>,
    /// The workflow firing of `confirmation` and `workflow_limit`.
    pub firing_id: Option<i64>,
    /// `KEY-n`; empty for a pause that no card set off.
    pub issue: String,
    pub outcome: Option<RunOutcome>,
    pub reason: Option<String>,
    pub created: i64,
    pub read_at: Option<i64>,
}

pub(crate) fn add_for_run(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    outcome: RunOutcome,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT OR IGNORE INTO notification (user_id, run_id, kind, created)
         SELECT u.id, r.id, ?2, ?3
         FROM run r JOIN issue i ON i.id = r.issue_id
         JOIN user u ON u.role IN ('owner', 'member') AND u.disabled = 0
         WHERE r.id = ?1
         ORDER BY u.id IS COALESCE((SELECT h.personal_of FROM human_team h
                                    WHERE h.user_id = i.assignee_id), i.assignee_id) DESC, u.id",
        params![run_id, outcome, now],
    )?;
    Ok(())
}

/// `kind` is `confirmation` or `workflow_limit`.
pub(crate) fn add_for_firing(
    tx: &Transaction<'_>,
    now: i64,
    firing_id: i64,
    kind: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT OR IGNORE INTO notification (user_id, firing_id, kind, created)
         SELECT u.id, f.id, ?3, ?2
         FROM workflow_firing f LEFT JOIN issue i ON i.id = f.issue_id
         JOIN user u ON u.role IN ('owner', 'member') AND u.disabled = 0
         WHERE f.id = ?1
         ORDER BY u.id IS COALESCE((SELECT h.personal_of FROM human_team h
                                    WHERE h.user_id = i.assignee_id), i.assignee_id) DESC, u.id",
        params![firing_id, now, kind],
    )?;
    Ok(())
}

/// Tells every enabled owner and member, who may resume it, that a workflow
/// paused itself. `pause_event` is the pause's event, `card` the card whose
/// change set it off.
pub(crate) fn add_for_pause(
    tx: &Transaction<'_>,
    now: i64,
    pause_event: i64,
    card: Option<i64>,
    message: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT OR IGNORE INTO notification
             (user_id, pause_event_id, issue_id, message, kind, created)
         SELECT u.id, ?1, ?2, ?3, 'workflow_paused', ?4 FROM user u
         WHERE u.role IN ('owner', 'member') AND u.disabled = 0
         ORDER BY u.id",
        params![pause_event, card, message, now],
    )?;
    Ok(())
}

/// Tells each of `users` about a new comment on a review of the card
/// `issue_id`; once per person and comment.
pub(crate) fn add_for_review_comment(
    tx: &Transaction<'_>,
    now: i64,
    comment_id: i64,
    issue_id: i64,
    users: &[i64],
    message: &str,
) -> Result<(), StoreError> {
    for user in users {
        tx.execute(
            "INSERT OR IGNORE INTO notification
                 (user_id, comment_id, issue_id, message, kind, created)
             SELECT u.id, ?2, ?3, ?4, 'review_comment', ?5 FROM user u
             WHERE u.id = ?1 AND u.disabled = 0",
            params![user, comment_id, issue_id, message, now],
        )?;
    }
    Ok(())
}

/// Tells the members of the human team `team` that a comment mentions it; once
/// per person and comment, and not the author.
pub(crate) fn add_for_mention(
    tx: &Transaction<'_>,
    now: i64,
    comment_id: i64,
    issue_id: i64,
    team: i64,
    author: i64,
    message: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT OR IGNORE INTO notification
             (user_id, comment_id, issue_id, message, kind, created)
         SELECT u.id, ?1, ?2, ?3, 'mention', ?4
         FROM human_team_member m JOIN user u ON u.id = m.user_id
         WHERE m.team_user_id = ?5 AND u.disabled = 0 AND u.id <> ?6
         ORDER BY u.id",
        params![comment_id, issue_id, message, now, team, author],
    )?;
    Ok(())
}

/// The person's notifications, newest first. The reason of a confirmation says
/// what became of it.
pub fn list(conn: &Connection, user_id: i64) -> Result<Vec<Notification>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT n.id, n.kind, n.run_id, n.firing_id,
                COALESCE(p.key || '-' || i.number, ''),
                CASE WHEN n.run_id IS NOT NULL THEN n.kind END,
                CASE WHEN n.kind IN
                          ('workflow_paused', 'triage_stuck', 'removal_reminder',
                           'idea_questions', 'idea_breakdown', 'review_comment', 'mention')
                          THEN n.message
                     WHEN n.run_id IS NOT NULL THEN r.outcome_reason
                     ELSE 'workflow \"' || f.workflow_name || '\", link \"' || f.link_key || '\": '
                          || CASE
                                 WHEN n.kind = 'workflow_limit' THEN
                                     CASE f.marker
                                         WHEN 'open' THEN 'waiting for a person: '
                                         WHEN 'dismissed' THEN 'dismissed: '
                                         ELSE 'resolved by a change of the workflow: '
                                     END || f.reason
                                 ELSE CASE f.state
                                 WHEN 'waiting' THEN 'waiting for confirmation'
                                 WHEN 'pending' THEN 'confirmed'
                                 WHEN 'fired' THEN 'confirmed and done'
                                 WHEN 'rejected' THEN 'rejected'
                                 ELSE 'no longer waiting'
                             END
                          END
                END,
                n.created, n.read_at
         FROM notification n
         LEFT JOIN run r ON r.id = n.run_id
         LEFT JOIN workflow_firing f ON f.id = n.firing_id
         LEFT JOIN issue i ON i.id = COALESCE(r.issue_id, f.issue_id, n.issue_id)
         LEFT JOIN project p ON p.id = i.project_id
         WHERE n.user_id = ?1 ORDER BY n.id DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(params![user_id, MAX_LISTED], |row| {
        Ok(Notification {
            id: row.get(0)?,
            kind: row.get(1)?,
            run_id: row.get(2)?,
            firing_id: row.get(3)?,
            issue: row.get(4)?,
            outcome: row.get(5)?,
            reason: row.get(6)?,
            created: row.get(7)?,
            read_at: row.get(8)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn unread_count(conn: &Connection, user_id: i64) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM notification WHERE user_id = ?1 AND read_at IS NULL",
        [user_id],
        |row| row.get(0),
    )?)
}

/// Marks everything the person has not read, up to and including `up_to`, as
/// read; returns how many that were.
pub fn mark_read(
    tx: &Transaction<'_>,
    now: i64,
    user_id: i64,
    up_to: i64,
) -> Result<usize, StoreError> {
    Ok(tx.execute(
        "UPDATE notification SET read_at = ?1
         WHERE user_id = ?2 AND id <= ?3 AND read_at IS NULL",
        params![now, user_id, up_to],
    )?)
}
