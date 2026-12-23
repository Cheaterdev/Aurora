//! The removal gate: while a project reviews removals, canceling or archiving a
//! card only records a request. A reviewer attaches options, each with the exact
//! changes it makes, and a person chooses one or declines. The choice is carried
//! out in one transaction, and refused if it would no longer change what was
//! shown.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::auth::{Principal, Role, Scope};
use crate::comments::{self, NewComment};
use crate::issues::{self, IssuePatch, MoveTarget};
use crate::links::{self, LinkKind};
use crate::projects::{
    self, Project, StateType, conflict, emit, emit_as, get_project, invalid, not_found,
};
use crate::runs::{self, Outcome, RunStatus};
use crate::workflow_engine::mentions_agent;
use crate::{Rejection, intake, workflow_plan, workflows};

const MAX_REASON_CHARS: usize = 1000;
/// How long an unanswered request waits before people hear of it, again and again.
pub(crate) const REMIND_AFTER_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Cancel,
    Archive,
}

impl Action {
    fn name(self) -> &'static str {
        match self {
            Action::Cancel => "cancel",
            Action::Archive => "archive",
        }
    }
}

/// What a removing option does about runs in flight (queued ones too).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runs {
    /// Carry the choice out once the removed cards have no run in flight.
    #[default]
    Wait,
    /// Cancel them in the transaction that removes the cards.
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Choice {
    /// Remove this card only; its dependents wait for its blockers instead.
    CancelReconnect {
        #[serde(default)]
        runs: Runs,
    },
    /// Remove this card together with the listed cards that depend on it.
    CancelCascade {
        with: Vec<i64>,
        #[serde(default)]
        runs: Runs,
    },
    /// Remove this card and hand its comments, links and subtasks to another.
    Merge {
        into: i64,
        #[serde(default)]
        runs: Runs,
    },
    /// Keep the card, in a backlog column.
    Park,
    Keep {
        reason: String,
    },
}

impl Choice {
    /// `None` for an option that removes nothing.
    fn runs(&self) -> Option<Runs> {
        match self {
            Choice::CancelReconnect { runs }
            | Choice::CancelCascade { runs, .. }
            | Choice::Merge { runs, .. } => Some(*runs),
            Choice::Park | Choice::Keep { .. } => None,
        }
    }
}

