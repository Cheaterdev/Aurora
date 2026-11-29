//! What planning writes on an approved idea: open questions, which move it to
//! `needs_answers` until a person has answered them, and a proposed breakdown
//! into tasks, which moves it to `breakdown_proposed`.
//!
//! Nothing here says who the planner is: whoever exposes [`ask`] and
//! [`propose`] has to check that. A proposal is stored as made; only its shape
//! is checked, not whether it covers the idea.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::auth::Principal;
use crate::ideas::{
    self, Idea, IdeaDetail, MAX_REQUIREMENT_CHARS, MAX_TITLE_CHARS, NewRequirement,
    RequirementKind, Stage,
};
use crate::projects::{conflict, invalid};

pub const MAX_QUESTIONS: usize = 20;
pub const MAX_TASKS: usize = 50;
const MAX_KEY_CHARS: usize = 40;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Size {
    Small,
    Medium,
    Large,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Task {
    /// Names the task inside its breakdown.
    pub key: String,
    pub title: String,
    pub goal: String,
    pub done_when: String,
    pub size: Size,
    /// Keys of the tasks that have to be finished first.
    #[serde(default)]
    pub depends_on: Vec<String>,
}

/// The tasks that cover one requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Coverage {
    pub requirement_id: i64,
    pub tasks: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Breakdown {
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub coverage: Vec<Coverage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Proposal {
    pub id: i64,
    /// The version of the idea the breakdown was made from.
    pub idea_version: i64,
    pub breakdown: Breakdown,
    pub created: i64,
    pub created_by: i64,
}

/// Refuses planning work on an idea that is not being planned, or that changed
/// after the planner read it.
fn check_planning(idea: &Idea, version: i64, stages: &[Stage]) -> Result<(), StoreError> {
    if !stages.contains(&idea.stage) {
        return Err(conflict(format!(
            "planning cannot do this while the idea is in the stage {}",
            idea.stage.as_str()
        )));
    }
    if version != idea.version {
        return Err(conflict(format!(
            "the idea is at version {}, not {version}",
            idea.version
        )));
    }
    if idea.stage == Stage::Approved && idea.approved_version != Some(idea.version) {
        return Err(conflict("the idea was edited after it was approved"));
    }
    Ok(())
}

/// Adds the questions to the idea as open requirements, moves it to
/// `needs_answers` and tells the owner and the project's approvers.
pub fn ask(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    version: i64,
    questions: &[String],
) -> Result<IdeaDetail, StoreError> {
    let (project, idea) = ideas::resolve(tx, project_key, number)?;
    check_planning(
        &idea,
        version,
        &[Stage::Approved, Stage::Planning, Stage::NeedsAnswers],
    )?;
    if !(1..=MAX_QUESTIONS).contains(&questions.len()) {
        return Err(invalid(format!("ask 1 to {MAX_QUESTIONS} questions")));
    }
    let mut ids = Vec::new();
    for text in questions {
        let new = NewRequirement {
            text: text.clone(),
            kind: RequirementKind::Question,
            status: None,
        };
        ids.push(ideas::insert_requirement(tx, now, actor, &idea, new)?);
    }
    let idea = ideas::find(tx, project.id, number)?;
    ideas::set_planning_stage(
        tx,
        now,
        actor,
        &idea,
        Stage::NeedsAnswers,
        "idea.questions_asked",
        json!({ "requirement_ids": ids }),
    )?;
    let message = format!(
        "Planning idea {number} of {} (\"{}\") needs answers: {} new question(s).",
        project.key,
        idea.title,
        ids.len()
    );
    tx.execute(
        "INSERT INTO notification (user_id, message, kind, created)
         SELECT u.id, ?1, 'idea_questions', ?2 FROM user u
         WHERE u.disabled = 0
           AND (u.role = 'owner'
                OR u.id IN (SELECT user_id FROM idea_approver WHERE project_id = ?3))
         ORDER BY u.id",
        params![message, now, project.id],
    )?;
    ideas::get_idea(tx, project_key, number)
}

/// Sends an idea that waits for answers back to planning once none of its
/// questions is open. Called after every change to a requirement.
pub(crate) fn resume_when_answered(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    number: i64,
) -> Result<(), StoreError> {
    let idea = ideas::find(tx, project_id, number)?;
    if idea.stage != Stage::NeedsAnswers {
        return Ok(());
    }
    let open = tx
        .query_row(
            "SELECT 1 FROM idea_requirement
             WHERE idea_id = ?1 AND kind = 'question' AND status = 'open' LIMIT 1",
            [idea.id],
            |_| Ok(()),
        )
        .optional()?;
    if open.is_some() {
        return Ok(());
    }
    ideas::set_planning_stage(
        tx,
        now,
        actor,
        &idea,
        Stage::Planning,
        "idea.answered",
        json!({}),
    )
}

fn check_text(what: &str, text: &str, max: usize) -> Result<(), StoreError> {
    if !text.trim().is_empty() && text.chars().count() <= max {
        Ok(())
    } else {
        Err(invalid(format!(
            "{what} must be 1-{max} characters and not blank"
        )))
    }
}

/// Every key a breakdown names has to be one of its tasks, and every
/// requirement one of the idea's.
fn check_shape(breakdown: &Breakdown, requirements: &HashSet<i64>) -> Result<(), StoreError> {
    if !(1..=MAX_TASKS).contains(&breakdown.tasks.len()) {
        return Err(invalid(format!("a breakdown needs 1 to {MAX_TASKS} tasks")));
    }
    let mut keys = HashSet::new();
    for task in &breakdown.tasks {
        check_text("a task key", &task.key, MAX_KEY_CHARS)?;
        if !keys.insert(task.key.as_str()) {
            return Err(invalid(format!("task key {:?} is used twice", task.key)));
        }
        check_text("a task title", &task.title, MAX_TITLE_CHARS)?;
        check_text("a task goal", &task.goal, MAX_REQUIREMENT_CHARS)?;
        check_text("a task done_when", &task.done_when, MAX_REQUIREMENT_CHARS)?;
    }
    let known = |key: &String| {
        if keys.contains(key.as_str()) {
            Ok(())
        } else {
            Err(invalid(format!("there is no task {key:?}")))
        }
    };
    for task in &breakdown.tasks {
        let mut seen = HashSet::new();
        for key in &task.depends_on {
            known(key)?;
            if !seen.insert(key) {
                return Err(invalid(format!(
                    "task {:?} names a dependency twice",
                    task.key
                )));
            }
        }
    }
    let mut covered = HashSet::new();
    for entry in &breakdown.coverage {
        let id = entry.requirement_id;
        if !requirements.contains(&id) {
            return Err(invalid(format!(
                "requirement {id} is not a must or should requirement of the idea"
            )));
        }
        if !covered.insert(id) {
            return Err(invalid(format!("requirement {id} is listed twice")));
        }
        let mut seen = HashSet::new();
        for key in &entry.tasks {
            known(key)?;
            if !seen.insert(key) {
                return Err(invalid(format!("requirement {id} names a task twice")));
            }
        }
    }
    Ok(())
}

/// Stores a breakdown of the idea as its current proposal. The version of the
/// idea does not change.
pub fn propose(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    version: i64,
    breakdown: Breakdown,
) -> Result<Proposal, StoreError> {
    let (_, idea) = ideas::resolve(tx, project_key, number)?;
    check_planning(
        &idea,
        version,
        &[Stage::Approved, Stage::Planning, Stage::BreakdownProposed],
    )?;
    let requirements = ideas::get_idea(tx, project_key, number)?
        .requirements
        .iter()
        .filter(|r| r.kind != RequirementKind::Question)
        .map(|r| r.id)
        .collect();
    check_shape(&breakdown, &requirements)?;
    tx.execute(
        "INSERT INTO idea_proposal (idea_id, idea_version, breakdown_json, created, created_by)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            idea.id,
            version,
            serde_json::to_string(&breakdown)?,
            now,
            actor.user_id
        ],
    )?;
    let id = tx.last_insert_rowid();
    ideas::set_planning_stage(
        tx,
        now,
        actor,
        &idea,
        Stage::BreakdownProposed,
        "idea.breakdown_proposed",
        json!({ "proposal_id": id, "breakdown": &breakdown }),
    )?;
    Ok(Proposal {
        id,
        idea_version: version,
        breakdown,
        created: now,
        created_by: actor.user_id,
    })
}

/// The newest proposal of the idea, if planning has made one.
pub fn current_proposal(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<Option<Proposal>, StoreError> {
    let (_, idea) = ideas::resolve(conn, project_key, number)?;
    let row = conn
        .query_row(
            "SELECT id, idea_version, breakdown_json, created, created_by
             FROM idea_proposal WHERE idea_id = ?1 ORDER BY id DESC LIMIT 1",
            [idea.id],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get::<_, String>(2)?,
                    r.get(3)?,
                    r.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((id, idea_version, json, created, created_by)) = row else {
        return Ok(None);
    };
    Ok(Some(Proposal {
        id,
        idea_version,
        breakdown: serde_json::from_str(&json)?,
        created,
        created_by,
    }))
}
