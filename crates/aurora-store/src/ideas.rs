//! Ideas: free-form items of one project, kept apart from issues, each with its
//! own requirements, links to other ideas and attached documents.
//!
//! An idea is an initiative: its text, requirements, links, documents and
//! version are the initiative's, and `idea_record` holds only what an idea
//! adds to it (the number, the exact stage, the author). `idea`,
//! `idea_requirement`, `idea_link` and `idea_document` are views for reading.
//! A write changes the initiative and appends both events.
//!
//! Plain functions over a transaction (writes) or a connection (reads), like
//! [`crate::issues`]. An idea is addressed by project key and number. Every
//! write appends its event in the same transaction, and a write that changes
//! nothing appends none.
//!
//! Writes made through the initiative (or a document's links) come here too, so
//! the rules below hold from both sides.
//!
//! The version rises with every change of the title, the text or a requirement.
//! Links and documents leave it alone.
//!
//! # Who may do what
//!
//! Decided here, so the API, the tools and the pages share one rule. Anyone
//! who may write creates ideas, edits them while they are a draft or proposed,
//! and moves them between those two stages. After that only people edit. Only
//! the owner, or a person the owner made an approver of the project, approves,
//! drops or confirms done; an agent never does. The planning stages are not
//! set by request: see [`crate::idea_planning`].

use std::collections::HashMap;

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::documents::LinkedDocument;
use crate::idea_planner::PlannerAttention;
use crate::idea_tracing::{self, Tracing};
use crate::initiative_content;
use crate::initiatives::{self, Initiative, InitiativeStatus};
use crate::projects::{
    Project, Rejection, conflict, emit, get_project, invalid, not_found, refusal,
};

pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_BODY_CHARS: usize = 100_000;
pub const MAX_REQUIREMENT_CHARS: usize = 20_000;

/// An enum stored and serialized as the given words.
macro_rules! words {
    ($(#[$doc:meta])* $name:ident, $what:literal, { $($variant:ident => $word:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name {
            $($variant),+
        }

        impl $name {
            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$variant => $word),+
                }
            }

            pub fn parse(text: &str) -> Option<$name> {
                match text {
                    $($word => Some($name::$variant),)+
                    _ => None,
                }
            }
        }

        impl ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                self.as_str().to_sql()
            }
        }

        impl FromSql for $name {
            fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                let text = value.as_str()?;
                $name::parse(text)
                    .ok_or_else(|| FromSqlError::Other(format!("{} {text}", $what).into()))
            }
        }
    };
}

words!(Stage, "idea stage", {
    Draft => "draft",
    Proposed => "proposed",
    Approved => "approved",
    Planning => "planning",
    NeedsAnswers => "needs_answers",
    BreakdownProposed => "breakdown_proposed",
    InDelivery => "in_delivery",
    Done => "done",
    Dropped => "dropped",
});

words!(AuthorKind, "author kind", {
    Person => "person",
    Assistant => "assistant",
});

words!(RequirementKind, "requirement kind", {
    Must => "must",
    Should => "should",
    Question => "question",
});

words!(RequirementStatus, "requirement status", {
    Open => "open",
    Answered => "answered",
    Covered => "covered",
});

words!(
    /// Read from the first idea to the second: "1 depends on 2".
    LinkKind, "idea link kind", {
    DependsOn => "depends_on",
    PartOf => "part_of",
    ConflictsWith => "conflicts_with",
    Refines => "refines",
});

impl LinkKind {
    pub fn forbids_cycles(self) -> bool {
        matches!(self, LinkKind::DependsOn | LinkKind::PartOf)
    }

    /// Both directions say the same thing.
    pub fn is_symmetric(self) -> bool {
        self == LinkKind::ConflictsWith
    }
}

