//! Tracing between an idea and its cards, in both directions: the cards that
//! cover each requirement and where they stand, the requirements a card serves,
//! and from these the idea's progress and whether it is offered as done.
//!
//! Everything here is read from the current links and columns, so nothing has to
//! be kept up to date when a card moves.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, params};
use serde::Serialize;

use crate::StoreError;
use crate::idea_evaluation::{self, AfterDelivery, Evaluation};
use crate::idea_replanning::{self, Difference};
use crate::ideas::{Idea, Requirement, RequirementKind, Stage};
use crate::projects::StateType;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Open,
    /// In a completed column, archived or not.
    Finished,
    /// Canceled, or archived before it was completed: it covers nothing.
    OutOfPlan,
}

impl TaskState {
    fn of(state: StateType, archived: bool) -> TaskState {
        match state {
            StateType::Completed => TaskState::Finished,
            StateType::Canceled => TaskState::OutOfPlan,
            _ if archived => TaskState::OutOfPlan,
            _ => TaskState::Open,
        }
    }
}

/// A card that covers a requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CoveringTask {
    /// `KEY-n`.
    pub issue: String,
    pub number: i64,
    pub title: String,
    /// The name of the card's column.
    pub column: String,
    pub state: TaskState,
    /// The version of the idea the card was planned from.
    pub idea_version: i64,
}

/// One must or should requirement and the cards linked to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RequirementCoverage {
    pub requirement_id: i64,
    pub tasks: Vec<CoveringTask>,
    /// At least one of the cards is still in the plan.
    pub covered: bool,
    /// Covered, and every card of it that is still in the plan is finished.
    pub finished: bool,
}

/// Counts over the must and should requirements and over the idea's cards that
/// are still in the plan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub requirements: usize,
    pub covered: usize,
    pub finished: usize,
    pub must: usize,
    pub must_finished: usize,
    pub tasks: usize,
    pub tasks_finished: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Tracing {
    /// In the order of the requirements; questions have none.
    pub coverage: Vec<RequirementCoverage>,
    pub progress: Progress,
    /// Every must requirement is covered by finished cards, so a person may
    /// confirm the idea done. Without a must requirement every card has to be
    /// finished.
    pub offered_done: bool,
    /// The idea has cards and every one still in the plan is finished.
    pub delivered: bool,
    /// Where the idea stands with its evaluation, once it can be evaluated:
    /// delivered while in delivery, or confirmed done.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_delivery: Option<AfterDelivery>,
    /// The idea's current evaluation note.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evaluation: Option<Evaluation>,
    /// What changed since the version the cards were planned from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub difference: Option<Difference>,
    /// The unfinished cards of a dropped idea that nobody has said yet what
    /// happens to.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub open_tasks: Vec<CoveringTask>,
}

/// A requirement a card serves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Served {
    /// The idea's number in the card's project.
    pub idea: i64,
    pub idea_title: String,
    pub idea_stage: Stage,
    /// The version of the idea the card was planned from.
    pub idea_version: i64,
    pub requirement_id: i64,
    pub kind: RequirementKind,
    pub text: String,
}

