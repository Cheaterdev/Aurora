//! The evaluation of a delivered idea: a note that compares the outcome with
//! the idea's requirements, with a verdict per requirement where one is given.
//!
//! An idea can be evaluated once it is delivered (see
//! [`crate::idea_tracing::Tracing::delivered`]) or confirmed done. The owner or
//! an approver writes a note, which counts as confirmed at once. An agent may
//! only propose one, from a workflow run whose node holds the planner's right
//! ([`crate::idea_planner::RIGHT`]), and a person confirms it. A person may
//! write a new note at any time; an agent may not once the idea has a confirmed
//! one. Every note is kept and the newest is the current one.
//!
//! # Events
//!
//! Entity kind `idea`: `idea.evaluation_written` `{number, version,
//! evaluation_id, status}` and `idea.evaluation_confirmed` `{number, version,
//! evaluation_id}`.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::ideas::{self, AuthorKind, Idea, RequirementKind, Stage};
use crate::projects::{self, Rejection, conflict, invalid};
use crate::{idea_planner, workflow_limits};

/// At most this many characters in the note.
pub const MAX_NOTE_CHARS: usize = 20_000;
/// At most this many characters in the remark on one requirement.
pub const MAX_REMARK_CHARS: usize = 2_000;

/// How far the outcome meets a requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Met,
    PartlyMet,
    NotMet,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Met => "met",
            Verdict::PartlyMet => "partly_met",
            Verdict::NotMet => "not_met",
        }
    }

    pub fn parse(text: &str) -> Option<Verdict> {
        match text {
            "met" => Some(Verdict::Met),
            "partly_met" => Some(Verdict::PartlyMet),
            "not_met" => Some(Verdict::NotMet),
            _ => None,
        }
    }
}

/// The verdict on one must or should requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outcome {
    pub requirement_id: i64,
    pub verdict: Verdict,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub remark: String,
}

/// What a writer gives.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewEvaluation {
    pub note: String,
    #[serde(default)]
    pub outcomes: Vec<Outcome>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvaluationStatus {
    /// Written by an agent, waiting for a person.
    Proposed,
    Confirmed,
}

/// A stored evaluation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Evaluation {
    pub id: i64,
    /// The version of the idea when it was written.
    pub idea_version: i64,
    pub note: String,
    pub outcomes: Vec<Outcome>,
    pub status: EvaluationStatus,
    pub author_kind: AuthorKind,
    pub created: i64,
    pub created_by: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmed: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confirmed_by: Option<i64>,
}

/// Where a delivered idea stands with its evaluation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AfterDelivery {
    /// Nobody has written a note yet.
    AwaitingEvaluation,
    /// An agent's note waits for a person to confirm it.
    EvaluationProposed,
    Evaluated,
}

impl AfterDelivery {
    pub(crate) fn of(newest: Option<&Evaluation>) -> AfterDelivery {
        match newest.map(|e| e.status) {
            None => AfterDelivery::AwaitingEvaluation,
            Some(EvaluationStatus::Proposed) => AfterDelivery::EvaluationProposed,
            Some(EvaluationStatus::Confirmed) => AfterDelivery::Evaluated,
        }
    }
}

const SELECT: &str = "SELECT id, idea_version, note, outcomes_json, author_kind, created,
            created_by, confirmed, confirmed_by
     FROM idea_evaluation";

fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(Evaluation, String)> {
    let confirmed: Option<i64> = r.get(7)?;
    let evaluation = Evaluation {
        id: r.get(0)?,
        idea_version: r.get(1)?,
        note: r.get(2)?,
        outcomes: Vec::new(),
        status: if confirmed.is_some() {
            EvaluationStatus::Confirmed
        } else {
            EvaluationStatus::Proposed
        },
        author_kind: r.get(4)?,
        created: r.get(5)?,
        created_by: r.get(6)?,
        confirmed,
        confirmed_by: r.get(8)?,
    };
    Ok((evaluation, r.get(3)?))
}

fn parsed((mut evaluation, json): (Evaluation, String)) -> Result<Evaluation, StoreError> {
    evaluation.outcomes = serde_json::from_str(&json)?;
    Ok(evaluation)
}

/// The current evaluation of an idea, if it has one.
pub(crate) fn newest(conn: &Connection, idea_id: i64) -> Result<Option<Evaluation>, StoreError> {
    conn.query_row(
        &format!("{SELECT} WHERE idea_id = ?1 ORDER BY id DESC LIMIT 1"),
        [idea_id],
        row,
    )
    .optional()?
    .map(parsed)
    .transpose()
}

/// Every evaluation of the idea, the newest first.
pub fn list(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<Vec<Evaluation>, StoreError> {
    let (_, idea) = ideas::resolve(conn, project_key, number)?;
    let mut stmt = conn.prepare(&format!("{SELECT} WHERE idea_id = ?1 ORDER BY id DESC"))?;
    let rows = stmt
        .query_map([idea.id], row)?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter().map(parsed).collect()
}

fn forbidden(reason: &str) -> StoreError {
    Rejection::Forbidden(reason.to_string()).into()
}

/// An agent proposes only from a run of its own whose workflow node holds the
/// planner's right.
fn check_agent_run(
    conn: &Connection,
    actor: &Principal,
    run: Option<i64>,
) -> Result<(), StoreError> {
    let refused = || {
        forbidden(
            "an agent can propose an evaluation only from a workflow run whose node has the \
             right \"plan_ideas\"",
        )
    };
    let run = run.ok_or_else(refused)?;
    let own: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run r JOIN agent a ON a.id = r.agent_id
             WHERE r.id = ?1 AND a.user_id = ?2)",
        params![run, actor.user_id],
        |r| r.get(0),
    )?;
    let holds =
        own && workflow_limits::of_run(conn, run)?.is_some_and(|l| l.has(idea_planner::RIGHT));
    if holds { Ok(()) } else { Err(refused()) }
}