impl AuthorKind {
    pub(crate) fn of(actor: &Principal) -> AuthorKind {
        if actor.role == Role::Agent {
            AuthorKind::Assistant
        } else {
            AuthorKind::Person
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Idea {
    pub id: i64,
    pub project_id: i64,
    pub number: i64,
    pub title: String,
    pub body: String,
    pub stage: Stage,
    pub version: i64,
    /// The version that was approved, if one was.
    pub approved_version: Option<i64>,
    pub author_id: i64,
    pub author_kind: AuthorKind,
    pub created: i64,
    pub updated: i64,
    /// Set while the idea waits for its planner and the last planner run ended
    /// without asking or proposing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planner_attention: Option<PlannerAttention>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Requirement {
    pub id: i64,
    pub text: String,
    pub kind: RequirementKind,
    pub status: RequirementStatus,
    pub author_id: i64,
    pub author_kind: AuthorKind,
    pub created: i64,
    pub updated: i64,
}

/// A link as stored; the numbers are idea numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IdeaLink {
    pub id: i64,
    pub kind: LinkKind,
    pub from: i64,
    pub to: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IdeaDetail {
    #[serde(flatten)]
    pub idea: Idea,
    /// In the order people gave them; a new one goes last.
    pub requirements: Vec<Requirement>,
    /// Links from and to this idea.
    pub links: Vec<IdeaLink>,
    /// The attached documents that are not archived.
    pub documents: Vec<LinkedDocument>,
    /// The cards that cover each requirement, the progress and the done offer.
    #[serde(flatten)]
    pub tracing: Tracing,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewIdea {
    pub title: String,
    pub body: Option<String>,
}

/// Only the fields that are present change.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdeaPatch {
    pub title: Option<String>,
    pub body: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewRequirement {
    pub text: String,
    pub kind: RequirementKind,
    /// Defaults to `open`.
    pub status: Option<RequirementStatus>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RequirementPatch {
    pub text: Option<String>,
    pub kind: Option<RequirementKind>,
    pub status: Option<RequirementStatus>,
}

// The planner's attention shows only while the idea waits for its planner, the
// same test as `idea_planner::waiting`.
const SELECT: &str = "SELECT idea.id, project_id, number, title, body, stage, version,
            approved_version, author_id, author_kind, idea.created, updated,
            pa.run_id, pa.outcome, pa.reason, pa.created
     FROM idea LEFT JOIN idea_planner_attention pa ON pa.idea_id = idea.id
          AND (idea.stage = 'planning'
               OR (idea.stage = 'approved' AND idea.approved_version = idea.version))";

fn idea_row(row: &Row<'_>) -> rusqlite::Result<Idea> {
    Ok(Idea {
        id: row.get(0)?,
        project_id: row.get(1)?,
        number: row.get(2)?,
        title: row.get(3)?,
        body: row.get(4)?,
        stage: row.get(5)?,
        version: row.get(6)?,
        approved_version: row.get(7)?,
        author_id: row.get(8)?,
        author_kind: row.get(9)?,
        created: row.get(10)?,
        updated: row.get(11)?,
        planner_attention: match row.get::<_, Option<i64>>(12)? {
            Some(run_id) => Some(PlannerAttention {
                run_id,
                outcome: row.get(13)?,
                reason: row.get(14)?,
                at: row.get(15)?,
            }),
            None => None,
        },
    })
}

const REQUIREMENT_SELECT: &str =
    "SELECT id, text, kind, status, author_id, author_kind, created, updated
     FROM idea_requirement";

fn requirement_row(row: &Row<'_>) -> rusqlite::Result<Requirement> {
    Ok(Requirement {
        id: row.get(0)?,
        text: row.get(1)?,
        kind: row.get(2)?,
        status: row.get(3)?,
        author_id: row.get(4)?,
        author_kind: row.get(5)?,
        created: row.get(6)?,
        updated: row.get(7)?,
    })
}

pub(crate) fn find(conn: &Connection, project_id: i64, number: i64) -> Result<Idea, StoreError> {
    conn.query_row(
        &format!("{SELECT} WHERE project_id = ?1 AND number = ?2"),
        [project_id, number],
        idea_row,
    )
    .optional()?
    .ok_or_else(|| not_found("idea"))
}

pub(crate) fn resolve(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<(Project, Idea), StoreError> {
    let project = get_project(conn, project_key)?;
    let idea = find(conn, project.id, number)?;
    Ok((project, idea))
}

fn find_requirement(conn: &Connection, idea_id: i64, id: i64) -> Result<Requirement, StoreError> {
    conn.query_row(
        &format!("{REQUIREMENT_SELECT} WHERE id = ?1 AND idea_id = ?2"),
        [id, idea_id],
        requirement_row,
    )
    .optional()?
    .ok_or_else(|| not_found("requirement"))
}

fn clean_title(title: &str) -> Result<String, StoreError> {
    let title = title.trim();
    if (1..=MAX_TITLE_CHARS).contains(&title.chars().count()) {
        Ok(title.to_string())
    } else {
        Err(invalid(format!(
            "idea title must be 1-{MAX_TITLE_CHARS} characters"
        )))
    }
}

fn check_body(body: &str) -> Result<(), StoreError> {
    if body.chars().count() <= MAX_BODY_CHARS {
        Ok(())
    } else {
        Err(invalid(format!(
            "idea text must be at most {MAX_BODY_CHARS} characters"
        )))
    }
}

fn check_requirement(text: &str) -> Result<(), StoreError> {
    if !text.trim().is_empty() && text.chars().count() <= MAX_REQUIREMENT_CHARS {
        Ok(())
    } else {
        Err(invalid(format!(
            "requirement text must be 1-{MAX_REQUIREMENT_CHARS} characters and not blank"
        )))
    }
}

fn changed(changes: &mut Map<String, Value>, field: &str, from: Value, to: Value) {
    changes.insert(field.to_string(), json!({ "from": from, "to": to }));
}

// ---- the initiative an idea is ----

/// What the initiative's `status` and `sketch` columns hold for an idea stage.
/// `approved` says whether a version was ever approved.
pub(crate) fn initiative_state(stage: Stage, approved: bool) -> (&'static str, bool) {
    match stage {
        Stage::Draft | Stage::Proposed => ("planned", true),
        Stage::Approved | Stage::Planning | Stage::NeedsAnswers | Stage::BreakdownProposed => {
            ("planned", false)
        }
        Stage::InDelivery => ("active", false),
        Stage::Done => ("completed", false),
        Stage::Dropped => ("canceled", !approved),
    }
}

/// The initiative status those columns read as.
pub(crate) fn shown_status(status: &str, sketch: bool) -> &str {
    if sketch && status != "canceled" {
        "proposed"
    } else {
        status
    }
}

/// The title as an initiative name nothing else in the project has (`own`
/// apart): the idea number is added to one that is taken.
pub(crate) fn free_name(
    conn: &Connection,
    project_id: i64,
    title: &str,
    number: i64,
    own: Option<i64>,
) -> Result<String, StoreError> {
    let title = title.trim();
    let mut name = title.to_string();
    let mut attempt = 1;
    while conn
        .query_row(
            "SELECT 1 FROM initiative
             WHERE project_id = ?1 AND name = ?2 COLLATE NOCASE AND id IS NOT ?3",
            params![project_id, name, own],
            |_| Ok(()),
        )
        .optional()?
        .is_some()
    {
        let suffix = if attempt == 1 {
            format!(" (idea {number})")
        } else {
            format!(" (idea {number}, {attempt})")
        };
        let kept = MAX_TITLE_CHARS - suffix.chars().count();
        let start: String = title.chars().take(kept).collect();
        name = format!("{}{suffix}", start.trim_end());
        attempt += 1;
    }
    Ok(name)
}

/// The initiative that holds the idea's name, text, requirements, links and
/// documents.
pub(crate) fn initiative_of(conn: &Connection, idea_id: i64) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT initiative_id FROM idea_record WHERE id = ?1",
        [idea_id],
        |row| row.get(0),
    )?)
}

fn held(conn: &Connection, idea: &Idea) -> Result<Initiative, StoreError> {
    initiatives::find(conn, idea.project_id, initiative_of(conn, idea.id)?)
}

fn touch(tx: &Transaction<'_>, now: i64, idea_id: i64) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE idea_record SET updated = ?1 WHERE id = ?2",
        [now, idea_id],
    )?;
    Ok(())
}

/// Stores a stage, and the version it approves if it does, and moves the
/// initiative's status along.
fn write_stage(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    idea: &Idea,
    to: Stage,
    approves: Option<i64>,
) -> Result<(), StoreError> {
    let initiative = initiative_of(tx, idea.id)?;
    tx.execute(
        "UPDATE idea_record SET stage = ?1, updated = ?2 WHERE id = ?3",
        params![to, now, idea.id],
    )?;
    let (before, approved): (String, Option<i64>) = tx.query_row(
        "SELECT stage, approved_version FROM initiative WHERE id = ?1",
        [initiative],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let approved = approves.or(approved);
    let (status, sketch) = initiative_state(to, approved.is_some());
    tx.execute(
        "UPDATE initiative SET status = ?1, sketch = ?2, approved_version = ?3, updated = ?4
         WHERE id = ?5",
        params![status, sketch, approved, now, initiative],
    )?;
    let after = shown_status(status, sketch);
    if after != before {
        emit(
            tx,
            now,
            actor,
            idea.project_id,
            "initiative",
            initiative,
            "initiative.updated",
            &json!({ "changes": { "status": { "from": before, "to": after } } }),
        )?;
    }
    if let Some(version) = approves {
        initiative_content::record_approval(tx, now, actor, idea.project_id, initiative, version)?;
    }
    Ok(())
}

fn record(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    idea: &Idea,
    kind: &str,
    payload: &Value,
) -> Result<(), StoreError> {
    emit(
        tx,
        now,
        actor,
        idea.project_id,
        "idea",
        idea.id,
        kind,
        payload,
    )
}

// ---- reads ----

/// Every idea of the project, ordered by number.
pub fn list_ideas(conn: &Connection, project_key: &str) -> Result<Vec<Idea>, StoreError> {
    let project = get_project(conn, project_key)?;
    let mut stmt = conn.prepare(&format!("{SELECT} WHERE project_id = ?1 ORDER BY number"))?;
    let ideas = stmt
        .query_map([project.id], idea_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ideas)
}

const LINK_SELECT: &str = "SELECT l.id, l.kind, f.number, t.number
     FROM idea_link l JOIN idea f ON f.id = l.from_idea JOIN idea t ON t.id = l.to_idea";

fn link_row(row: &Row<'_>) -> rusqlite::Result<IdeaLink> {
    Ok(IdeaLink {
        id: row.get(0)?,
        kind: row.get(1)?,
        from: row.get(2)?,
        to: row.get(3)?,
    })
}

/// All links between the ideas of the project: the edges of the idea graph.
pub fn list_links(conn: &Connection, project_key: &str) -> Result<Vec<IdeaLink>, StoreError> {
    let project = get_project(conn, project_key)?;
    let mut stmt = conn.prepare(&format!(
        "{LINK_SELECT} WHERE f.project_id = ?1 ORDER BY l.id"
    ))?;
    let links = stmt
        .query_map([project.id], link_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(links)
}

fn detail(conn: &Connection, idea: Idea) -> Result<IdeaDetail, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "{REQUIREMENT_SELECT} WHERE idea_id = ?1 ORDER BY position, id"
    ))?;
    let requirements = stmt
        .query_map([idea.id], requirement_row)?
        .collect::<Result<Vec<_>, _>>()?;
    let mut stmt = conn.prepare(&format!(
        "{LINK_SELECT} WHERE l.from_idea = ?1 OR l.to_idea = ?1 ORDER BY l.id"
    ))?;
    let links = stmt
        .query_map([idea.id], link_row)?
        .collect::<Result<Vec<_>, _>>()?;
    let mut stmt = conn.prepare(
        "SELECT d.id, d.title, l.id FROM idea_document l JOIN document d ON d.id = l.document_id
         WHERE l.idea_id = ?1 AND d.archived = 0 ORDER BY l.id",
    )?;
    let documents = stmt
        .query_map([idea.id], |row| {
            Ok(LinkedDocument {
                id: row.get(0)?,
                title: row.get(1)?,
                link_id: row.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let tracing = idea_tracing::trace(conn, &idea, &requirements)?;
    Ok(IdeaDetail {
        idea,
        requirements,
        links,
        documents,
        tracing,
    })
}

pub fn get_idea(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<IdeaDetail, StoreError> {
    let (_, idea) = resolve(conn, project_key, number)?;
    detail(conn, idea)
}

// ---- who may do what ----

fn forbidden(reason: &str) -> StoreError {
    Rejection::Forbidden(reason.to_string()).into()
}

/// Whether the actor may change the idea, so a page offers only what works.
pub fn may_edit(actor: &Principal, idea: &Idea) -> bool {
    check_edit(actor, idea).is_ok()
}

/// Refuses an agent that wants to change an idea which is past `proposed`.
pub(crate) fn check_edit(actor: &Principal, idea: &Idea) -> Result<(), StoreError> {
    if actor.role != Role::Agent || matches!(idea.stage, Stage::Draft | Stage::Proposed) {
        Ok(())
    } else {
        Err(forbidden(
            "an agent can change an idea only while it is a draft or proposed",
        ))
    }
}

pub(crate) fn check_approver(
    conn: &Connection,
    actor: &Principal,
    project_id: i64,
) -> Result<(), StoreError> {
    if actor.role == Role::Agent {
        return Err(forbidden(
            "an agent can never approve, drop or confirm an idea done",
        ));
    }
    if actor.is_owner() {
        return Ok(());
    }
    conn.query_row(
        "SELECT 1 FROM idea_approver WHERE project_id = ?1 AND user_id = ?2",
        [project_id, actor.user_id],
        |_| Ok(()),
    )
    .optional()?
    .ok_or_else(|| {
        forbidden("only the owner or an approver of this project can approve, drop or confirm done")
    })
}

/// Whether the actor may approve, drop and confirm done in the project.
pub fn may_approve(
    conn: &Connection,
    actor: &Principal,
    project_id: i64,
) -> Result<bool, StoreError> {
    match check_approver(conn, actor, project_id) {
        Ok(()) => Ok(true),
        Err(StoreError::Rejected(Rejection::Forbidden(_))) => Ok(false),
        Err(err) => Err(err),
    }
}

/// A person the owner has let approve the ideas of a project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Approver {
    pub user_id: i64,
    pub name: String,
    pub created: i64,
    pub created_by: i64,
}

/// The approvers besides the owners, who need no entry.
pub fn list_approvers(conn: &Connection, project_key: &str) -> Result<Vec<Approver>, StoreError> {
    let project = get_project(conn, project_key)?;
    let mut stmt = conn.prepare(
        "SELECT a.user_id, u.name, a.created, a.created_by
         FROM idea_approver a JOIN user u ON u.id = a.user_id
         WHERE a.project_id = ?1 ORDER BY a.user_id",
    )?;
    let approvers = stmt
        .query_map([project.id], |row| {
            Ok(Approver {
                user_id: row.get(0)?,
                name: row.get(1)?,
                created: row.get(2)?,
                created_by: row.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(approvers)
}

/// Gives (`allowed`) or takes back a person's permission to approve the ideas
/// of a project. For the owner only.
pub fn set_approver(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    user_id: i64,
    allowed: bool,
) -> Result<Vec<Approver>, StoreError> {
    if !actor.is_owner() {
        return Err(forbidden("only the owner can say who approves ideas"));
    }
    let project = get_project(tx, project_key)?;
    let changed = if allowed {
        let user = crate::auth::get_user(tx, user_id)?;
        if user.role == Role::Agent || user.kind != "human" {
            return Err(invalid("only a person can approve ideas"));
        }
        tx.execute(
            "INSERT OR IGNORE INTO idea_approver (project_id, user_id, created, created_by)
             VALUES (?1, ?2, ?3, ?4)",
            [project.id, user_id, now, actor.user_id],
        )?
    } else {
        tx.execute(
            "DELETE FROM idea_approver WHERE project_id = ?1 AND user_id = ?2",
            [project.id, user_id],
        )?
    };
    if changed > 0 {
        let kind = if allowed {
            "idea.approver_added"
        } else {
            "idea.approver_removed"
        };
        emit(
            tx,
            now,
            actor,
            project.id,
            "project",
            project.id,
            kind,
            &json!({ "user_id": user_id }),
        )?;
    }
    list_approvers(tx, project_key)
}

// ---- stages ----

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StageMove {
    pub stage: Stage,
    /// The version the caller read; the move is refused when the idea has been
    /// edited since.
    pub version: Option<i64>,
}

/// Moves an idea to another stage. Approving records the current version as the
/// approved one; approving an approved idea that was edited since records the
/// new version. Done confirms the offer of [`Tracing::offered_done`] and is
/// refused without it. Asking for the stage the idea is already in changes
/// nothing.
pub fn move_stage(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    wanted: StageMove,
) -> Result<IdeaDetail, StoreError> {
    let (project, idea) = resolve(tx, project_key, number)?;
    let to = wanted.stage;
    let kind = match to {
        Stage::Draft | Stage::Proposed => "idea.stage_moved",
        Stage::Approved => "idea.approved",
        Stage::Dropped => "idea.dropped",
        Stage::Done => "idea.done",
        Stage::Planning | Stage::NeedsAnswers | Stage::BreakdownProposed | Stage::InDelivery => {
            return Err(conflict(format!(
                "the stage {} is set by planning, not by request",
                to.as_str()
            )));
        }
    };
    if !matches!(to, Stage::Draft | Stage::Proposed) {
        check_approver(tx, actor, project.id)?;
    }
    if let Some(version) = wanted.version
        && version != idea.version
    {
        return Err(conflict(format!(
            "the idea is at version {}, not {version}",
            idea.version
        )));
    }
    let approves_edit = to == Stage::Approved
        && idea.stage == Stage::Approved
        && idea.approved_version != Some(idea.version);
    if to == idea.stage && !approves_edit {
        return detail(tx, idea);
    }
    let reachable = match to {
        Stage::Draft | Stage::Proposed => matches!(idea.stage, Stage::Draft | Stage::Proposed),
        Stage::Approved => matches!(idea.stage, Stage::Draft | Stage::Proposed) || approves_edit,
        Stage::Dropped => idea.stage != Stage::Done,
        Stage::Done => idea.stage == Stage::InDelivery,
        _ => false,
    };
    if !reachable {
        return Err(conflict(format!(
            "an idea in the stage {} cannot move to {}",
            idea.stage.as_str(),
            to.as_str()
        )));
    }
    if to == Stage::Done {
        let tracing = detail(tx, idea.clone())?.tracing;
        if !tracing.offered_done {
            let p = tracing.progress;
            return Err(conflict(format!(
                "the idea is not offered as done: {} of {} must requirements are covered by \
                 finished tasks, and {} of {} tasks are finished",
                p.must_finished, p.must, p.tasks_finished, p.tasks
            )));
        }
    }
    let approved_version = if to == Stage::Approved {
        Some(idea.version)
    } else {
        idea.approved_version
    };
    let approves = (to == Stage::Approved).then_some(idea.version);
    write_stage(tx, now, actor, &idea, to, approves)?;
    record(
        tx,
        now,
        actor,
        &idea,
        kind,
        &json!({
            "number": number,
            "from": idea.stage,
            "to": to,
            "version": idea.version,
            "approved_version": approved_version,
        }),
    )?;
    detail(tx, find(tx, project.id, number)?)
}

/// Moves an idea to a stage that only planning sets, with an event `kind` whose
/// payload is `extra` (an object) and the move.
pub(crate) fn set_planning_stage(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    idea: &Idea,
    to: Stage,
    kind: &str,
    mut extra: Value,
) -> Result<(), StoreError> {
    write_stage(tx, now, actor, idea, to, None)?;
    extra["number"] = json!(idea.number);
    extra["from"] = json!(idea.stage);
    extra["to"] = json!(to);
    extra["version"] = json!(idea.version);
    record(tx, now, actor, idea, kind, &extra)
}

// ---- ideas ----

pub fn create_idea(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    new: NewIdea,
) -> Result<IdeaDetail, StoreError> {
    let title = clean_title(&new.title)?;
    let body = new.body.unwrap_or_default();
    check_body(&body)?;
    let project = get_project(tx, project_key)?;
    let number: i64 = tx.query_row(
        "SELECT COALESCE(MAX(number), 0) + 1 FROM idea_record WHERE project_id = ?1",
        [project.id],
        |row| row.get(0),
    )?;
    let author = AuthorKind::of(actor);
    let name = free_name(tx, project.id, &title, number, None)?;
    let (status, sketch) = initiative_state(Stage::Draft, false);
    tx.execute(
        "INSERT INTO initiative (project_id, name, description, status, sketch, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
        params![project.id, name, body, status, sketch, now],
    )?;
    let initiative = tx.last_insert_rowid();
    emit(
        tx,
        now,
        actor,
        project.id,
        "initiative",
        initiative,
        "initiative.created",
        &json!({ "name": name, "status": shown_status(status, sketch), "target_date": null }),
    )?;
    tx.execute(
        "INSERT INTO idea_record
             (project_id, number, initiative_id, title, author_id, author_kind, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![
            project.id,
            number,
            initiative,
            (name != title).then_some(&title),
            actor.user_id,
            author,
            now
        ],
    )?;
    let idea = find(tx, project.id, number)?;
    record(
        tx,
        now,
        actor,
        &idea,
        "idea.created",
        &json!({
            "number": number,
            "title": idea.title,
            "body": idea.body,
            "stage": idea.stage,
            "version": idea.version,
            "author_kind": author,
        }),
    )?;
    detail(tx, idea)
}

/// Gives an approved initiative that is no idea its idea record, so that it can
/// be planned, and returns the idea's number.
pub(crate) fn adopt(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    initiative_id: i64,
) -> Result<i64, StoreError> {
    let number: i64 = tx.query_row(
        "SELECT COALESCE(MAX(number), 0) + 1 FROM idea_record WHERE project_id = ?1",
        [project_id],
        |row| row.get(0),
    )?;
    let author = AuthorKind::of(actor);
    tx.execute(
        "INSERT INTO idea_record
             (project_id, number, initiative_id, stage, author_id, author_kind, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![
            project_id,
            number,
            initiative_id,
            Stage::Approved,
            actor.user_id,
            author,
            now
        ],
    )?;
    let idea = find(tx, project_id, number)?;
    record(
        tx,
        now,
        actor,
        &idea,
        "idea.created",
        &json!({
            "number": number,
            "title": idea.title,
            "body": idea.body,
            "stage": idea.stage,
            "version": idea.version,
            "author_kind": author,
        }),
    )?;
    record(
        tx,
        now,
        actor,
        &idea,
        "idea.approved",
        &json!({
            "number": number,
            "from": Stage::Proposed,
            "to": Stage::Approved,
            "version": idea.version,
            "approved_version": idea.approved_version,
        }),
    )?;
    Ok(number)
}

pub fn update_idea(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    patch: IdeaPatch,
) -> Result<IdeaDetail, StoreError> {
    let (_, current) = resolve(tx, project_key, number)?;
    check_edit(actor, &current)?;
    let mut changes = Map::new();
    let title = match &patch.title {
        Some(title) => clean_title(title)?,
        None => current.title.clone(),
    };
    if title != current.title {
        changed(&mut changes, "title", json!(current.title), json!(title));
    }
    let body = patch.body.unwrap_or_else(|| current.body.clone());
    // A converted idea's text may be longer than the limit: it stays as it is.
    if body != current.body {
        check_body(&body)?;
        changed(&mut changes, "body", json!(current.body), json!(body));
    }
    if changes.is_empty() {
        return detail(tx, current);
    }
    let initiative = held(tx, &current)?;
    let name = if title == current.title {
        initiative.name.clone()
    } else {
        free_name(
            tx,
            current.project_id,
            &title,
            current.number,
            Some(initiative.id),
        )?
    };
    write_text(
        tx,
        now,
        actor,
        &current,
        &initiative,
        (&title, &name, &body),
    )?;
    detail(tx, find(tx, current.project_id, number)?)
}

/// Stores a new title, initiative name and text of an idea, already checked.
fn write_text(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    current: &Idea,
    initiative: &Initiative,
    (title, name, body): (&str, &str, &str),
) -> Result<(), StoreError> {
    let mut changes = Map::new();
    if title != current.title {
        changed(&mut changes, "title", json!(current.title), json!(title));
    }
    if body != current.body {
        changed(&mut changes, "body", json!(current.body), json!(body));
    }
    let version: i64 = tx
        .query_row(
            "UPDATE initiative SET name = ?1, description = ?2, version = version + 1,
                    updated = ?3
             WHERE id = ?4 RETURNING version",
            params![name, body, now, initiative.id],
            |row| row.get(0),
        )
        .map_err(|err| {
            refusal(err, || {
                format!("the project already has an initiative named {name}")
            })
        })?;
    // After the initiative: renaming it clears the kept title.
    tx.execute(
        "UPDATE idea_record SET title = ?1, updated = ?2 WHERE id = ?3",
        params![(name != title).then_some(title), now, current.id],
    )?;
    let mut held_changes = Map::new();
    if name != initiative.name {
        changed(
            &mut held_changes,
            "name",
            json!(initiative.name),
            json!(name),
        );
    }
    if body != current.body {
        changed(
            &mut held_changes,
            "description",
            json!(current.body),
            json!(body),
        );
    }
    if !held_changes.is_empty() {
        emit(
            tx,
            now,
            actor,
            current.project_id,
            "initiative",
            initiative.id,
            "initiative.updated",
            &json!({ "changes": held_changes, "version": version }),
        )?;
    }
    record(
        tx,
        now,
        actor,
        current,
        "idea.updated",
        &json!({ "number": current.number, "version": version, "changes": changes }),
    )?;
    // Only the initiative's name differs when the idea already had that title.
    if changes.is_empty() {
        return Ok(());
    }
    crate::idea_replanning::reopen(tx, now, actor, current.project_id, current.number)
}

// ---- changes made through the initiative ----

/// The initiative that idea `number` of the project is.
pub fn initiative_for(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<i64, StoreError> {
    let (_, idea) = resolve(conn, project_key, number)?;
    initiative_of(conn, idea.id)
}

/// The project's ideas by the initiative each one is.
pub fn by_initiative(
    conn: &Connection,
    project_key: &str,
) -> Result<HashMap<i64, Idea>, StoreError> {
    list_ideas(conn, project_key)?
        .into_iter()
        .map(|idea| Ok((initiative_of(conn, idea.id)?, idea)))
        .collect()
}

/// The idea an initiative is, if it is one.
pub fn of_initiative(conn: &Connection, initiative_id: i64) -> Result<Option<Idea>, StoreError> {
    Ok(conn
        .query_row(
            &format!(
                "{SELECT} WHERE idea.id =
                     (SELECT id FROM idea_record WHERE initiative_id = ?1)"
            ),
            [initiative_id],
            idea_row,
        )
        .optional()?)
}

/// A change of name, text or status made through the initiative, under the
/// rules of the idea. `name` and `body` are validated by the caller, and a
/// status maps to the stage it stands for, as [`move_stage`] allows it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn change_from_initiative(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    idea: &Idea,
    initiative: &Initiative,
    name: Option<String>,
    body: Option<String>,
    status: Option<InitiativeStatus>,
) -> Result<(), StoreError> {
    let name = name.unwrap_or_else(|| initiative.name.clone());
    let body = body.unwrap_or_else(|| idea.body.clone());
    if name != initiative.name || body != idea.body {
        check_edit(actor, idea)?;
        let title = if name == initiative.name {
            &idea.title
        } else {
            &name
        };
        write_text(tx, now, actor, idea, initiative, (title, &name, &body))?;
    }
    let Some(status) = status.filter(|s| *s != initiative.status) else {
        return Ok(());
    };
    let stage = match status {
        InitiativeStatus::Proposed => Stage::Proposed,
        InitiativeStatus::Planned => Stage::Approved,
        InitiativeStatus::Completed => Stage::Done,
        InitiativeStatus::Canceled => Stage::Dropped,
        InitiativeStatus::Active => {
            return Err(conflict(
                "this initiative is an idea: planning puts it in delivery, not a status",
            ));
        }
        InitiativeStatus::Paused => {
            return Err(conflict(
                "this initiative is an idea, and an idea cannot be paused",
            ));
        }
    };
    let wanted = StageMove {
        stage,
        version: None,
    };
    move_stage(tx, now, actor, project_key, idea.number, wanted)?;
    Ok(())
}

/// Records a document attached to or removed from the idea through the
/// document's own links.
pub(crate) fn record_document(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    idea: &Idea,
    kind: &str,
    (link_id, document_id): (i64, i64),
) -> Result<(), StoreError> {
    record(
        tx,
        now,
        actor,
        idea,
        kind,
        &json!({ "number": idea.number, "link_id": link_id, "document_id": document_id }),
    )
}

// ---- requirements ----

pub fn add_requirement(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    new: NewRequirement,
) -> Result<Requirement, StoreError> {
    check_requirement(&new.text)?;
    let (_, idea) = resolve(tx, project_key, number)?;
    check_edit(actor, &idea)?;
    let asks_for_work = new.kind != RequirementKind::Question;
    let id = insert_requirement(tx, now, actor, &idea, new)?;
    if asks_for_work {
        crate::idea_replanning::reopen(tx, now, actor, idea.project_id, number)?;
    }
    crate::idea_planning::resume_when_answered(tx, now, actor, idea.project_id, number)?;
    find_requirement(tx, idea.id, id)
}

/// [`add_requirement`] without the permission check, for planning's questions.
pub(crate) fn insert_requirement(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    idea: &Idea,
    new: NewRequirement,
) -> Result<i64, StoreError> {
    check_requirement(&new.text)?;
    let status = new.status.unwrap_or(RequirementStatus::Open);
    let author = AuthorKind::of(actor);
    let (id, version) = initiative_content::insert_requirement(
        tx,
        now,
        actor,
        &held(tx, idea)?,
        &new.text,
        new.kind,
        status,
    )?;
    touch(tx, now, idea.id)?;
    record(
        tx,
        now,
        actor,
        idea,
        "idea.requirement_added",
        &json!({
            "number": idea.number,
            "version": version,
            "requirement_id": id,
            "text": new.text,
            "kind": new.kind,
            "status": status,
            "author_kind": author,
        }),
    )?;
    Ok(id)
}

pub fn update_requirement(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    id: i64,
    patch: RequirementPatch,
) -> Result<Requirement, StoreError> {
    let (_, idea) = resolve(tx, project_key, number)?;
    check_edit(actor, &idea)?;
    let current = find_requirement(tx, idea.id, id)?;
    let mut changes = Map::new();
    let text = patch.text.unwrap_or_else(|| current.text.clone());
    check_requirement(&text)?;
    if text != current.text {
        changed(&mut changes, "text", json!(current.text), json!(text));
    }
    let kind = patch.kind.unwrap_or(current.kind);
    if kind != current.kind {
        changed(&mut changes, "kind", json!(current.kind), json!(kind));
    }
    let status = patch.status.unwrap_or(current.status);
    if status != current.status {
        changed(&mut changes, "status", json!(current.status), json!(status));
    }
    if changes.is_empty() {
        return Ok(current);
    }
    let version = initiative_content::write_requirement(
        tx,
        now,
        actor,
        &held(tx, &idea)?,
        id,
        (&text, kind, status),
        &changes,
    )?;
    touch(tx, now, idea.id)?;
    record(
        tx,
        now,
        actor,
        &idea,
        "idea.requirement_updated",
        &json!({
            "number": number,
            "version": version,
            "requirement_id": id,
            "changes": changes,
        }),
    )?;
    let rewritten = changes.contains_key("text") || changes.contains_key("kind");
    let asks_for_work =
        kind != RequirementKind::Question || current.kind != RequirementKind::Question;
    if rewritten && asks_for_work {
        crate::idea_replanning::reopen(tx, now, actor, idea.project_id, number)?;
    }
    crate::idea_planning::resume_when_answered(tx, now, actor, idea.project_id, number)?;
    find_requirement(tx, idea.id, id)
}

/// Swaps a requirement with the one above (`up`) or below it. At the end of
/// the list nothing changes.
pub fn move_requirement(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    id: i64,
    up: bool,
) -> Result<(), StoreError> {
    let (_, idea) = resolve(tx, project_key, number)?;
    check_edit(actor, &idea)?;
    find_requirement(tx, idea.id, id)?;
    let initiative = held(tx, &idea)?;
    let Some((other, version)) =
        initiative_content::swap_requirement(tx, now, actor, &initiative, id, up)?
    else {
        return Ok(());
    };
    touch(tx, now, idea.id)?;
    record(
        tx,
        now,
        actor,
        &idea,
        "idea.requirement_moved",
        &json!({
            "number": number,
            "version": version,
            "requirement_id": id,
            "swapped_with": other,
        }),
    )
}

pub fn remove_requirement(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    id: i64,
) -> Result<(), StoreError> {
    let (_, idea) = resolve(tx, project_key, number)?;
    check_edit(actor, &idea)?;
    let current = find_requirement(tx, idea.id, id)?;
    let version = initiative_content::delete_requirement(
        tx,
        now,
        actor,
        &held(tx, &idea)?,
        (id, &current.text, current.kind, current.status),
    )?;
    touch(tx, now, idea.id)?;
    record(
        tx,
        now,
        actor,
        &idea,
        "idea.requirement_removed",
        &json!({
            "number": number,
            "version": version,
            "requirement_id": id,
            "text": current.text,
            "kind": current.kind,
            "status": current.status,
        }),
    )?;
    if current.kind != RequirementKind::Question {
        crate::idea_replanning::reopen(tx, now, actor, idea.project_id, number)?;
    }
    crate::idea_planning::resume_when_answered(tx, now, actor, idea.project_id, number)
}

// ---- links ----

/// Links idea `number` to idea `to` of the same project. Refused: a link of an
/// idea to itself (invalid), one that exists already, and one that would close
/// a cycle in a kind that forbids it (both conflicts).
pub fn add_link(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    kind: LinkKind,
    to: i64,
) -> Result<IdeaLink, StoreError> {
    let (project, source) = resolve(tx, project_key, number)?;
    let target = find(tx, project.id, to).map_err(|err| match err {
        StoreError::Rejected(_) => {
            invalid(format!("idea {to} not found in project {}", project.key))
        }
        other => other,
    })?;
    if source.id == target.id {
        return Err(invalid("an idea cannot be linked to itself"));
    }
    // A link says something about both ideas.
    check_edit(actor, &source)?;
    check_edit(actor, &target)?;
    let (own, other) = (initiative_of(tx, source.id)?, initiative_of(tx, target.id)?);
    // Over the initiatives' graph, which also sees links through those that are
    // no idea.
    if kind.forbids_cycles() && initiative_content::reaches(tx, kind, other, own)? {
        return Err(conflict(format!(
            "idea {to} already leads to idea {number} by {} links, so this link would close a cycle",
            kind.as_str()
        )));
    }
    let (first, second) = if kind.is_symmetric() && source.id > target.id {
        (&target, &source)
    } else {
        (&source, &target)
    };
    let (from, to_initiative) = if kind.is_symmetric() && own > other {
        (other, own)
    } else {
        (own, other)
    };
    let id = initiative_content::insert_link(
        tx,
        now,
        actor,
        &held(tx, &source)?,
        kind,
        (from, to_initiative),
        "the ideas are already linked that way",
    )?;
    let link = IdeaLink {
        id,
        kind,
        from: first.number,
        to: second.number,
    };
    record(tx, now, actor, &source, "idea.link_added", &json!(link))?;
    Ok(link)
}

/// Removes a link from or to the idea; any other link is not found.
pub fn remove_link(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    link_id: i64,
) -> Result<(), StoreError> {
    let (_, idea) = resolve(tx, project_key, number)?;
    let link = tx
        .query_row(
            &format!("{LINK_SELECT} WHERE l.id = ?1 AND (l.from_idea = ?2 OR l.to_idea = ?2)"),
            [link_id, idea.id],
            link_row,
        )
        .optional()?
        .ok_or_else(|| not_found("link"))?;
    for end in [link.from, link.to] {
        check_edit(actor, &find(tx, idea.project_id, end)?)?;
    }
    initiative_content::delete_link(tx, now, actor, &held(tx, &idea)?, link_id)?;
    record(tx, now, actor, &idea, "idea.link_removed", &json!(link))
}

// ---- documents ----

/// Attaches a live document of the idea's project.
pub fn add_document(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    document_id: i64,
) -> Result<IdeaDetail, StoreError> {
    let (project, idea) = resolve(tx, project_key, number)?;
    check_edit(actor, &idea)?;
    let archived: bool = tx
        .query_row(
            "SELECT archived FROM document WHERE id = ?1 AND project_id = ?2",
            [document_id, project.id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| {
            invalid(format!(
                "document {document_id} not found in project {}",
                project.key
            ))
        })?;
    if archived {
        return Err(conflict("the document is archived"));
    }
    let initiative = initiative_of(tx, idea.id)?;
    tx.execute(
        "INSERT INTO document_link (document_id, initiative_id, created, created_by)
         VALUES (?1, ?2, ?3, ?4)",
        params![document_id, initiative, now, actor.user_id],
    )
    .map_err(|err| refusal(err, || "the document is already attached".to_string()))?;
    let link_id = tx.last_insert_rowid();
    emit(
        tx,
        now,
        actor,
        idea.project_id,
        "document",
        document_id,
        "document.link_added",
        &json!({ "link_id": link_id, "target": { "kind": "initiative", "id": initiative } }),
    )?;
    record(
        tx,
        now,
        actor,
        &idea,
        "idea.document_added",
        &json!({ "number": number, "link_id": link_id, "document_id": document_id }),
    )?;
    detail(tx, idea)
}

pub fn remove_document(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    link_id: i64,
) -> Result<(), StoreError> {
    let (_, idea) = resolve(tx, project_key, number)?;
    check_edit(actor, &idea)?;
    let initiative = initiative_of(tx, idea.id)?;
    let document_id: i64 = tx
        .query_row(
            "DELETE FROM document_link WHERE id = ?1 AND initiative_id = ?2 RETURNING document_id",
            [link_id, initiative],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| not_found("link"))?;
    emit(
        tx,
        now,
        actor,
        idea.project_id,
        "document",
        document_id,
        "document.link_removed",
        &json!({ "link_id": link_id, "target": { "kind": "initiative", "id": initiative } }),
    )?;
    record(
        tx,
        now,
        actor,
        &idea,
        "idea.document_removed",
        &json!({ "number": number, "link_id": link_id, "document_id": document_id }),
    )
}