/// What an option changes; cards are named by number.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    /// Cards that are canceled or archived.
    pub remove: Vec<i64>,
    /// The column a parked card moves to.
    pub park_in: Option<i64>,
    /// Links taken away, as (link id, kind, from, to).
    pub unlink: Vec<(i64, LinkKind, i64, i64)>,
    /// Links added, as (kind, from, to).
    pub link: Vec<(LinkKind, i64, i64)>,
    /// The card that receives the comments of a merged one, and their ids.
    pub merge_into: Option<i64>,
    pub comments: Vec<i64>,
    /// Subtasks that get another parent, as (card, new parent).
    pub reparent: Vec<(i64, Option<i64>)>,
    /// The column of each removed card, and the parent each reparented one
    /// had: what a restore goes back to.
    pub columns: Vec<(i64, i64)>,
    pub parents: Vec<(i64, i64)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Offer {
    pub id: i64,
    pub choice: Choice,
    pub plan: Plan,
    /// The plan in words.
    pub changes: Vec<String>,
    /// On the one option a review recommends: why.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended: Option<String>,
    /// What the person should know before choosing it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Request {
    pub id: i64,
    pub action: Action,
    pub column_id: Option<i64>,
    pub requested_by: i64,
    pub requested: i64,
    pub reason: String,
    pub options: Vec<Offer>,
    pub decided_by: Option<i64>,
    pub decided: Option<i64>,
    pub chosen: Option<i64>,
    pub decision: Option<String>,
    /// When the removed cards were brought back.
    pub restored: Option<i64>,
    /// The runs this step canceled, whose processes the caller must stop.
    #[serde(skip)]
    pub stopped_runs: Vec<i64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Step {
    /// Ask for the card to be canceled, or say why an open request was made.
    Request {
        reason: String,
    },
    /// Replace the options of the open request.
    Options(Vec<Choice>),
    /// Replace the options and recommend one of them.
    Review {
        options: Vec<Choice>,
        /// The place of the recommended option in `options`, counted from 1.
        recommended: i64,
        why: String,
    },
    /// Give the open request back to people: the reviewer cannot assess it.
    CannotAssess {
        reason: String,
    },
    Choose(i64),
    Decline {
        reason: String,
    },
    /// Bring back the cards the chosen option removed, with their links.
    Restore {},
}

fn reason_text(reason: &str) -> Result<String, StoreError> {
    let reason = reason.trim();
    if (1..=MAX_REASON_CHARS).contains(&reason.chars().count()) {
        Ok(reason.to_string())
    } else {
        Err(invalid(format!(
            "a reason is 1-{MAX_REASON_CHARS} characters"
        )))
    }
}

/// The newest request about an issue, open or decided.
pub(crate) fn latest(conn: &Connection, issue_id: i64) -> Result<Option<Request>, StoreError> {
    let row = conn
        .query_row(
            "SELECT id, action, column_id, requested_by, requested, reason, options,
                    decided_by, decided, chosen, decision, restored
             FROM removal_request WHERE issue_id = ?1 ORDER BY id DESC LIMIT 1",
            [issue_id],
            |row| {
                let action: String = row.get(1)?;
                Ok((
                    Request {
                        id: row.get(0)?,
                        action: if action == "archive" {
                            Action::Archive
                        } else {
                            Action::Cancel
                        },
                        column_id: row.get(2)?,
                        requested_by: row.get(3)?,
                        requested: row.get(4)?,
                        reason: row.get(5)?,
                        options: Vec::new(),
                        decided_by: row.get(7)?,
                        decided: row.get(8)?,
                        chosen: row.get(9)?,
                        decision: row.get(10)?,
                        restored: row.get(11)?,
                        stopped_runs: Vec::new(),
                    },
                    row.get::<_, String>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((mut request, options)) = row else {
        return Ok(None);
    };
    request.options = serde_json::from_str(&options)?;
    Ok(Some(request))
}

pub(crate) fn open(conn: &Connection, issue_id: i64) -> Result<Option<Request>, StoreError> {
    Ok(latest(conn, issue_id)?.filter(|r| r.decided.is_none()))
}

/// The ids of the project's cards with an open request.
pub fn open_cards(conn: &Connection, project_key: &str) -> Result<BTreeSet<i64>, StoreError> {
    let project = get_project(conn, project_key)?;
    let mut stmt = conn.prepare(
        "SELECT r.issue_id FROM removal_request r JOIN issue i ON i.id = r.issue_id
         WHERE i.project_id = ?1 AND r.decided IS NULL",
    )?;
    let rows = stmt.query_map([project.id], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn card_id(conn: &Connection, project: &Project, number: i64) -> Result<i64, StoreError> {
    conn.query_row(
        "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
        [project.id, number],
        |row| row.get(0),
    )
    .optional()?
    .ok_or_else(|| not_found("issue"))
}

pub fn get_request(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<Option<Request>, StoreError> {
    let project = get_project(conn, project_key)?;
    latest(conn, card_id(conn, &project, number)?)
}

#[allow(clippy::too_many_arguments)]
fn record(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    issue_id: i64,
    action: Action,
    column_id: Option<i64>,
    reason: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO removal_request
             (issue_id, action, column_id, requested_by, requested, reason)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            issue_id,
            action.name(),
            column_id,
            actor.user_id,
            now,
            reason
        ],
    )?;
    let id = tx.last_insert_rowid();
    emit(
        tx,
        now,
        actor,
        project_id,
        "issue",
        issue_id,
        "issue.removal_requested",
        &json!({ "request_id": id, "action": action, "column_id": column_id, "reason": reason }),
    )
}

/// Asks for a card to be canceled, whether or not the project reviews removals;
/// for changes that must never remove a card by themselves. Does nothing while
/// a request is open.
pub(crate) fn ask(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    issue_id: i64,
    reason: &str,
) -> Result<(), StoreError> {
    if open(tx, issue_id)?.is_none() {
        let reason = reason_text(reason)?;
        record(
            tx,
            now,
            actor,
            project_id,
            issue_id,
            Action::Cancel,
            None,
            &reason,
        )?;
    }
    Ok(())
}

/// Whether the gate holds this removal. If so a request is recorded, unless one
/// is open already, and the caller must change nothing else.
pub(crate) fn hold(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    issue_id: i64,
    action: Action,
    column_id: Option<i64>,
) -> Result<bool, StoreError> {
    if !intake::settings_of(tx, project_id)?.review_removals {
        return Ok(false);
    }
    // A canceled card has left the plan already.
    let canceled: bool = tx.query_row(
        "SELECT c.state_type = ?2 FROM issue i JOIN \"column\" c ON c.id = i.column_id
         WHERE i.id = ?1",
        params![issue_id, StateType::Canceled],
        |row| row.get(0),
    )?;
    if canceled {
        return Ok(false);
    }
    if withdrawable(tx, actor, project_id, issue_id)? {
        emit(
            tx,
            now,
            actor,
            project_id,
            "issue",
            issue_id,
            "issue.removal_withdrawn",
            &json!({ "action": action }),
        )?;
        return Ok(false);
    }
    if open(tx, issue_id)?.is_none() {
        record(tx, now, actor, project_id, issue_id, action, column_id, "")?;
    }
    Ok(true)
}

/// Whether the actor created this card, it still waits in the wanted column,
/// and it has no links and no history: no comment, run, move, earlier request
/// or change by anybody else.
fn withdrawable(
    conn: &Connection,
    actor: &Principal,
    project_id: i64,
    issue_id: i64,
) -> Result<bool, StoreError> {
    let Some(wanted) = intake::settings_of(conn, project_id)?.wanted_column_id else {
        return Ok(false);
    };
    Ok(conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM issue i
             WHERE i.id = ?1 AND i.column_id = ?2
               AND i.parent_id IS NULL AND i.initiative_id IS NULL
               AND EXISTS (SELECT 1 FROM event e
                           WHERE e.entity_kind = 'issue' AND e.entity_id = i.id
                             AND e.kind = 'issue.created' AND e.actor_id = ?3)
               AND NOT EXISTS (SELECT 1 FROM event e
                               WHERE e.entity_kind = 'issue' AND e.entity_id = i.id
                                 AND (e.actor_id <> ?3 OR e.kind = 'issue.moved'))
               AND NOT EXISTS (SELECT 1 FROM issue c WHERE c.parent_id = i.id)
               AND NOT EXISTS (SELECT 1 FROM issue_link l
                               WHERE l.from_issue_id = i.id OR l.to_issue_id = i.id)
               AND NOT EXISTS (SELECT 1 FROM document_link d WHERE d.issue_id = i.id)
               AND NOT EXISTS (SELECT 1 FROM comment m WHERE m.issue_id = i.id)
               AND NOT EXISTS (SELECT 1 FROM run r WHERE r.issue_id = i.id)
               AND NOT EXISTS (SELECT 1 FROM artifact a WHERE a.issue_id = i.id)
               AND NOT EXISTS (SELECT 1 FROM removal_request q WHERE q.issue_id = i.id))",
        params![issue_id, wanted, actor.user_id],
        |row| row.get(0),
    )?)
}

struct Card {
    parent: Option<i64>,
    column: i64,
    /// Neither canceled nor archived.
    present: bool,
    /// Present and not completed: it still waits for its blockers.
    waiting: bool,
}

fn cards(conn: &Connection, project_id: i64) -> Result<BTreeMap<i64, Card>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT i.number, p.number, i.archived, c.state_type, i.column_id
         FROM issue i JOIN \"column\" c ON c.id = i.column_id
         LEFT JOIN issue p ON p.id = i.parent_id
         WHERE i.project_id = ?1",
    )?;
    let rows = stmt.query_map([project_id], |row| {
        let archived: bool = row.get(2)?;
        let state: StateType = row.get(3)?;
        let present = !archived && state != StateType::Canceled;
        Ok((
            row.get(0)?,
            Card {
                parent: row.get(1)?,
                column: row.get(4)?,
                present,
                waiting: present && state != StateType::Completed,
            },
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The links of a project as (link id, kind, from, to).
fn all_links(
    conn: &Connection,
    project_id: i64,
) -> Result<Vec<(i64, LinkKind, i64, i64)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT l.id, l.kind, f.number, t.number FROM issue_link l
         JOIN issue f ON f.id = l.from_issue_id
         JOIN issue t ON t.id = l.to_issue_id
         WHERE f.project_id = ?1 ORDER BY l.id",
    )?;
    let rows = stmt.query_map([project_id], |row| {
        let kind = match row.get::<_, String>(1)?.as_str() {
            "blocks" => LinkKind::Blocks,
            "duplicates" => LinkKind::Duplicates,
            _ => LinkKind::Relates,
        };
        Ok((row.get(0)?, kind, row.get(2)?, row.get(3)?))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The `blocks` links of a project as (link id, blocker, blocked).
fn blocks(conn: &Connection, project_id: i64) -> Result<Vec<(i64, i64, i64)>, StoreError> {
    Ok(all_links(conn, project_id)?
        .into_iter()
        .filter(|l| l.1 == LinkKind::Blocks)
        .map(|(id, _, from, to)| (id, from, to))
        .collect())
}

/// Whether `target` can be reached from `start` over (blocker, blocked) pairs.
fn reaches(pairs: &[(i64, i64)], start: i64, target: i64) -> bool {
    let mut seen = BTreeSet::new();
    let mut pending = vec![start];
    while let Some(at) = pending.pop() {
        for &(from, to) in pairs {
            if from != at {
                continue;
            }
            if to == target {
                return true;
            }
            if seen.insert(to) {
                pending.push(to);
            }
        }
    }
    false
}

fn same_link(kind: LinkKind, a: (i64, i64), b: (i64, i64)) -> bool {
    a == b || (kind == LinkKind::Relates && a == (b.1, b.0))
}

/// Everything card `number` hands over when it is merged into `into`.
fn merge_plan(
    conn: &Connection,
    project: &Project,
    number: i64,
    into: i64,
) -> Result<Plan, StoreError> {
    let key = &project.key;
    let cards = cards(conn, project.id)?;
    let (Some(card), Some(target)) = (cards.get(&number), cards.get(&into)) else {
        return Err(invalid(format!("card {into} is not in project {key}")));
    };
    if into == number || !target.present {
        return Err(invalid("merge into another card that is still in the plan"));
    }
    let mut above = target.parent;
    for _ in 0..cards.len() {
        match above {
            Some(p) if p == number && target.parent != Some(number) => {
                return Err(invalid(
                    "the target is a deeper subtask of the card: move it out first",
                ));
            }
            Some(p) => above = cards.get(&p).and_then(|c| c.parent),
            None => break,
        }
    }
    let links = all_links(conn, project.id)?;
    let mut plan = Plan {
        remove: vec![number],
        merge_into: Some(into),
        columns: vec![(number, card.column)],
        ..Plan::default()
    };
    let mut kept: Vec<(LinkKind, i64, i64)> = Vec::new();
    for &(id, kind, from, to) in &links {
        if from == number || to == number {
            plan.unlink.push((id, kind, from, to));
        } else {
            kept.push((kind, from, to));
        }
    }
    let has = |list: &[(LinkKind, i64, i64)], kind, ends| {
        list.iter()
            .any(|&(k, f, t)| k == kind && same_link(kind, (f, t), ends))
    };
    for &(_, kind, from, to) in &plan.unlink {
        let swap = |n: i64| if n == number { into } else { n };
        let (from, to) = (swap(from), swap(to));
        if from == to || has(&kept, kind, (from, to)) {
            continue;
        }
        if kind == LinkKind::Blocks {
            let pairs: Vec<(i64, i64)> = kept
                .iter()
                .filter(|l| l.0 == LinkKind::Blocks)
                .map(|l| (l.1, l.2))
                .collect();
            if reaches(&pairs, to, from) {
                return Err(conflict(format!(
                    "merging into {key}-{into} would make a cycle between {key}-{from} \
                     and {key}-{to}"
                )));
            }
        }
        kept.push((kind, from, to));
        plan.link.push((kind, from, to));
    }
    // The record of where the card went.
    if !has(&kept, LinkKind::Duplicates, (number, into)) {
        plan.link.push((LinkKind::Duplicates, number, into));
    }
    for (&child, c) in &cards {
        if c.present && c.parent == Some(number) {
            let parent = if child == into {
                card.parent
            } else {
                Some(into)
            };
            plan.reparent.push((child, parent));
            plan.parents.push((child, number));
        }
    }
    // A review's comments stay with the review, which stays with this card.
    let mut stmt = conn
        .prepare("SELECT id FROM comment WHERE issue_id = ?1 AND review_id IS NULL ORDER BY id")?;
    plan.comments = stmt
        .query_map([card_id(conn, project, number)?], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(plan)
}

/// Moves comments between two cards, in the log of the one that held them.
fn move_comments(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    from: i64,
    to: i64,
    ids: &[i64],
) -> Result<(), StoreError> {
    if ids.is_empty() {
        return Ok(());
    }
    let (from_id, to_id) = (card_id(tx, project, from)?, card_id(tx, project, to)?);
    let mut moved = Vec::new();
    for &id in ids {
        let changed = tx.execute(
            "UPDATE comment SET issue_id = ?1 WHERE id = ?2 AND issue_id = ?3",
            params![to_id, id, from_id],
        )?;
        if changed > 0 {
            moved.push(id);
        }
    }
    emit(
        tx,
        now,
        actor,
        project.id,
        "issue",
        from_id,
        "issue.comments_moved",
        &json!({ "to_issue_id": to_id, "comment_ids": moved }),
    )
}

fn plan(
    conn: &Connection,
    project: &Project,
    number: i64,
    choice: &Choice,
) -> Result<Plan, StoreError> {
    let mut plan = Plan::default();
    let with: &[i64] = match choice {
        Choice::CancelReconnect { .. } => &[],
        Choice::CancelCascade { with, .. } => with,
        Choice::Merge { into, .. } => return merge_plan(conn, project, number, *into),
        Choice::Park => {
            let wanted = intake::settings_of(conn, project.id)?.wanted_column_id;
            let column = projects::list_columns(conn, &project.key)?
                .into_iter()
                .find(|c| c.state_type == StateType::Backlog && Some(c.id) != wanted)
                .ok_or_else(|| invalid("the project has no backlog column to park in"))?;
            plan.park_in = Some(column.id);
            return Ok(plan);
        }
        Choice::Keep { reason } => {
            reason_text(reason)?;
            return Ok(plan);
        }
    };
    let cards = cards(conn, project.id)?;
    let links = blocks(conn, project.id)?;
    let mut gone = BTreeSet::from([number]);
    let mut rest: BTreeSet<i64> = with.iter().copied().filter(|n| *n != number).collect();
    while let Some(next) = rest.iter().copied().find(|n| {
        cards.get(n).is_some_and(|c| c.present)
            && links.iter().any(|(_, f, t)| t == n && gone.contains(f))
    }) {
        rest.remove(&next);
        gone.insert(next);
    }
    if let Some(stray) = rest.first() {
        return Err(invalid(format!(
            "card {stray} does not depend on card {number} through the listed cards"
        )));
    }
    if matches!(choice, Choice::CancelCascade { .. }) && gone.len() == 1 {
        return Err(invalid(
            "a cascade lists at least one card that depends on this one",
        ));
    }
    let mut added = BTreeSet::new();
    for &(id, from, to) in &links {
        if !gone.contains(&from) || gone.contains(&to) {
            continue;
        }
        if !cards.get(&to).is_some_and(|c| c.waiting) {
            continue;
        }
        plan.unlink.push((id, LinkKind::Blocks, from, to));
        // The nearest blockers that stay, looking through the removed cards.
        let mut seen = BTreeSet::new();
        let mut pending = vec![from];
        while let Some(removed) = pending.pop() {
            for &(_, blocker, blocked) in &links {
                if blocked != removed || !seen.insert(blocker) {
                    continue;
                }
                if gone.contains(&blocker) {
                    pending.push(blocker);
                } else if cards.get(&blocker).is_some_and(|c| c.present)
                    && !links.iter().any(|&(_, f, t)| f == blocker && t == to)
                {
                    added.insert((blocker, to));
                }
            }
        }
    }
    plan.link = added
        .into_iter()
        .map(|(from, to)| (LinkKind::Blocks, from, to))
        .collect();
    for (&child, card) in &cards {
        if gone.contains(&child) || !card.present {
            continue;
        }
        let Some(parent) = card.parent.filter(|p| gone.contains(p)) else {
            continue;
        };
        let mut above = Some(parent);
        let mut steps = 0;
        while let Some(p) = above.filter(|p| gone.contains(p)) {
            steps += 1;
            above = (steps <= gone.len())
                .then(|| cards.get(&p).and_then(|c| c.parent))
                .flatten();
        }
        plan.reparent.push((child, above));
        plan.parents.push((child, parent));
    }
    plan.columns = gone
        .iter()
        .filter_map(|n| cards.get(n).map(|c| (*n, c.column)))
        .collect();
    plan.remove = gone.into_iter().collect();
    Ok(plan)
}

fn words(key: &str, action: Action, runs: Option<Runs>, plan: &Plan) -> Vec<String> {
    let verb = action.name();
    let mut said: Vec<String> = Vec::new();
    said.extend(runs.map(|runs| {
        match runs {
            Runs::Wait => "wait until the removed cards have no run in flight",
            Runs::Stop => "stop the runs in flight on the removed cards",
        }
        .to_string()
    }));
    said.extend(plan.remove.iter().map(|n| format!("{verb} {key}-{n}")));
    if plan.park_in.is_some() {
        said.push("move the card to the backlog".into());
    }
    let says = |kind: LinkKind| match kind {
        LinkKind::Blocks => "blocks",
        LinkKind::Relates => "relates to",
        LinkKind::Duplicates => "duplicates",
    };
    said.extend(plan.unlink.iter().map(|&(_, kind, f, t)| match kind {
        LinkKind::Blocks => format!("{key}-{f} no longer blocks {key}-{t}"),
        _ => format!("remove the link: {key}-{f} {} {key}-{t}", says(kind)),
    }));
    said.extend(plan.link.iter().map(|&(kind, f, t)| match kind {
        LinkKind::Blocks => format!("{key}-{f} now blocks {key}-{t}"),
        _ => format!("add the link: {key}-{f} {} {key}-{t}", says(kind)),
    }));
    if let Some(into) = plan.merge_into {
        let count = plan.comments.len();
        said.push(format!("move {count} comment(s) to {key}-{into}"));
        said.push(format!("note on {key}-{into} which runs stay behind"));
    }
    said.extend(plan.reparent.iter().map(|(child, parent)| match parent {
        Some(p) => format!("{key}-{child} becomes a subtask of {key}-{p}"),
        None => format!("{key}-{child} stops being a subtask"),
    }));
    if said.is_empty() {
        said.push("change nothing but close the request".into());
    }
    said
}

fn carry_out(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    number: i64,
    request: &Request,
    plan: &Plan,
) -> Result<(), StoreError> {
    let key = &project.key;
    for &(link_id, ..) in &plan.unlink {
        links::remove_link(tx, now, actor, key, link_id)?;
    }
    for &(kind, from, to) in &plan.link {
        links::add_link(tx, now, actor, key, from, to, kind)?;
    }
    if let Some(into) = plan.merge_into {
        move_comments(tx, now, actor, project, number, into, &plan.comments)?;
        // Runs belong to the card they ran on; the target points back at them.
        let mut stmt = tx.prepare("SELECT id FROM run WHERE issue_id = ?1 ORDER BY id")?;
        let runs = stmt
            .query_map([card_id(tx, project, number)?], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let runs: Vec<String> = runs.iter().map(ToString::to_string).collect();
        let history = if runs.is_empty() {
            "It had no runs.".to_string()
        } else {
            format!("Its run history stays on it: run {}.", runs.join(", "))
        };
        let note = NewComment {
            body: format!("{key}-{number} was merged into this card. {history}"),
            parent: None,
        };
        comments::add_comment(tx, now, actor, key, into, note)?;
    }
    for &(child, parent) in &plan.reparent {
        let patch = IssuePatch {
            parent: Some(parent),
            ..IssuePatch::default()
        };
        issues::update_issue(tx, now, actor, key, child, patch)?;
    }
    let move_to = |card: i64, column_id: i64| {
        let target = MoveTarget {
            column_id,
            before: None,
            after: None,
            position: None,
            skip_reason: None,
        };
        issues::move_unreviewed(tx, now, actor, key, card, target, None)
    };
    if let Some(column) = plan.park_in {
        move_to(number, column)?;
    }
    for &card in &plan.remove {
        match request.action {
            Action::Archive => {
                issues::set_archived(tx, now, actor, key, card, true)?;
            }
            Action::Cancel => {
                let column = match request.column_id {
                    Some(id) => id,
                    None => projects::list_columns(tx, key)?
                        .into_iter()
                        .find(|c| c.state_type == StateType::Canceled)
                        .map(|c| c.id)
                        .ok_or_else(|| invalid("the project has no canceled column"))?,
                };
                move_to(card, column)?;
            }
        }
    }
    Ok(())
}

/// The runs in flight, queued ones included, on the cards a plan removes.
fn runs_in_flight(
    conn: &Connection,
    project: &Project,
    plan: &Plan,
) -> Result<Vec<i64>, StoreError> {
    let mut found = Vec::new();
    for &card in &plan.remove {
        let mut stmt = conn.prepare(
            "SELECT id FROM run
             WHERE issue_id = ?1 AND status IN ('queued', 'starting', 'running') ORDER BY id",
        )?;
        let rows = stmt.query_map([card_id(conn, project, card)?], |row| row.get(0))?;
        for run in rows {
            found.push(run?);
        }
    }
    Ok(found)
}

/// The most lines one list of [`facts`] has.
const MAX_FACTS: usize = 100;

/// What the reviewer of an open removal request is told, as text; empty without
/// an open request. `run_id` is the reviewing run, which is not listed.
pub(crate) fn facts(
    conn: &Connection,
    project: &Project,
    issue_id: i64,
    run_id: Option<i64>,
) -> Result<String, StoreError> {
    let Some(request) = open(conn, issue_id)? else {
        return Ok(String::new());
    };
    let key = &project.key;
    let asked_by: String = conn.query_row(
        "SELECT name FROM user WHERE id = ?1",
        [request.requested_by],
        |row| row.get(0),
    )?;
    let reason = match request.reason.as_str() {
        "" => "none given",
        reason => reason,
    };
    let mut out = format!(
        "Removal request {}: {} this card, asked by {asked_by} at {}.\nReason: {reason}\n",
        request.id,
        request.action.name(),
        crate::prompt::iso8601(request.requested),
    );
    let mut section = |title: &str, mut lines: Vec<String>| {
        if lines.len() > MAX_FACTS {
            lines.truncate(MAX_FACTS);
            lines.push("(more are left out)".into());
        }
        if lines.is_empty() {
            lines.push("none".into());
        }
        out.push_str(&format!("{title}:\n- {}\n", lines.join("\n- ")));
    };
    let card = |l: &links::LinkedIssue| {
        let archived = if l.archived { ", archived" } else { "" };
        format!(
            "{} \"{}\" ({}{archived})",
            l.identifier,
            l.title,
            l.state_type.as_str()
        )
    };
    let linked = links::links_of(conn, key, issue_id)?;
    for (title, list) in [
        ("Blocks", &linked.blocks),
        ("Blocked by", &linked.blocked_by),
        ("Related", &linked.related),
        ("Duplicate of", &linked.duplicates),
        ("Duplicated by", &linked.duplicated_by),
    ] {
        section(title, list.iter().map(card).collect());
    }
    let lines = |sql: &str, id: i64| -> Result<Vec<String>, StoreError> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map(params![id, run_id], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    };
    section(
        "Parent",
        lines(
            "SELECT p.key || '-' || i.number || ' \"' || i.title || '\"'
             FROM issue c JOIN issue i ON i.id = c.parent_id
             JOIN project p ON p.id = i.project_id
             WHERE c.id = ?1 AND ?2 IS NOT -1",
            issue_id,
        )?,
    );
    section(
        "Subtasks",
        lines(
            "SELECT p.key || '-' || i.number || ' \"' || i.title || '\" (' || c.state_type
                    || iif(i.archived, ', archived', '') || ')'
             FROM issue i JOIN project p ON p.id = i.project_id
             JOIN \"column\" c ON c.id = i.column_id
             WHERE i.parent_id = ?1 AND ?2 IS NOT -1 ORDER BY i.number LIMIT 101",
            issue_id,
        )?,
    );
    section(
        "Linked documents",
        crate::documents::documents_of_issue(conn, issue_id)?
            .into_iter()
            .map(|d| format!("\"{}\" (document {})", d.title, d.id))
            .collect(),
    );
    section(
        "Initiative",
        lines(
            "SELECT n.name FROM issue i JOIN initiative n ON n.id = i.initiative_id
             WHERE i.id = ?1 AND ?2 IS NOT -1",
            issue_id,
        )?,
    );
    let number: i64 = conn.query_row(
        "SELECT number FROM issue WHERE id = ?1",
        [issue_id],
        |row| row.get(0),
    )?;
    section(
        "Idea requirements left uncovered without this card",
        crate::idea_tracing::uncovered(conn, project.id, &BTreeSet::from([number]))?,
    );
    // The cards a removal touches first: this one, its subtasks and dependents.
    const NEAR: &str = "r.id IS NOT ?2 AND (r.issue_id = ?1
        OR r.issue_id IN (SELECT to_issue_id FROM issue_link
                          WHERE from_issue_id = ?1 AND kind = 'blocks')
        OR r.issue_id IN (SELECT id FROM issue WHERE parent_id = ?1))";
    let runs = |which: &str| {
        lines(
            &format!(
                "SELECT 'run ' || r.id || ' on ' || p.key || '-' || i.number || ' by ' || u.name
                        || ': ' || r.status || ifnull(', outcome ' || r.outcome, '')
                        || ifnull(' (' || r.outcome_reason || ')', '')
                 FROM run r JOIN issue i ON i.id = r.issue_id
                 JOIN project p ON p.id = i.project_id
                 JOIN agent a ON a.id = r.agent_id JOIN user u ON u.id = a.user_id
                 WHERE {NEAR} AND r.status {which} ('queued', 'starting', 'running')
                 ORDER BY r.id DESC LIMIT 101"
            ),
            issue_id,
        )
    };
    section("Runs in flight", runs("IN")?);
    section("Ended runs, newest first", runs("NOT IN")?);
    let workflow: Option<i64> = conn
        .query_row("SELECT workflow_id FROM run WHERE id = ?1", [run_id], |r| {
            r.get(0)
        })
        .optional()?
        .flatten();
    let plan = match workflow {
        Some(id) => match workflows::by_id(conn, key, id)? {
            Some(w) => workflow_plan::read(conn, project.id, &w.definition)?,
            None => None,
        },
        None => None,
    };
    out.push_str(&match plan {
        Some(plan) => format!("Plan version: {}\n", plan.version),
        None => "Plan version: no plan is named\n".to_string(),
    });
    Ok(out)
}

/// Closes a request with what was decided.
#[allow(clippy::too_many_arguments)]
fn close(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    issue_id: i64,
    request_id: i64,
    chosen: Option<i64>,
    decision: &str,
    stopped_runs: &[i64],
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE removal_request
         SET decided_by = ?1, decided = ?2, chosen = ?3, decision = ?4 WHERE id = ?5",
        params![actor.user_id, now, chosen, decision, request_id],
    )?;
    emit(
        tx,
        now,
        actor,
        project_id,
        "issue",
        issue_id,
        "issue.removal_decided",
        &json!({
            "request_id": request_id,
            "chosen": chosen,
            "decision": decision,
            "stopped_runs": stopped_runs,
        }),
    )
}

fn decision_of(offer: &Offer) -> String {
    match &offer.choice {
        Choice::Keep { reason } => reason.clone(),
        _ => offer.changes.join("; "),
    }
}

/// Tells every enabled owner and member about an open request.
fn tell(tx: &Transaction<'_>, now: i64, issue_id: i64, message: &str) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO notification (user_id, issue_id, message, kind, created)
         SELECT u.id, ?1, ?2, 'removal_reminder', ?3 FROM user u
         WHERE u.role IN ('owner', 'member') AND u.disabled = 0
         ORDER BY u.id",
        params![issue_id, message, now],
    )?;
    Ok(())
}

/// Carries out a choice that waited for runs, as the person who made it.
fn carry_out_waiting(tx: &Transaction<'_>, now: i64, issue_id: i64) -> Result<bool, StoreError> {
    let (project_key, number): (String, i64) = tx.query_row(
        "SELECT p.key, i.number FROM issue i JOIN project p ON p.id = i.project_id
         WHERE i.id = ?1",
        [issue_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let project = get_project(tx, &project_key)?;
    let Some(request) = open(tx, issue_id)? else {
        return Ok(false);
    };
    let (Some(offer), Some(user_id)) = (
        request
            .options
            .iter()
            .find(|o| Some(o.id) == request.chosen),
        request.decided_by,
    ) else {
        return Ok(false);
    };
    if !runs_in_flight(tx, &project, &offer.plan)?.is_empty() {
        return Ok(false);
    }
    let chooser: Option<String> = tx
        .query_row(
            "SELECT role FROM user WHERE id = ?1 AND disabled = 0",
            [user_id],
            |row| row.get(0),
        )
        .optional()?;
    let actor = Principal {
        user_id,
        role: chooser
            .as_deref()
            .and_then(Role::parse)
            .unwrap_or(Role::Agent),
        scope: Scope::Write,
    };
    // A refusal half way through must leave no part of the removal behind.
    tx.execute_batch("SAVEPOINT removal")?;
    let done = (|| {
        if actor.role == Role::Agent {
            return Err(conflict("whoever chose can no longer decide"));
        }
        // The run waited for may have moved its card: that changes where a
        // restore goes back to, and nothing that was shown.
        let fresh = plan(tx, &project, number, &offer.choice)?;
        let mut shown = fresh.clone();
        shown.columns.clone_from(&offer.plan.columns);
        if shown != offer.plan {
            return Err(conflict("the cards changed while the removal waited"));
        }
        let mut options = request.options.clone();
        for o in options.iter_mut().filter(|o| o.id == offer.id) {
            o.plan.clone_from(&fresh);
        }
        tx.execute(
            "UPDATE removal_request SET options = ?1 WHERE id = ?2",
            params![serde_json::to_string(&options)?, request.id],
        )?;
        carry_out(tx, now, &actor, &project, number, &request, &fresh)?;
        close(
            tx,
            now,
            &actor,
            project.id,
            issue_id,
            request.id,
            Some(offer.id),
            &decision_of(offer),
            &[],
        )
    })();
    let refused = match done {
        Ok(()) => {
            tx.execute_batch("RELEASE removal")?;
            return Ok(true);
        }
        Err(err @ StoreError::Sqlite(_)) => return Err(err),
        Err(err) => err.to_string(),
    };
    tx.execute_batch("ROLLBACK TO removal; RELEASE removal")?;
    tx.execute(
        "UPDATE removal_request SET chosen = NULL, decided_by = NULL, reminded = ?1
         WHERE id = ?2",
        params![now, request.id],
    )?;
    tell(
        tx,
        now,
        issue_id,
        &format!("a removal could not be carried out, look at its options again: {refused}"),
    )?;
    emit_as(
        tx,
        now,
        None,
        Some(project.id),
        "issue",
        issue_id,
        "issue.removal_wait_ended",
        &json!({ "request_id": request.id, "reason": refused }),
    )?;
    Ok(false)
}

/// The periodic pass: carries out the choices whose runs have ended, and
/// reminds people of requests nobody answered. It never chooses anything.
/// Returns how many removals it carried out and how many reminders it sent.
pub fn sweep(tx: &Transaction<'_>, now: i64) -> Result<(usize, usize), StoreError> {
    let ids = |sql: &str, at: i64| -> Result<Vec<(i64, i64)>, StoreError> {
        let mut stmt = tx.prepare(sql)?;
        let rows = stmt.query_map([at], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    };
    let mut carried = 0;
    for (_, issue_id) in ids(
        "SELECT id, issue_id FROM removal_request
         WHERE decided IS NULL AND chosen IS NOT NULL AND requested <= ?1 ORDER BY id",
        now,
    )? {
        carried += usize::from(carry_out_waiting(tx, now, issue_id)?);
    }
    let due = ids(
        "SELECT id, issue_id FROM removal_request
         WHERE decided IS NULL AND chosen IS NULL
           AND COALESCE(reminded, requested) <= ?1 ORDER BY id LIMIT 100",
        now - REMIND_AFTER_MS,
    )?;
    for &(request_id, issue_id) in &due {
        let project_id: i64 = tx.query_row(
            "SELECT project_id FROM issue WHERE id = ?1",
            [issue_id],
            |row| row.get(0),
        )?;
        tx.execute(
            "UPDATE removal_request SET reminded = ?1 WHERE id = ?2",
            params![now, request_id],
        )?;
        tell(tx, now, issue_id, "a removal request waits for a decision")?;
        emit_as(
            tx,
            now,
            None,
            Some(project_id),
            "issue",
            issue_id,
            "issue.removal_reminder",
            &json!({ "request_id": request_id }),
        )?;
    }
    Ok((carried, due.len()))
}

/// Undoes a carried-out removal. Links somebody added or took away since are
/// left as they are; one that would now close a cycle refuses the whole restore.
fn restore(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    action: Action,
    plan: &Plan,
) -> Result<(), StoreError> {
    let key = &project.key;
    // The cards come back first: a parent must be present to take a subtask.
    for &(card, column_id) in &plan.columns {
        match action {
            Action::Archive => {
                issues::set_archived(tx, now, actor, key, card, false)?;
            }
            Action::Cancel => {
                let current = cards(tx, project.id)?;
                // Somebody moved it out of the canceled column already.
                if current.get(&card).is_none_or(|c| c.present) {
                    continue;
                }
                let target = MoveTarget {
                    column_id,
                    before: None,
                    after: None,
                    position: None,
                    skip_reason: Some("restored after a removal".into()),
                };
                issues::move_unreviewed(tx, now, actor, key, card, target, None)?;
            }
        }
    }
    let link_between = |kind: LinkKind, ends: (i64, i64)| -> Result<Option<i64>, StoreError> {
        Ok(all_links(tx, project.id)?
            .into_iter()
            .find(|&(_, k, f, t)| k == kind && same_link(kind, (f, t), ends))
            .map(|l| l.0))
    };
    for &(kind, from, to) in &plan.link {
        if let Some(id) = link_between(kind, (from, to))? {
            links::remove_link(tx, now, actor, key, id)?;
        }
    }
    for &(_, kind, from, to) in &plan.unlink {
        if link_between(kind, (from, to))?.is_none() {
            links::add_link(tx, now, actor, key, from, to, kind)?;
        }
    }
    if let (Some(into), Some(&card)) = (plan.merge_into, plan.remove.first()) {
        move_comments(tx, now, actor, project, into, card, &plan.comments)?;
    }
    let current = cards(tx, project.id)?;
    for (&(child, new), &(_, old)) in plan.reparent.iter().zip(&plan.parents) {
        if current.get(&child).is_some_and(|c| c.parent == new) {
            let patch = IssuePatch {
                parent: Some(Some(old)),
                ..IssuePatch::default()
            };
            issues::update_issue(tx, now, actor, key, child, patch)?;
        }
    }
    Ok(())
}

/// What a person should know about an option before choosing it. `own` is the
/// reviewing run, which ends with the review.
fn warnings(
    conn: &Connection,
    project: &Project,
    choice: &Choice,
    plan: &Plan,
    own: Option<i64>,
) -> Result<Vec<String>, StoreError> {
    let Some(runs) = choice.runs() else {
        return Ok(Vec::new());
    };
    let key = &project.key;
    let cards = cards(conn, project.id)?;
    let links = blocks(conn, project.id)?;
    let gone: BTreeSet<i64> = plan.remove.iter().copied().collect();
    let stays = |n: i64| !gone.contains(&n) && cards.get(&n).is_some_and(|c| c.present);
    let mut said = crate::idea_tracing::uncovered(conn, project.id, &gone)?;
    // A merge hands the work and the links to another card; nothing is dropped.
    if plan.merge_into.is_none() {
        let dependents: BTreeSet<(i64, i64)> = links
            .iter()
            .filter(|&&(_, from, to)| {
                gone.contains(&from) && stays(to) && cards.get(&to).is_some_and(|c| c.waiting)
            })
            .map(|&(_, from, to)| (to, from))
            .collect();
        for &(to, from) in &dependents {
            said.push(format!(
                "drops work {key}-{to} needs: {key}-{from} blocks it"
            ));
        }
        let waiting: BTreeSet<i64> = dependents.iter().map(|d| d.0).collect();
        for to in waiting {
            let kept = links.iter().any(|&(id, from, t)| {
                t == to && stays(from) && !plan.unlink.iter().any(|u| u.0 == id)
            });
            let added = plan
                .link
                .iter()
                .any(|&(kind, _, t)| kind == LinkKind::Blocks && t == to);
            if !kept && !added {
                said.push(format!(
                    "leaves {key}-{to} without a path to its goal: no card leads to it any more"
                ));
            }
        }
        for &n in &gone {
            if let Some(parent) = cards.get(&n).and_then(|c| c.parent).filter(|p| stays(*p)) {
                said.push(format!(
                    "drops work {key}-{parent} needs: {key}-{n} is its subtask"
                ));
            }
        }
    }
    for &n in &gone {
        let one = Plan {
            remove: vec![n],
            ..Plan::default()
        };
        for run in runs_in_flight(conn, project, &one)? {
            if Some(run) == own {
                continue;
            }
            let then = match runs {
                Runs::Wait => "the choice waits for it",
                Runs::Stop => "the choice stops it",
            };
            said.push(format!("run {run} is in flight on {key}-{n}: {then}"));
        }
    }
    Ok(said)
}

/// The most cards [`cycles`] tries a merge into.
const MAX_CYCLE_TRIES: usize = 100;

/// Why the card cannot be merged into some of the cards its `blocks` chains
/// lead to or come from.
fn cycles(conn: &Connection, project: &Project, number: i64) -> Result<Vec<String>, StoreError> {
    let links = blocks(conn, project.id)?;
    let mut chained = BTreeSet::new();
    for down in [true, false] {
        let mut seen = BTreeSet::new();
        let mut pending = vec![number];
        while let Some(at) = pending.pop() {
            for &(_, from, to) in &links {
                let (near, far) = if down { (from, to) } else { (to, from) };
                if near == at && seen.insert(far) {
                    pending.push(far);
                }
            }
        }
        chained.extend(seen);
    }
    let cards = cards(conn, project.id)?;
    let tried = chained
        .into_iter()
        .filter(|n| *n != number && cards.get(n).is_some_and(|c| c.present))
        .take(MAX_CYCLE_TRIES);
    let mut found = Vec::new();
    for into in tried {
        match merge_plan(conn, project, number, into) {
            Err(StoreError::Rejected(Rejection::Conflict(why))) => found.push(why),
            Err(err @ StoreError::Sqlite(_)) => return Err(err),
            _ => {}
        }
    }
    Ok(found)
}

/// The comment a review leaves on the card for the person who decides.
fn summary(key: &str, action: Action, offers: &[Offer], not_offered: &[String]) -> String {
    let mut text = format!(
        "Removal review: this card was asked to be {}. Nothing has changed yet.\n",
        match action {
            Action::Cancel => "canceled",
            Action::Archive => "archived",
        }
    );
    for offer in offers {
        let what = match &offer.choice {
            Choice::CancelReconnect { .. } => "remove only this card".to_string(),
            Choice::CancelCascade { .. } => {
                let cards: Vec<String> = offer
                    .plan
                    .remove
                    .iter()
                    .map(|n| format!("{key}-{n}"))
                    .collect();
                format!("remove {} together", cards.join(", "))
            }
            Choice::Merge { into, .. } => format!("merge this card into {key}-{into}"),
            Choice::Park => "park it in the backlog".to_string(),
            Choice::Keep { .. } => "keep it".to_string(),
        };
        text.push_str(&format!("\n{}. {what}", offer.id));
        if let Some(why) = &offer.recommended {
            text.push_str(&format!(" (recommended: {why})"));
        }
        for warning in &offer.warnings {
            text.push_str(&format!("\n   Warning: {warning}."));
        }
    }
    if !not_offered.is_empty() {
        text.push('\n');
        for why in not_offered {
            text.push_str(&format!("\nNot possible: {why}."));
        }
    }
    text.push_str("\n\nChoose one of these options, or decline the request.");
    text
}

/// A reviewer's words go into a comment, where a mention would start a run.
fn quiet(conn: &Connection, text: &str) -> Result<(), StoreError> {
    if mentions_agent(conn, text)? {
        return Err(invalid("review text may not mention an agent"));
    }
    Ok(())
}

/// Returns an open request without options to people, with the reason.
#[allow(clippy::too_many_arguments)]
fn give_back(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    number: i64,
    issue_id: i64,
    request: &Request,
    reason: &str,
) -> Result<(), StoreError> {
    let repeated: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM event
             WHERE entity_kind = 'issue' AND entity_id = ?1
               AND kind = 'issue.removal_unassessed'
               AND json_extract(payload_json, '$.request_id') = ?2
               AND json_extract(payload_json, '$.reason') = ?3)",
        params![issue_id, request.id, reason],
        |row| row.get(0),
    )?;
    if repeated {
        return Ok(());
    }
    if !request.options.is_empty() {
        return Err(conflict("options are attached to the request already"));
    }
    let body = format!(
        "Removal review: the request could not be assessed: {reason}\n\nIt is still open and \
         nothing has changed. A person attaches options or declines it."
    );
    let note = NewComment { body, parent: None };
    comments::add_comment(tx, now, actor, &project.key, number, note)?;
    tell(
        tx,
        now,
        issue_id,
        &format!("a removal request could not be assessed: {reason}"),
    )?;
    emit(
        tx,
        now,
        actor,
        project.id,
        "issue",
        issue_id,
        "issue.removal_unassessed",
        &json!({ "request_id": request.id, "reason": reason }),
    )
}

/// The agent's active run on the card, if it is of a workflow node that may
/// review removals.
fn reviewing(
    conn: &Connection,
    project: &Project,
    issue_id: i64,
    user_id: i64,
) -> Result<Option<i64>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT r.workflow_id, r.workflow_node, r.id FROM run r JOIN agent a ON a.id = r.agent_id
         WHERE r.issue_id = ?1 AND a.user_id = ?2 AND r.status IN ('starting', 'running')
           AND r.workflow_id IS NOT NULL AND r.workflow_node IS NOT NULL",
    )?;
    let runs = stmt
        .query_map([issue_id, user_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (workflow_id, node, run_id) in runs {
        let workflow = workflows::by_id(conn, &project.key, workflow_id)?;
        if workflow.is_some_and(|w| {
            w.definition
                .nodes
                .iter()
                .any(|n| n.key == node && n.rights.iter().any(|r| r == "removal_review"))
        }) {
            return Ok(Some(run_id));
        }
    }
    Ok(None)
}

struct Review {
    /// The id of the recommended option.
    recommended: i64,
    why: String,
    /// The reviewing run; `None` for a person.
    run: Option<i64>,
}

/// Replaces the options of an open request; one that does not hold for the card
/// refuses them all.
#[allow(clippy::too_many_arguments)]
fn attach(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    number: i64,
    issue_id: i64,
    request: &Request,
    choices: Vec<Choice>,
    review: Option<Review>,
) -> Result<(), StoreError> {
    let build = || -> Result<Vec<Offer>, StoreError> {
        let mut offers = Vec::new();
        for (choice, id) in choices.iter().cloned().zip(1_i64..) {
            let plan = plan(tx, project, number, &choice)?;
            if review.is_some()
                && plan.park_in.is_some()
                && cards(tx, project.id)?
                    .get(&number)
                    .is_some_and(|c| Some(c.column) == plan.park_in)
            {
                return Err(invalid("the card is parked in the backlog already"));
            }
            let own = review.as_ref().and_then(|r| r.run);
            offers.push(Offer {
                id,
                changes: words(&project.key, request.action, choice.runs(), &plan),
                warnings: warnings(tx, project, &choice, &plan, own)?,
                choice,
                plan,
                recommended: review
                    .as_ref()
                    .filter(|r| r.recommended == id)
                    .map(|r| r.why.clone()),
            });
        }
        Ok(offers)
    };
    let mut offers = build()?;
    if offers == request.options {
        return Ok(());
    }
    if review.is_some() {
        let not_offered = cycles(tx, project, number)?;
        let body = summary(&project.key, request.action, &offers, &not_offered);
        let note = NewComment { body, parent: None };
        comments::add_comment(tx, now, actor, &project.key, number, note)?;
        // Built again: a merge moves this comment too, and its plan has to say so.
        offers = build()?;
    }
    // A choice that still waited was of the old options.
    tx.execute(
        "UPDATE removal_request
         SET options = ?1, chosen = NULL, decided_by = NULL WHERE id = ?2",
        params![serde_json::to_string(&offers)?, request.id],
    )?;
    emit(
        tx,
        now,
        actor,
        project.id,
        "issue",
        issue_id,
        "issue.removal_options",
        &json!({ "request_id": request.id, "options": offers }),
    )
}

/// Refuses an agent that is not reviewing this card's removal; the answer is
/// its reviewing run.
fn reviewer(
    conn: &Connection,
    project: &Project,
    issue_id: i64,
    actor: &Principal,
) -> Result<Option<i64>, StoreError> {
    if actor.role != Role::Agent {
        return Ok(None);
    }
    reviewing(conn, project, issue_id, actor.user_id)?
        .map(Some)
        .ok_or_else(|| {
            Rejection::Forbidden(
                "only a person or the removal review run of this card reviews its removal".into(),
            )
            .into()
        })
}

/// One step of a card's removal. Anyone who may write may ask; people and the
/// project's triage agent attach options, and an agent whose workflow node
/// reviews removals reviews its card; only people decide and restore.
/// Repeating a step that is already done changes nothing.
pub fn apply(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    step: Step,
) -> Result<Request, StoreError> {
    let project = get_project(tx, project_key)?;
    let issue_id = card_id(tx, &project, number)?;
    let settings = intake::settings_of(tx, project.id)?;
    let current = latest(tx, issue_id)?;
    let forbidden = |text: &str| -> StoreError { Rejection::Forbidden(text.into()).into() };
    let request = current.as_ref().filter(|r| r.decided.is_none());
    let mut stopped_runs = Vec::new();
    match step {
        Step::Request { reason } => {
            let reason = reason_text(&reason)?;
            match request {
                // A request made by a move or an archive has no reason yet.
                Some(r) if r.reason.is_empty() && r.requested_by == actor.user_id => {
                    tx.execute(
                        "UPDATE removal_request SET reason = ?1 WHERE id = ?2",
                        params![reason, r.id],
                    )?;
                    emit(
                        tx,
                        now,
                        actor,
                        project.id,
                        "issue",
                        issue_id,
                        "issue.removal_explained",
                        &json!({ "request_id": r.id, "reason": reason }),
                    )?;
                }
                Some(_) => {}
                None => {
                    if !settings.review_removals {
                        return Err(conflict("this project does not review removals"));
                    }
                    if !cards(tx, project.id)?
                        .get(&number)
                        .is_some_and(|c| c.present)
                    {
                        return Err(conflict("the card has left the plan already"));
                    }
                    record(
                        tx,
                        now,
                        actor,
                        project.id,
                        issue_id,
                        Action::Cancel,
                        None,
                        &reason,
                    )?;
                }
            }
        }
        Step::Options(choices) => {
            if actor.role == Role::Agent && settings.triage_agent_id != Some(actor.user_id) {
                return Err(forbidden(
                    "only a person or the triage agent attaches removal options",
                ));
            }
            let request = request.ok_or_else(|| conflict("no removal request is open"))?;
            attach(
                tx, now, actor, &project, number, issue_id, request, choices, None,
            )?;
        }
        Step::Review {
            options,
            recommended,
            why,
        } => {
            let run = reviewer(tx, &project, issue_id, actor)?;
            let request = request.ok_or_else(|| conflict("no removal request is open"))?;
            if !usize::try_from(recommended).is_ok_and(|n| (1..=options.len()).contains(&n)) {
                return Err(invalid(
                    "recommended is the place of one of the options, counted from 1",
                ));
            }
            let why = reason_text(&why)?;
            quiet(tx, &why)?;
            let review = Some(Review {
                recommended,
                why,
                run,
            });
            attach(
                tx, now, actor, &project, number, issue_id, request, options, review,
            )?;
        }
        Step::CannotAssess { reason } => {
            reviewer(tx, &project, issue_id, actor)?;
            let request = request.ok_or_else(|| conflict("no removal request is open"))?;
            let reason = reason_text(&reason)?;
            quiet(tx, &reason)?;
            give_back(tx, now, actor, &project, number, issue_id, request, &reason)?;
        }
        Step::Restore {} => {
            if actor.role == Role::Agent {
                return Err(forbidden("only a person restores a removed card"));
            }
            let (request_id, action, plan, restored) = current
                .as_ref()
                .filter(|r| r.decided.is_some())
                .and_then(|r| {
                    let offer = r.options.iter().find(|o| Some(o.id) == r.chosen)?;
                    (!offer.plan.remove.is_empty())
                        .then(|| (r.id, r.action, offer.plan.clone(), r.restored))
                })
                .ok_or_else(|| conflict("this card was not removed through a request"))?;
            if restored.is_none() {
                restore(tx, now, actor, &project, action, &plan)?;
                tx.execute(
                    "UPDATE removal_request SET restored = ?1 WHERE id = ?2",
                    params![now, request_id],
                )?;
                emit(
                    tx,
                    now,
                    actor,
                    project.id,
                    "issue",
                    issue_id,
                    "issue.removal_restored",
                    &json!({ "request_id": request_id }),
                )?;
            }
        }
        Step::Choose(_) | Step::Decline { .. } => {
            if actor.role == Role::Agent {
                return Err(forbidden("only a person decides a removal request"));
            }
            let (chosen, decline) = match &step {
                Step::Choose(id) => (Some(*id), None),
                Step::Decline { reason } => (None, Some(reason_text(reason)?)),
                _ => (None, None),
            };
            let Some(request) = request else {
                let repeated = current
                    .as_ref()
                    .is_some_and(|r| r.chosen == chosen && r.decided_by == Some(actor.user_id));
                return current
                    .filter(|_| repeated)
                    .ok_or_else(|| conflict("no removal request is open"));
            };
            let decision = if let Some(id) = chosen {
                let offer = request
                    .options
                    .iter()
                    .find(|o| o.id == id)
                    .ok_or_else(|| invalid(format!("the request has no option {id}")))?;
                if plan(tx, &project, number, &offer.choice)? != offer.plan {
                    return Err(conflict(
                        "the cards changed since the options were attached: attach them again",
                    ));
                }
                let in_flight = runs_in_flight(tx, &project, &offer.plan)?;
                if offer.choice.runs() == Some(Runs::Wait) && !in_flight.is_empty() {
                    if request.chosen != chosen || request.decided_by != Some(actor.user_id) {
                        tx.execute(
                            "UPDATE removal_request SET chosen = ?1, decided_by = ?2
                             WHERE id = ?3",
                            params![id, actor.user_id, request.id],
                        )?;
                        emit(
                            tx,
                            now,
                            actor,
                            project.id,
                            "issue",
                            issue_id,
                            "issue.removal_waiting",
                            &json!({
                                "request_id": request.id,
                                "chosen": id,
                                "runs": in_flight,
                            }),
                        )?;
                    }
                    return latest(tx, issue_id)?.ok_or_else(|| not_found("removal request"));
                }
                for run in in_flight {
                    let outcome =
                        Outcome::new(RunStatus::Canceled).error("the card is being removed");
                    if runs::finish_run(tx, now, Some(actor.user_id), run, outcome)? {
                        stopped_runs.push(run);
                    }
                }
                carry_out(tx, now, actor, &project, number, request, &offer.plan)?;
                decision_of(offer)
            } else {
                decline.unwrap_or_default()
            };
            close(
                tx,
                now,
                actor,
                project.id,
                issue_id,
                request.id,
                chosen,
                &decision,
                &stopped_runs,
            )?;
        }
    }
    let mut request = latest(tx, issue_id)?.ok_or_else(|| not_found("removal request"))?;
    request.stopped_runs = stopped_runs;
    Ok(request)
}
