//! What changes after an idea has been broken down: editing what it asks for
//! sends it back to planning with the difference to the planned version, and a
//! dropped idea asks what to do with the cards it leaves open.
//!
//! The difference is read from the idea's events since the version of the last
//! accepted proposal. The planner answers it with a further proposal, which a
//! person accepts as the first one.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::StoreError;
use crate::auth::Principal;
use crate::idea_planning::Breakdown;
use crate::idea_tracing::{self, CoveringTask, TaskState};
use crate::ideas::{self, Idea, IdeaDetail, Requirement, RequirementKind, Stage};
use crate::issues::{self, MoveTarget};
use crate::projects::{self, StateType, conflict, invalid};
use crate::{intake, removal};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Added,
    Changed,
    Removed,
}

/// A must or should requirement that differs from the planned version.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RequirementChange {
    pub requirement_id: i64,
    pub change: Change,
    /// As it is now; as it last was for a removed one.
    pub kind: RequirementKind,
    pub text: String,
    /// As it was planned; only for a changed one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub was_kind: Option<RequirementKind>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub was_text: Option<String>,
}

/// A card that covers a changed or removed requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AffectedTask {
    /// `KEY-n`.
    pub issue: String,
    pub number: i64,
    pub title: String,
    pub state: TaskState,
    pub requirements: Vec<i64>,
}

/// How the idea differs from the version its cards were planned from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Difference {
    pub from_version: i64,
    pub to_version: i64,
    /// The title or the text of the idea changed.
    pub text_changed: bool,
    pub requirements: Vec<RequirementChange>,
    pub affected: Vec<AffectedTask>,
}

/// The version of the last accepted proposal; `None` before the first one.
pub(crate) fn planned_version(conn: &Connection, idea_id: i64) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT idea_version FROM idea_proposal
             WHERE idea_id = ?1 AND accepted IS NOT NULL ORDER BY id DESC LIMIT 1",
            [idea_id],
            |row| row.get(0),
        )
        .optional()?)
}

/// Sends an idea in delivery back to planning. Called after an edit of what the
/// idea asks for.
pub(crate) fn reopen(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    number: i64,
) -> Result<(), StoreError> {
    let idea = ideas::find(tx, project_id, number)?;
    if idea.stage != Stage::InDelivery {
        return Ok(());
    }
    let planned = planned_version(tx, idea.id)?;
    ideas::set_planning_stage(
        tx,
        now,
        actor,
        &idea,
        Stage::Planning,
        "idea.replanning_opened",
        json!({ "planned_version": planned }),
    )
}

/// What a requirement was when it was planned, as far as it has changed.
#[derive(Default)]
struct Before {
    added: bool,
    kind: Option<RequirementKind>,
    text: Option<String>,
}

fn field<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, StoreError> {
    Ok(T::deserialize(value)?)
}

