//! Ideas: free-form items of one project, kept apart from issues, each with its
//! own requirements, links to other ideas and attached documents.
//!
//! Plain functions over a transaction (writes) or a connection (reads), like
//! [`crate::issues`]. An idea is addressed by project key and number. Every
//! write appends its event in the same transaction, and a write that changes
//! nothing appends none.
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

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::documents::LinkedDocument;
use crate::idea_planner::PlannerAttention;
use crate::idea_tracing::{self, Tracing};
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

/// Raises the version of an edited idea and returns the new one.
fn bump(tx: &Transaction<'_>, now: i64, idea_id: i64) -> Result<i64, StoreError> {
    Ok(tx.query_row(
        "UPDATE idea SET version = version + 1, updated = ?1 WHERE id = ?2 RETURNING version",
        [now, idea_id],
        |row| row.get(0),
    )?)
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
fn check_edit(actor: &Principal, idea: &Idea) -> Result<(), StoreError> {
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
    tx.execute(
        "UPDATE idea SET stage = ?1, approved_version = ?2, updated = ?3 WHERE id = ?4",
        params![to, approved_version, now, idea.id],
    )?;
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
    tx.execute(
        "UPDATE idea SET stage = ?1, updated = ?2 WHERE id = ?3",
        params![to, now, idea.id],
    )?;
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
        "SELECT COALESCE(MAX(number), 0) + 1 FROM idea WHERE project_id = ?1",
        [project.id],
        |row| row.get(0),
    )?;
    let author = AuthorKind::of(actor);
    tx.execute(
        "INSERT INTO idea (project_id, number, title, body, author_id, author_kind, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![project.id, number, title, body, actor.user_id, author, now],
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
    check_body(&body)?;
    if body != current.body {
        changed(&mut changes, "body", json!(current.body), json!(body));
    }
    if changes.is_empty() {
        return detail(tx, current);
    }
    tx.execute(
        "UPDATE idea SET title = ?1, body = ?2 WHERE id = ?3",
        params![title, body, current.id],
    )?;
    let version = bump(tx, now, current.id)?;
    record(
        tx,
        now,
        actor,
        &current,
        "idea.updated",
        &json!({ "number": number, "version": version, "changes": changes }),
    )?;
    crate::idea_replanning::reopen(tx, now, actor, current.project_id, number)?;
    detail(tx, find(tx, current.project_id, number)?)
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
    tx.execute(
        "INSERT INTO idea_requirement
             (idea_id, text, kind, status, author_id, author_kind, created, updated, position)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7,
             (SELECT COALESCE(MAX(position), 0) + 1 FROM idea_requirement WHERE idea_id = ?1))",
        params![
            idea.id,
            new.text,
            new.kind,
            status,
            actor.user_id,
            author,
            now
        ],
    )?;
    let id = tx.last_insert_rowid();
    let version = bump(tx, now, idea.id)?;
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
    tx.execute(
        "UPDATE idea_requirement SET text = ?1, kind = ?2, status = ?3, updated = ?4
         WHERE id = ?5",
        params![text, kind, status, now, id],
    )?;
    let version = bump(tx, now, idea.id)?;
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
    let ordered = tx
        .prepare(
            "SELECT id, position FROM idea_requirement WHERE idea_id = ?1
             ORDER BY position, id",
        )?
        .query_map([idea.id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let Some(at) = ordered.iter().position(|(other, _)| *other == id) else {
        return Err(not_found("requirement"));
    };
    let beside = if up { at.checked_sub(1) } else { Some(at + 1) };
    let Some(&(other, other_position)) = beside.and_then(|index| ordered.get(index)) else {
        return Ok(());
    };
    for (row, position) in [(id, other_position), (other, ordered[at].1)] {
        tx.execute(
            "UPDATE idea_requirement SET position = ?1, updated = ?2 WHERE id = ?3",
            [position, now, row],
        )?;
    }
    let version = bump(tx, now, idea.id)?;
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
    tx.execute("DELETE FROM idea_requirement WHERE id = ?1", [id])?;
    let version = bump(tx, now, idea.id)?;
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

/// Whether `from` leads to `to` over links of this kind.
fn reaches(conn: &Connection, kind: LinkKind, from: i64, to: i64) -> Result<bool, StoreError> {
    Ok(conn
        .query_row(
            "WITH RECURSIVE reached (id) AS (
                 SELECT ?1
                 UNION
                 SELECT l.to_idea FROM idea_link l JOIN reached r ON l.from_idea = r.id
                 WHERE l.kind = ?2
             )
             SELECT 1 FROM reached WHERE id = ?3",
            params![from, kind, to],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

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
    if kind.forbids_cycles() && reaches(tx, kind, target.id, source.id)? {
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
    tx.execute(
        "INSERT INTO idea_link (kind, from_idea, to_idea, created, created_by)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![kind, first.id, second.id, now, actor.user_id],
    )
    .map_err(|err| refusal(err, || "the ideas are already linked that way".to_string()))?;
    let link = IdeaLink {
        id: tx.last_insert_rowid(),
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
    tx.execute("DELETE FROM idea_link WHERE id = ?1", [link_id])?;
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
    tx.execute(
        "INSERT INTO idea_document (idea_id, document_id, created, created_by)
         VALUES (?1, ?2, ?3, ?4)",
        params![idea.id, document_id, now, actor.user_id],
    )
    .map_err(|err| refusal(err, || "the document is already attached".to_string()))?;
    let link_id = tx.last_insert_rowid();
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
    let document_id: i64 = tx
        .query_row(
            "DELETE FROM idea_document WHERE id = ?1 AND idea_id = ?2 RETURNING document_id",
            [link_id, idea.id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| not_found("link"))?;
    record(
        tx,
        now,
        actor,
        &idea,
        "idea.document_removed",
        &json!({ "number": number, "link_id": link_id, "document_id": document_id }),
    )
}
