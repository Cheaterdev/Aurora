//! What planning writes on an approved idea: open questions, which move it to
//! `needs_answers` until a person has answered them, and a proposed breakdown
//! into tasks, which moves it to `breakdown_proposed`.
//!
//! Every proposal is checked (see [`crate::idea_delivery`]). One that fails
//! sends the idea back to `planning` with the reasons. Once [`MAX_ROUNDS`]
//! proposals of one version of the idea have failed or been refused, a failing
//! one stays for the owner instead. One that passes is accepted at once when the
//! idea is trusted.
//!
//! Nothing here says who the planner is: callers from outside go through
//! [`crate::idea_planner`], which checks it.

use std::collections::HashSet;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::auth::Principal;
use crate::idea_delivery;
use crate::idea_discovery::{self, Duplicate};
use crate::idea_replanning;
use crate::ideas::{
    self, Idea, IdeaDetail, MAX_REQUIREMENT_CHARS, MAX_TITLE_CHARS, NewRequirement,
    RequirementKind, Stage,
};
use crate::projects::{self, Project, conflict, invalid};

pub const MAX_QUESTIONS: usize = 20;
pub const MAX_TASKS: usize = 50;
const MAX_KEY_CHARS: usize = 40;
const MAX_REASON_CHARS: usize = 1000;
/// Failed or refused proposals of one version of an idea before the owner has to
/// act.
pub const MAX_ROUNDS: i64 = 3;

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
    /// Who does it: the name of a team, or of a person for their own team. The
    /// check refuses a task without one; proposals stored before it was asked
    /// for have none.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub team: String,
    /// What has to be finished first: keys of tasks of the breakdown, or cards
    /// of the project as `KEY-n`.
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

/// New wording for an unfinished card of the idea.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardChange {
    /// The card's number.
    pub card: i64,
    /// Without one the card keeps its title.
    #[serde(default)]
    pub title: Option<String>,
    pub goal: String,
    pub done_when: String,
    /// More to finish first, as for a task: added to the blockers the card has.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

/// An unfinished card of the idea that is no longer needed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CardRemoval {
    pub card: i64,
    pub reason: String,
}

/// `changes` and `removals` are only for an idea that has cards already. There
/// `coverage` may also name those cards, as `KEY-n`, and `tasks` are the new
/// ones.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Breakdown {
    #[serde(default)]
    pub tasks: Vec<Task>,
    #[serde(default)]
    pub coverage: Vec<Coverage>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<CardChange>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removals: Vec<CardRemoval>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Proposal {
    pub id: i64,
    /// The version of the idea the breakdown was made from.
    pub idea_version: i64,
    pub breakdown: Breakdown,
    pub created: i64,
    pub created_by: i64,
    /// What the check, or the owner refusing it, found wrong; empty when it
    /// passed.
    pub problems: Vec<String>,
    /// When its cards were made.
    pub accepted: Option<i64>,
    pub accepted_by: Option<i64>,
    /// The initiative that holds its cards.
    pub initiative: Option<i64>,
    /// Existing cards and initiatives it looks like repeating, found when it
    /// was made. They are for the person who decides and fail nothing.
    pub duplicates: Vec<Duplicate>,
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
    notify(tx, now, project.id, "idea_questions", &message)?;
    ideas::get_idea(tx, project_key, number)
}

/// Tells the owners and the project's approvers.
fn notify(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    kind: &str,
    message: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO notification (user_id, message, kind, created)
         SELECT u.id, ?1, ?2, ?3 FROM user u
         WHERE u.disabled = 0
           AND (u.role = 'owner'
                OR u.id IN (SELECT user_id FROM idea_approver WHERE project_id = ?4))
         ORDER BY u.id",
        params![message, kind, now, project_id],
    )?;
    Ok(())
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

/// The number `name` gives when it has the form `KEY-n` of a card of the
/// project.
pub(crate) fn card_number(project: &Project, name: &str) -> Option<i64> {
    let (key, number) = name.rsplit_once('-')?;
    if !key.eq_ignore_ascii_case(&project.key) || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    number.parse().ok()
}