pub(crate) fn difference(
    conn: &Connection,
    idea: &Idea,
    requirements: &[Requirement],
    cards: &[(i64, CoveringTask)],
) -> Result<Option<Difference>, StoreError> {
    let Some(from_version) = planned_version(conn, idea.id)?.filter(|v| *v != idea.version) else {
        return Ok(None);
    };
    let mut stmt = conn.prepare(
        "SELECT kind, payload_json FROM event
         WHERE entity_kind = 'idea' AND entity_id = ?1 ORDER BY id",
    )?;
    let mut rows = stmt.query([idea.id])?;
    let mut text_changed = false;
    let mut before: BTreeMap<i64, Before> = BTreeMap::new();
    let mut changes = Vec::new();
    while let Some(row) = rows.next()? {
        let kind: String = row.get(0)?;
        let payload: Value = serde_json::from_str(&row.get::<_, String>(1)?)?;
        if payload["version"]
            .as_i64()
            .is_none_or(|v| v <= from_version)
        {
            continue;
        }
        if kind == "idea.updated" {
            text_changed = true;
            continue;
        }
        let Some(id) = payload["requirement_id"].as_i64() else {
            continue;
        };
        match kind.as_str() {
            "idea.requirement_added" => before.entry(id).or_default().added = true,
            "idea.requirement_updated" => {
                let changes = &payload["changes"];
                if changes.get("kind").is_none() && changes.get("text").is_none() {
                    continue;
                }
                let entry = before.entry(id).or_default();
                if entry.kind.is_none() && changes.get("kind").is_some() {
                    entry.kind = Some(field(&changes["kind"]["from"])?);
                }
                if entry.text.is_none() && changes.get("text").is_some() {
                    entry.text = Some(field(&changes["text"]["from"])?);
                }
            }
            // Closed here, since a later requirement may get the same id.
            "idea.requirement_removed" => {
                let was = before.remove(&id).unwrap_or_default();
                if !was.added {
                    changes.push(RequirementChange {
                        requirement_id: id,
                        change: Change::Removed,
                        kind: match was.kind {
                            Some(kind) => kind,
                            None => field(&payload["kind"])?,
                        },
                        text: match was.text {
                            Some(text) => text,
                            None => field(&payload["text"])?,
                        },
                        was_kind: None,
                        was_text: None,
                    });
                }
            }
            _ => {}
        }
    }

    for (id, was) in before {
        let Some(now) = requirements.iter().find(|r| r.id == id) else {
            continue;
        };
        let mut change = RequirementChange {
            requirement_id: id,
            change: Change::Added,
            kind: now.kind,
            text: now.text.clone(),
            was_kind: None,
            was_text: None,
        };
        if !was.added {
            let was_kind = was.kind.unwrap_or(now.kind);
            let was_text = was.text.unwrap_or_else(|| now.text.clone());
            if was_kind == now.kind && was_text == now.text {
                continue;
            }
            change.change = Change::Changed;
            change.was_kind = Some(was_kind);
            change.was_text = Some(was_text);
        }
        changes.push(change);
    }
    let question = |kind| kind == RequirementKind::Question;
    changes.retain(|c| !(question(c.kind) && c.was_kind.is_none_or(question)));
    // Stable, so a removed requirement stays ahead of a new one with its id.
    changes.sort_by_key(|c| c.requirement_id);

    let mut covered: BTreeMap<i64, BTreeSet<i64>> = BTreeMap::new();
    let touched: BTreeSet<i64> = changes
        .iter()
        .filter(|c| c.change != Change::Added)
        .map(|c| c.requirement_id)
        .collect();
    let mut links =
        conn.prepare("SELECT requirement_id FROM idea_card_requirement WHERE issue_id = ?1")?;
    for (issue_id, _) in cards {
        for requirement in links.query_map([issue_id], |row| row.get::<_, i64>(0))? {
            let requirement = requirement?;
            if touched.contains(&requirement) {
                covered.entry(*issue_id).or_default().insert(requirement);
            }
        }
    }
    // The links of a removed requirement went with it; the accepted proposals
    // still name the cards that covered it.
    for (breakdown, proposal_id) in accepted(conn, idea.id)? {
        for entry in &breakdown.coverage {
            if !touched.contains(&entry.requirement_id) {
                continue;
            }
            for key in &entry.tasks {
                let made: Option<i64> = conn
                    .query_row(
                        "SELECT c.issue_id FROM idea_card c
                         JOIN issue i ON i.id = c.issue_id
                         JOIN project p ON p.id = i.project_id
                         WHERE c.idea_id = ?1
                           AND ((c.proposal_id = ?2 AND c.task_key = ?3)
                                OR p.key || '-' || i.number = ?3)",
                        params![idea.id, proposal_id, key],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(issue_id) = made {
                    covered
                        .entry(issue_id)
                        .or_default()
                        .insert(entry.requirement_id);
                }
            }
        }
    }
    let affected = cards
        .iter()
        .filter(|(_, task)| task.state != TaskState::OutOfPlan)
        .filter_map(|(issue_id, task)| {
            covered.get(issue_id).map(|ids| AffectedTask {
                issue: task.issue.clone(),
                number: task.number,
                title: task.title.clone(),
                state: task.state,
                requirements: ids.iter().copied().collect(),
            })
        })
        .collect();
    Ok(Some(Difference {
        from_version,
        to_version: idea.version,
        text_changed,
        requirements: changes,
        affected,
    }))
}

fn accepted(conn: &Connection, idea_id: i64) -> Result<Vec<(Breakdown, i64)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT breakdown_json, id FROM idea_proposal
         WHERE idea_id = ?1 AND accepted IS NOT NULL ORDER BY id",
    )?;
    let mut rows = stmt.query([idea_id])?;
    let mut all = Vec::new();
    while let Some(row) = rows.next()? {
        let breakdown = serde_json::from_str(&row.get::<_, String>(0)?)?;
        all.push((breakdown, row.get(1)?));
    }
    Ok(all)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OpenChoice {
    /// Leave the cards as they are.
    Keep,
    /// Move them to a backlog column.
    Park,
    /// Ask the removal gate to cancel them.
    Remove,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenTasks {
    pub choice: OpenChoice,
    /// Numbers of the cards the choice is for; all undecided ones without it.
    pub tasks: Option<Vec<i64>>,
}

/// The numbers of the cards of a dropped idea a choice was already made for.
pub(crate) fn decided(conn: &Connection, idea_id: i64) -> Result<BTreeSet<i64>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT payload_json FROM event
         WHERE entity_kind = 'idea' AND entity_id = ?1 AND kind = 'idea.open_tasks_decided'",
    )?;
    let mut rows = stmt.query([idea_id])?;
    let mut numbers = BTreeSet::new();
    while let Some(row) = rows.next()? {
        let payload: Value = serde_json::from_str(&row.get::<_, String>(0)?)?;
        if let Some(list) = payload["tasks"].as_array() {
            numbers.extend(list.iter().filter_map(Value::as_i64));
        }
    }
    Ok(numbers)
}