fn check_note(new: &NewEvaluation, idea: &ideas::IdeaDetail) -> Result<(), StoreError> {
    let note = &new.note;
    if note.trim().is_empty() || note.chars().count() > MAX_NOTE_CHARS {
        return Err(invalid(format!(
            "the note must be 1-{MAX_NOTE_CHARS} characters and not blank"
        )));
    }
    let mut seen = BTreeSet::new();
    for outcome in &new.outcomes {
        let id = outcome.requirement_id;
        let judged = idea
            .requirements
            .iter()
            .any(|r| r.id == id && r.kind != RequirementKind::Question);
        if !judged {
            return Err(invalid(format!(
                "requirement {id} is not a must or should requirement of this idea"
            )));
        }
        if !seen.insert(id) {
            return Err(invalid(format!(
                "requirement {id} has more than one verdict"
            )));
        }
        if outcome.remark.chars().count() > MAX_REMARK_CHARS {
            return Err(invalid(format!(
                "the remark on requirement {id} is longer than {MAX_REMARK_CHARS} characters"
            )));
        }
    }
    Ok(())
}

/// Whether the idea is far enough along to be evaluated.
pub(crate) fn evaluable(idea: &Idea, delivered: bool) -> bool {
    idea.stage == Stage::Done || (idea.stage == Stage::InDelivery && delivered)
}

/// Writes an evaluation of a delivered idea: confirmed when the owner or an
/// approver writes it, proposed when an agent does.
pub fn write(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    run: Option<i64>,
    project_key: &str,
    number: i64,
    new: NewEvaluation,
) -> Result<Evaluation, StoreError> {
    let (project, idea) = ideas::resolve(tx, project_key, number)?;
    let agent = actor.role == Role::Agent;
    if agent {
        check_agent_run(tx, actor, run)?;
    } else {
        ideas::check_approver(tx, actor, project.id)?;
    }
    let detail = ideas::get_idea(tx, project_key, number)?;
    if !evaluable(&idea, detail.tracing.delivered) {
        return Err(conflict(format!(
            "the idea can be evaluated once all its cards are finished or it is confirmed \
             done; it is in the stage {} with {} of {} cards finished",
            idea.stage.as_str(),
            detail.tracing.progress.tasks_finished,
            detail.tracing.progress.tasks
        )));
    }
    check_note(&new, &detail)?;
    if agent && newest(tx, idea.id)?.is_some_and(|e| e.status == EvaluationStatus::Confirmed) {
        return Err(conflict(
            "the idea already has a confirmed evaluation; only a person can write a new one",
        ));
    }
    let (confirmed, confirmed_by, status) = if agent {
        (None, None, EvaluationStatus::Proposed)
    } else {
        (Some(now), Some(actor.user_id), EvaluationStatus::Confirmed)
    };
    let author_kind = if agent {
        AuthorKind::Assistant
    } else {
        AuthorKind::Person
    };
    tx.execute(
        "INSERT INTO idea_evaluation (idea_id, idea_version, note, outcomes_json, author_kind,
                                     created, created_by, confirmed, confirmed_by)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            idea.id,
            idea.version,
            new.note,
            serde_json::to_string(&new.outcomes)?,
            author_kind,
            now,
            actor.user_id,
            confirmed,
            confirmed_by
        ],
    )?;
    let id = tx.last_insert_rowid();
    projects::emit(
        tx,
        now,
        actor,
        project.id,
        "idea",
        idea.id,
        "idea.evaluation_written",
        &json!({
            "number": number,
            "version": idea.version,
            "evaluation_id": id,
            "status": status,
        }),
    )?;
    newest(tx, idea.id)?.ok_or_else(|| projects::not_found("evaluation"))
}

/// Confirms the agent's proposed evaluation `evaluation_id`, which must be the
/// idea's current one. For the owner or an approver. Confirming it again
/// changes nothing.
pub fn confirm(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    evaluation_id: i64,
) -> Result<Evaluation, StoreError> {
    let (project, idea) = ideas::resolve(tx, project_key, number)?;
    ideas::check_approver(tx, actor, project.id)?;
    let current = newest(tx, idea.id)?;
    let Some(current) = current.filter(|e| e.id == evaluation_id) else {
        let exists: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM idea_evaluation WHERE id = ?1 AND idea_id = ?2)",
            [evaluation_id, idea.id],
            |r| r.get(0),
        )?;
        return Err(if exists {
            conflict("a newer evaluation of the idea has been written since")
        } else {
            projects::not_found("evaluation")
        });
    };
    if current.status == EvaluationStatus::Confirmed {
        return Ok(current);
    }
    tx.execute(
        "UPDATE idea_evaluation SET confirmed = ?1, confirmed_by = ?2 WHERE id = ?3",
        params![now, actor.user_id, evaluation_id],
    )?;
    projects::emit(
        tx,
        now,
        actor,
        project.id,
        "idea",
        idea.id,
        "idea.evaluation_confirmed",
        &json!({
            "number": number,
            "version": current.idea_version,
            "evaluation_id": evaluation_id,
        }),
    )?;
    newest(tx, idea.id)?.ok_or_else(|| projects::not_found("evaluation"))
}