/// The id and number of the card a dependency names as `KEY-n`, which has to be
/// a card of the project that is not archived.
pub(crate) fn dependency_card(
    conn: &Connection,
    project: &Project,
    name: &str,
) -> Result<(i64, i64), StoreError> {
    let Some(number) = card_number(project, name) else {
        let other_card = name
            .rsplit_once('-')
            .is_some_and(|(key, n)| !key.is_empty() && n.parse::<i64>().is_ok());
        return Err(invalid(if other_card {
            format!(
                "{name} is not a card of project {}: dependencies stay in the project",
                project.key
            )
        } else {
            format!("there is no task {name:?}")
        }));
    };
    let id = conn
        .query_row(
            "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2 AND archived = 0",
            [project.id, number],
            |r| r.get(0),
        )
        .optional()?
        .ok_or_else(|| invalid(format!("there is no card {}-{number}", project.key)))?;
    Ok((id, number))
}

/// Every key a breakdown names has to be one of its tasks or, in a dependency,
/// a card of the project, and every requirement one of the idea's. `cards` are
/// the idea's cards as (number, identifier); `replanning` says whether it was
/// broken down before.
fn check_shape(
    conn: &Connection,
    project: &Project,
    breakdown: &Breakdown,
    requirements: &HashSet<i64>,
    cards: &[(i64, String)],
    replanning: bool,
) -> Result<(), StoreError> {
    let least = usize::from(!replanning);
    if !(least..=MAX_TASKS).contains(&breakdown.tasks.len()) {
        return Err(invalid(format!(
            "a breakdown needs {least} to {MAX_TASKS} tasks"
        )));
    }
    if !replanning && !(breakdown.changes.is_empty() && breakdown.removals.is_empty()) {
        return Err(invalid(
            "a first breakdown has no cards to change or remove",
        ));
    }
    let mut named = HashSet::new();
    let changed = breakdown.changes.iter().map(|c| c.card);
    for card in changed.chain(breakdown.removals.iter().map(|r| r.card)) {
        if !cards.iter().any(|(number, _)| *number == card) {
            return Err(invalid(format!("card {card} is not a task of this idea")));
        }
        if !named.insert(card) {
            return Err(invalid(format!("card {card} is listed twice")));
        }
    }
    for change in &breakdown.changes {
        if let Some(title) = &change.title {
            check_text("a task title", title, MAX_TITLE_CHARS)?;
        }
        check_text("a task goal", &change.goal, MAX_REQUIREMENT_CHARS)?;
        check_text("a task done_when", &change.done_when, MAX_REQUIREMENT_CHARS)?;
    }
    for removal in &breakdown.removals {
        check_text("a removal reason", &removal.reason, MAX_REASON_CHARS)?;
    }
    let existing: HashSet<&str> = cards.iter().map(|(_, id)| id.as_str()).collect();
    let mut keys = HashSet::new();
    for task in &breakdown.tasks {
        check_text("a task key", &task.key, MAX_KEY_CHARS)?;
        if existing.contains(task.key.as_str()) || !keys.insert(task.key.as_str()) {
            return Err(invalid(format!("task key {:?} is used twice", task.key)));
        }
        // Dependencies name cards this way.
        if card_number(project, &task.key).is_some() {
            return Err(invalid(format!(
                "task key {:?} has the form of a card; name the task differently",
                task.key
            )));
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
    // What waits, as it is named in messages, and what it waits on.
    let waiting = breakdown
        .tasks
        .iter()
        .map(|t| (format!("task {:?}", t.key), None, &t.depends_on))
        .chain(breakdown.changes.iter().map(|c| {
            let name = format!("card {}-{}", project.key, c.card);
            (name, Some(c.card), &c.depends_on)
        }));
    for (name, card, depends_on) in waiting {
        let mut seen = HashSet::new();
        for key in depends_on {
            let on = if keys.contains(key.as_str()) {
                None
            } else {
                Some(dependency_card(conn, project, key)?.1)
            };
            if on.is_some() && on == card {
                return Err(invalid(format!("{name} cannot depend on itself")));
            }
            if let Some(number) = on.filter(|n| breakdown.removals.iter().any(|r| r.card == *n)) {
                return Err(invalid(format!(
                    "{name} depends on card {}-{number}, which the breakdown removes",
                    project.key
                )));
            }
            if !seen.insert(on.ok_or(key)) {
                return Err(invalid(format!("{name} names a dependency twice")));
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
            if !existing.contains(key.as_str()) {
                known(key)?;
            }
            if !seen.insert(key) {
                return Err(invalid(format!("requirement {id} names a task twice")));
            }
        }
    }
    Ok(())
}

/// How many proposals of this version of the idea failed or were refused.
fn failed_rounds(conn: &Connection, idea_id: i64, version: i64) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM idea_proposal
         WHERE idea_id = ?1 AND idea_version = ?2 AND problems_json <> '[]'",
        [idea_id, version],
        |r| r.get(0),
    )?)
}