/// The cards made from the idea with their ids, by number.
pub(crate) fn cards_of(
    conn: &Connection,
    idea_id: i64,
) -> Result<Vec<(i64, CoveringTask)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT i.id, p.key, i.number, i.title, col.name, col.state_type, i.archived,
                c.idea_version
         FROM idea_card c
         JOIN issue i ON i.id = c.issue_id
         JOIN project p ON p.id = i.project_id
         JOIN \"column\" col ON col.id = i.column_id
         WHERE c.idea_id = ?1 ORDER BY i.number",
    )?;
    let cards = stmt
        .query_map([idea_id], |row| {
            let key: String = row.get(1)?;
            let number: i64 = row.get(2)?;
            let task = CoveringTask {
                issue: format!("{key}-{number}"),
                number,
                title: row.get(3)?,
                column: row.get(4)?,
                state: TaskState::of(row.get(5)?, row.get(6)?),
                idea_version: row.get(7)?,
            };
            Ok((row.get::<_, i64>(0)?, task))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(cards)
}

pub(crate) fn trace(
    conn: &Connection,
    idea: &Idea,
    requirements: &[Requirement],
) -> Result<Tracing, StoreError> {
    let cards = cards_of(conn, idea.id)?;
    let mut links = conn.prepare(
        "SELECT 1 FROM idea_card_requirement WHERE issue_id = ?1 AND requirement_id = ?2",
    )?;
    let mut tracing = Tracing::default();
    let progress = &mut tracing.progress;
    for (_, task) in &cards {
        progress.tasks += usize::from(task.state != TaskState::OutOfPlan);
        progress.tasks_finished += usize::from(task.state == TaskState::Finished);
    }
    for requirement in requirements {
        if requirement.kind == RequirementKind::Question {
            continue;
        }
        let mut tasks = Vec::new();
        for (issue_id, task) in &cards {
            if links.exists(params![issue_id, requirement.id])? {
                tasks.push(task.clone());
            }
        }
        let covered = tasks.iter().any(|t| t.state != TaskState::OutOfPlan);
        let finished = covered && tasks.iter().all(|t| t.state != TaskState::Open);
        progress.requirements += 1;
        progress.covered += usize::from(covered);
        progress.finished += usize::from(finished);
        if requirement.kind == RequirementKind::Must {
            progress.must += 1;
            progress.must_finished += usize::from(finished);
        }
        tracing.coverage.push(RequirementCoverage {
            requirement_id: requirement.id,
            tasks,
            covered,
            finished,
        });
    }
    tracing.offered_done = idea.stage == Stage::InDelivery
        && progress.tasks_finished > 0
        && progress.must_finished == progress.must
        && (progress.must > 0 || progress.tasks_finished == progress.tasks);
    tracing.delivered = progress.tasks > 0 && progress.tasks_finished == progress.tasks;
    tracing.evaluation = idea_evaluation::newest(conn, idea.id)?;
    tracing.after_delivery = idea_evaluation::evaluable(idea, tracing.delivered)
        .then(|| AfterDelivery::of(tracing.evaluation.as_ref()));
    tracing.difference = idea_replanning::difference(conn, idea, requirements, &cards)?;
    if idea.stage == Stage::Dropped {
        let decided = idea_replanning::decided(conn, idea.id)?;
        tracing.open_tasks = cards
            .into_iter()
            .map(|(_, task)| task)
            .filter(|t| t.state == TaskState::Open && !decided.contains(&t.number))
            .collect();
    }
    Ok(tracing)
}

/// What to say about each requirement that would have no card left in the plan
/// without the cards numbered in `gone`. Dropped ideas ask for nothing.
pub(crate) fn uncovered(
    conn: &Connection,
    project_id: i64,
    gone: &BTreeSet<i64>,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT i.number, q.id, q.kind, q.text, s.number, col.state_type, s.archived
         FROM idea_card_requirement r
         JOIN idea_requirement q ON q.id = r.requirement_id
         JOIN idea i ON i.id = q.idea_id
         JOIN issue s ON s.id = r.issue_id
         JOIN \"column\" col ON col.id = s.column_id
         WHERE i.project_id = ?1 AND i.stage <> ?2 AND q.kind <> ?3
         ORDER BY i.number, q.position, q.id, s.number",
    )?;
    let mut rows = stmt.query(params![
        project_id,
        Stage::Dropped,
        RequirementKind::Question
    ])?;
    // Per requirement: what to say, whether it loses a card, whether one stays.
    let mut found: BTreeMap<(i64, i64), (String, bool, bool)> = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let idea: i64 = row.get(0)?;
        let id: i64 = row.get(1)?;
        let kind = match row.get(2)? {
            RequirementKind::Must => "must",
            _ => "should",
        };
        let text: String = row.get::<_, String>(3)?.chars().take(200).collect();
        if TaskState::of(row.get(5)?, row.get(6)?) == TaskState::OutOfPlan {
            continue;
        }
        let entry = found.entry((idea, id)).or_insert_with(|| {
            let said =
                format!("leaves {kind} requirement {id} of idea {idea} (\"{text}\") uncovered");
            (said, false, false)
        });
        if gone.contains(&row.get(4)?) {
            entry.1 = true;
        } else {
            entry.2 = true;
        }
    }
    Ok(found
        .into_values()
        .filter(|(_, loses, stays)| *loses && !*stays)
        .map(|(said, ..)| said)
        .collect())
}

/// The requirements the card serves, by idea and then in the idea's order.
pub(crate) fn served(conn: &Connection, issue_id: i64) -> Result<Vec<Served>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT i.number, i.title, i.stage, c.idea_version, q.id, q.kind, q.text
         FROM idea_card_requirement r
         JOIN idea_card c ON c.issue_id = r.issue_id
         JOIN idea i ON i.id = c.idea_id
         JOIN idea_requirement q ON q.id = r.requirement_id
         WHERE r.issue_id = ?1 AND q.kind <> ?2
         ORDER BY i.number, q.position, q.id",
    )?;
    let rows = stmt.query_map(params![issue_id, RequirementKind::Question], |row| {
        Ok(Served {
            idea: row.get(0)?,
            idea_title: row.get(1)?,
            idea_stage: row.get(2)?,
            idea_version: row.get(3)?,
            requirement_id: row.get(4)?,
            kind: row.get(5)?,
            text: row.get(6)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}