/// An approver's answer to what happens with the open cards of a dropped idea.
/// Cards that have an answer already are left alone.
pub fn decide_open_tasks(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    wanted: OpenTasks,
) -> Result<IdeaDetail, StoreError> {
    let (project, idea) = ideas::resolve(tx, project_key, number)?;
    ideas::check_approver(tx, actor, project.id)?;
    if idea.stage != Stage::Dropped {
        return Err(conflict("only a dropped idea asks about its open tasks"));
    }
    let open = ideas::get_idea(tx, project_key, number)?.tracing.open_tasks;
    let numbers: Vec<i64> = open.iter().map(|t| t.number).collect();
    let chosen = match wanted.tasks {
        Some(listed) => {
            let ours = idea_tracing::cards_of(tx, idea.id)?;
            if let Some(stray) = listed
                .iter()
                .find(|n| !ours.iter().any(|(_, task)| task.number == **n))
            {
                return Err(invalid(format!("card {stray} is not a task of this idea")));
            }
            numbers.into_iter().filter(|n| listed.contains(n)).collect()
        }
        None => numbers,
    };
    if chosen.is_empty() {
        return ideas::get_idea(tx, project_key, number);
    }
    for &card in &chosen {
        match wanted.choice {
            OpenChoice::Keep => {}
            OpenChoice::Park => {
                let intake_column = intake::settings_of(tx, project.id)?.wanted_column_id;
                let column_id = projects::list_columns(tx, project_key)?
                    .into_iter()
                    .find(|c| c.state_type == StateType::Backlog && Some(c.id) != intake_column)
                    .map(|c| c.id)
                    .ok_or_else(|| invalid("the project has no backlog column to park in"))?;
                let target = MoveTarget {
                    column_id,
                    before: None,
                    after: None,
                    position: None,
                    skip_reason: None,
                };
                issues::move_issue(tx, now, actor, project_key, card, target)?;
            }
            OpenChoice::Remove => {
                let issue_id = issues::get_issue(tx, project_key, card)?.issue.id;
                let reason = format!("Idea {number} (\"{}\") was dropped.", idea.title);
                removal::ask(tx, now, actor, project.id, issue_id, &reason)?;
            }
        }
    }
    ideas::set_planning_stage(
        tx,
        now,
        actor,
        &idea,
        Stage::Dropped,
        "idea.open_tasks_decided",
        json!({ "choice": wanted.choice, "tasks": chosen }),
    )?;
    ideas::get_idea(tx, project_key, number)
}