/// Stores a breakdown of the idea as its current proposal and checks it. The
/// version of the idea does not change.
pub fn propose(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    version: i64,
    breakdown: Breakdown,
) -> Result<Proposal, StoreError> {
    let (project, idea) = ideas::resolve(tx, project_key, number)?;
    check_planning(
        &idea,
        version,
        &[Stage::Approved, Stage::Planning, Stage::BreakdownProposed],
    )?;
    if idea.stage == Stage::BreakdownProposed
        && failed_rounds(tx, idea.id, version)? >= MAX_ROUNDS
        && current_proposal(tx, project_key, number)?.is_some_and(|p| !p.problems.is_empty())
    {
        return Err(conflict(
            "planning reached its round limit; the idea waits for the owner",
        ));
    }
    let detail = ideas::get_idea(tx, project_key, number)?;
    let requirements = detail
        .requirements
        .iter()
        .filter(|r| r.kind != RequirementKind::Question)
        .map(|r| r.id)
        .collect();
    let cards: Vec<(i64, String)> = idea_delivery::cards(tx, project_key, number)?
        .into_iter()
        .filter_map(|c| {
            let number = c.issue.rsplit('-').next()?.parse().ok()?;
            Some((number, c.issue))
        })
        .collect();
    let replanning = idea_replanning::planned_version(tx, idea.id)?.is_some();
    check_shape(tx, &project, &breakdown, &requirements, &cards, replanning)?;
    let problems = idea_delivery::check(tx, now, actor, &project, &detail, &breakdown)?;
    let duplicates = idea_discovery::duplicates(tx, &project, &idea, &breakdown)?;
    tx.execute(
        "INSERT INTO idea_proposal
             (idea_id, idea_version, breakdown_json, created, created_by, problems_json,
              duplicates_json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            idea.id,
            version,
            serde_json::to_string(&breakdown)?,
            now,
            actor.user_id,
            serde_json::to_string(&problems)?,
            serde_json::to_string(&duplicates)?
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
        json!({
            "proposal_id": id,
            "breakdown": &breakdown,
            "problems": &problems,
            "duplicates": duplicates.len(),
        }),
    )?;
    let proposal = current_proposal(tx, project_key, number)?
        .ok_or_else(|| projects::not_found("proposal"))?;
    let proposed = ideas::find(tx, project.id, number)?;
    if problems.is_empty() {
        // A change to existing cards always waits for a person.
        if replanning || !is_trusted(tx, idea.id)? {
            return Ok(proposal);
        }
        idea_delivery::deliver(tx, now, actor, &project, &detail, &proposal, true)?;
        return current_proposal(tx, project_key, number)?
            .ok_or_else(|| projects::not_found("proposal"));
    }
    let round = failed_rounds(tx, idea.id, version)?;
    if round < MAX_ROUNDS {
        ideas::set_planning_stage(
            tx,
            now,
            actor,
            &proposed,
            Stage::Planning,
            "idea.breakdown_returned",
            json!({ "proposal_id": id, "problems": &problems, "round": round }),
        )?;
    } else {
        // The stage stays: the proposal and its problems are the owner's now.
        ideas::set_planning_stage(
            tx,
            now,
            actor,
            &proposed,
            Stage::BreakdownProposed,
            "idea.round_limit_reached",
            json!({ "proposal_id": id, "problems": &problems, "round": round }),
        )?;
        let message = format!(
            "Planning idea {number} of {} (\"{}\") reached its round limit after {round} \
             failed or refused proposals and waits for you.",
            project.key, idea.title
        );
        notify(tx, now, project.id, "idea_breakdown", &message)?;
    }
    Ok(proposal)
}

/// The owner's, or an approver's, refusal of the current proposal: the idea goes
/// back to `planning` with the reason.
pub fn refuse(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    proposal_id: i64,
    reason: &str,
) -> Result<Proposal, StoreError> {
    let (project, idea) = ideas::resolve(tx, project_key, number)?;
    ideas::check_approver(tx, actor, project.id)?;
    check_text("a reason", reason, MAX_REQUIREMENT_CHARS)?;
    let mut proposal = current_proposal(tx, project_key, number)?
        .filter(|p| p.id == proposal_id)
        .ok_or_else(|| conflict("this is not the current proposal of the idea"))?;
    if idea.stage != Stage::BreakdownProposed {
        return Err(conflict(format!(
            "an idea in the stage {} has no proposal to refuse",
            idea.stage.as_str()
        )));
    }
    proposal.problems.push(reason.trim().to_string());
    tx.execute(
        "UPDATE idea_proposal SET problems_json = ?1 WHERE id = ?2",
        params![serde_json::to_string(&proposal.problems)?, proposal.id],
    )?;
    ideas::set_planning_stage(
        tx,
        now,
        actor,
        &idea,
        Stage::Planning,
        "idea.breakdown_refused",
        json!({ "proposal_id": proposal.id, "problems": &proposal.problems }),
    )?;
    Ok(proposal)
}

fn is_trusted(conn: &Connection, idea_id: i64) -> Result<bool, StoreError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM idea_trust WHERE idea_id = ?1",
            [idea_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Whether proposals of the idea that pass the check are accepted at once.
pub fn auto_accept(conn: &Connection, project_key: &str, number: i64) -> Result<bool, StoreError> {
    let (_, idea) = ideas::resolve(conn, project_key, number)?;
    is_trusted(conn, idea.id)
}

/// Turns automatic acceptance of an idea on or off, for the owner and approvers.
/// It applies to proposals made from then on.
pub fn set_auto_accept(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    enabled: bool,
) -> Result<bool, StoreError> {
    let (project, idea) = ideas::resolve(tx, project_key, number)?;
    ideas::check_approver(tx, actor, project.id)?;
    let changed = if enabled {
        tx.execute(
            "INSERT OR IGNORE INTO idea_trust (idea_id, created, created_by)
             VALUES (?1, ?2, ?3)",
            [idea.id, now, actor.user_id],
        )?
    } else {
        tx.execute("DELETE FROM idea_trust WHERE idea_id = ?1", [idea.id])?
    };
    if changed > 0 {
        projects::emit(
            tx,
            now,
            actor,
            project.id,
            "idea",
            idea.id,
            "idea.auto_accept_changed",
            &json!({ "number": number, "enabled": enabled }),
        )?;
    }
    Ok(enabled)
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
            "SELECT id, idea_version, breakdown_json, created, created_by, problems_json,
                    accepted, accepted_by, initiative_id, duplicates_json
             FROM idea_proposal WHERE idea_id = ?1 ORDER BY id DESC LIMIT 1",
            [idea.id],
            |r| {
                let proposal = Proposal {
                    id: r.get(0)?,
                    idea_version: r.get(1)?,
                    breakdown: Breakdown::default(),
                    created: r.get(3)?,
                    created_by: r.get(4)?,
                    problems: Vec::new(),
                    accepted: r.get(6)?,
                    accepted_by: r.get(7)?,
                    initiative: r.get(8)?,
                    duplicates: Vec::new(),
                };
                let texts: (String, String, String) = (r.get(2)?, r.get(5)?, r.get(9)?);
                Ok((proposal, texts))
            },
        )
        .optional()?;
    let Some((mut proposal, (breakdown, problems, duplicates))) = row else {
        return Ok(None);
    };
    proposal.breakdown = serde_json::from_str(&breakdown)?;
    proposal.problems = serde_json::from_str(&problems)?;
    proposal.duplicates = serde_json::from_str(&duplicates)?;
    Ok(Some(proposal))
}
