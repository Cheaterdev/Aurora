//! Agent contexts: named, stored sessions per agent.
//!
//! A context is the agent program's own saved session. The core only stores,
//! names and describes it: `session_ref` is opaque and never interpreted, and
//! resuming it belongs to the runner. A context also carries instructions, a
//! text for the runs that use it, with a version that rises on every edit so a
//! consumer can tell an edited text from one it already sent.
//!
//! # Scope
//!
//! Contexts belong to an agent; a name is unique per agent (archived contexts
//! keep their name until renamed). An agent is `single` (at most one active
//! context, for a coordinator) or `multi` (any number, for a builder).
//!
//! # Permissions
//!
//! * Writing: an owner or member always; an agent only for its own contexts
//!   and only when its registry entry has `manage_contexts`. The creator and
//!   the author of the current instructions are recorded.
//! * Reading: an owner or member reads every context, including the saved
//!   session reference (it may hold secrets, like a transcript). An agent
//!   reads only its own contexts and never the session reference.
//!
//! # Events
//!
//! Entity kind `agent_context`, no project, the acting user as actor, written
//! in the transaction of the change. Neither the session reference nor the
//! instructions text is ever in an event (they may hold secrets): the log
//! carries lengths and versions.
//!
//! * `agent_context.created` `{agent_id, name, instructions_chars,
//!   instructions_version, by_rule?}` (`by_rule`: a run made it because a rule
//!   or the default named it)
//! * `agent.context_rules_changed` `{rules, default_context}` (entity kind
//!   `agent`): the agent's rules were replaced
//! * `agent_context.renamed` `{from, to}`
//! * `agent_context.instructions_changed` `{version, chars}`
//! * `agent_context.instructions_approved` `{version, by}`: a person approved
//!   what an agent wrote
//! * `agent_context.reset` `{}`: the saved session was dropped
//! * `agent_context.restarted` `{run_id}`: a resume failed and the run started
//!   the context fresh (no actor)
//! * `agent_context.archived` `{}`
//! * `agent_context.deleted` `{agent_id, name}`: the context is gone; its runs
//!   keep its name
//!
//! A change that changes nothing writes no event.

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::projects::{Rejection, conflict, emit_as, invalid, not_found, refusal};

pub const MAX_NAME_CHARS: usize = 100;
pub const MAX_INSTRUCTIONS_CHARS: usize = 20_000;
pub const MAX_SESSION_REF_CHARS: usize = 4_000;

/// A user as the context records them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Author {
    pub id: i64,
    pub name: String,
    /// `human` or `agent`.
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Context {
    pub id: i64,
    pub agent_id: i64,
    pub name: String,
    /// `active` or `archived`.
    pub status: String,
    pub created_by: Author,
    pub created: i64,
    pub updated: i64,
    pub last_used: Option<i64>,
    pub last_run_id: Option<i64>,
    pub instructions: String,
    pub instructions_version: i64,
    pub instructions_by: Author,
    /// The version last sent to an agent in a first message; 0 when none was.
    pub instructions_sent_version: i64,
    /// Whether a run may be sent the current instructions: a person wrote
    /// them, or a person approved this version.
    pub instructions_approved: bool,
    /// The person who approved the current version, if one did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions_approved_by: Option<Author>,
    /// How many times a failed resume made the runner start this context
    /// fresh, and when it last did.
    pub restarts: i64,
    pub restarted_at: Option<i64>,
    /// Whether a saved session is held. Always shown.
    pub has_session: bool,
    /// The opaque saved session; `None` for an agent reader.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_ref: Option<String>,
    /// A rule or the default named this context before it existed, and the
    /// first run that needed it made it (empty instructions).
    pub created_by_rule: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewContext {
    pub name: String,
    pub instructions: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ContextPatch {
    pub name: Option<String>,
    pub instructions: Option<String>,
}

fn chars(text: &str) -> usize {
    text.chars().count()
}

pub(crate) fn clean_name(name: &str) -> Result<String, StoreError> {
    let name = name.trim();
    if (1..=MAX_NAME_CHARS).contains(&chars(name)) && !name.chars().any(char::is_control) {
        Ok(name.to_string())
    } else {
        Err(invalid(format!(
            "name must be 1-{MAX_NAME_CHARS} characters without control characters"
        )))
    }
}

pub(crate) fn clean_instructions(text: &str) -> Result<String, StoreError> {
    if chars(text) > MAX_INSTRUCTIONS_CHARS || text.contains('\0') {
        return Err(invalid(format!(
            "instructions must be at most {MAX_INSTRUCTIONS_CHARS} characters without NUL"
        )));
    }
    Ok(text.to_string())
}

const SELECT: &str = "SELECT c.id, c.agent_id, c.name, c.status, c.created, c.updated,
        c.last_used, c.last_run_id, c.instructions, c.instructions_version, c.session_ref,
        cu.id, cu.name, cu.kind, iu.id, iu.name, iu.kind,
        c.instructions_sent_version, c.instructions_approved_version, c.restarts, c.restarted_at,
        au.id, au.name, au.kind, c.created_by_rule
     FROM agent_context c
     JOIN user cu ON cu.id = c.created_by
     JOIN user iu ON iu.id = c.instructions_by
     LEFT JOIN user au ON au.id = c.instructions_approved_by";

fn context_row(row: &Row<'_>) -> rusqlite::Result<Context> {
    let session_ref: Option<String> = row.get(10)?;
    let by = Author {
        id: row.get(14)?,
        name: row.get(15)?,
        kind: row.get(16)?,
    };
    let version: i64 = row.get(9)?;
    let approved_version: i64 = row.get(18)?;
    let approver = match row.get::<_, Option<i64>>(21)? {
        Some(id) => Some(Author {
            id,
            name: row.get(22)?,
            kind: row.get(23)?,
        }),
        None => None,
    };
    Ok(Context {
        instructions_sent_version: row.get(17)?,
        instructions_approved: by.kind != "agent" || approved_version == version,
        instructions_approved_by: approver.filter(|_| approved_version == version),
        restarts: row.get(19)?,
        restarted_at: row.get(20)?,
        created_by_rule: row.get(24)?,
        id: row.get(0)?,
        agent_id: row.get(1)?,
        name: row.get(2)?,
        status: row.get(3)?,
        created: row.get(4)?,
        updated: row.get(5)?,
        last_used: row.get(6)?,
        last_run_id: row.get(7)?,
        instructions: row.get(8)?,
        instructions_version: version,
        has_session: session_ref.is_some(),
        session_ref,
        created_by: Author {
            id: row.get(11)?,
            name: row.get(12)?,
            kind: row.get(13)?,
        },
        instructions_by: by,
    })
}

/// The agent's registry id for an agent user, if it is registered.
fn own_agent(conn: &Connection, user_id: i64) -> Result<Option<(i64, bool)>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT id, manage_contexts FROM agent WHERE user_id = ?1",
            [user_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

/// The registry id of the agent whose contexts an agent key addresses by
/// default: its own. `None` for a person or an unregistered agent user.
pub fn agent_id_of(conn: &Connection, who: &Principal) -> Result<Option<i64>, StoreError> {
    if who.role != Role::Agent {
        return Ok(None);
    }
    Ok(own_agent(conn, who.user_id)?.map(|(id, _)| id))
}

fn require_agent_exists(conn: &Connection, agent_id: i64) -> Result<(), StoreError> {
    let found: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM agent WHERE id = ?1)",
        [agent_id],
        |row| row.get(0),
    )?;
    if found {
        Ok(())
    } else {
        Err(not_found("agent"))
    }
}

fn authorize_write(conn: &Connection, actor: &Principal, agent_id: i64) -> Result<(), StoreError> {
    require_agent_exists(conn, agent_id)?;
    if actor.role != Role::Agent {
        return Ok(());
    }
    match own_agent(conn, actor.user_id)? {
        Some((own, true)) if own == agent_id => Ok(()),
        Some((own, false)) if own == agent_id => Err(Rejection::Forbidden(
            "this agent's role does not allow it to manage contexts".into(),
        )
        .into()),
        _ => Err(Rejection::Forbidden(
            "an agent may only manage the contexts of its own registry entry".into(),
        )
        .into()),
    }
}

fn authorize_read(conn: &Connection, reader: &Principal, agent_id: i64) -> Result<(), StoreError> {
    if reader.role != Role::Agent {
        return Ok(());
    }
    match own_agent(conn, reader.user_id)? {
        Some((own, _)) if own == agent_id => Ok(()),
        _ => Err(Rejection::Forbidden(
            "an agent may only read the contexts of its own registry entry".into(),
        )
        .into()),
    }
}

fn redact(mut context: Context, reader: &Principal) -> Context {
    if reader.role == Role::Agent {
        context.session_ref = None;
    }
    context
}

/// The context, whoever asks: for the runner and for code that already
/// checked permissions. Includes the saved session.
pub fn context_config(conn: &Connection, id: i64) -> Result<Context, StoreError> {
    conn.query_row(&format!("{SELECT} WHERE c.id = ?1"), [id], context_row)
        .optional()?
        .ok_or_else(|| not_found("context"))
}

/// The id a new context takes. SQLite would give a removed context's id out
/// again, and a worker may still hold that one's folder.
pub(crate) fn next_id(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT MAX(last, (SELECT COALESCE(MAX(id), 0) FROM agent_context)) + 1
         FROM context_removed",
        [],
        |row| row.get(0),
    )?)
}

fn legacy_config(conn: &Connection, id: i64) -> Result<Context, StoreError> {
    conn.query_row(
        &format!("{SELECT} WHERE c.id = ?1 AND c.project_owned = 0"),
        [id],
        context_row,
    )
    .optional()?
    .ok_or_else(|| not_found("agent context"))
}

pub fn get_context(conn: &Connection, reader: &Principal, id: i64) -> Result<Context, StoreError> {
    let context = legacy_config(conn, id)?;
    authorize_read(conn, reader, context.agent_id)?;
    Ok(redact(context, reader))
}

/// An agent's contexts by id; archived ones only when asked.
pub fn list_contexts(
    conn: &Connection,
    reader: &Principal,
    agent_id: i64,
    include_archived: bool,
) -> Result<Vec<Context>, StoreError> {
    require_agent_exists(conn, agent_id)?;
    authorize_read(conn, reader, agent_id)?;
    let mut stmt = conn.prepare(&format!(
        "{SELECT} WHERE c.agent_id = ?1 AND c.project_owned = 0 AND (?2 OR c.status = 'active') ORDER BY c.id"
    ))?;
    let rows = stmt.query_map(params![agent_id, include_archived], context_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(redact(row?, reader));
    }
    Ok(out)
}

pub fn create_context(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    agent_id: i64,
    new: NewContext,
) -> Result<Context, StoreError> {
    authorize_write(tx, actor, agent_id)?;
    let name = clean_name(&new.name)?;
    let instructions = clean_instructions(new.instructions.as_deref().unwrap_or(""))?;
    let mode: String = tx.query_row(
        "SELECT context_mode FROM agent WHERE id = ?1",
        [agent_id],
        |row| row.get(0),
    )?;
    if mode == "single" {
        let active: i64 = tx.query_row(
            "SELECT COUNT(*) FROM agent_context WHERE agent_id = ?1 AND status = 'active' AND project_owned = 0",
            [agent_id],
            |row| row.get(0),
        )?;
        if active > 0 {
            return Err(conflict(
                "the agent is single-context and already has its context",
            ));
        }
    }
    let id = next_id(tx)?;
    tx.execute(
        "INSERT INTO agent_context (id, agent_id, name, created_by, created, updated,
                                    instructions, instructions_by)
         VALUES (?6, ?1, ?2, ?3, ?4, ?4, ?5, ?3)",
        params![agent_id, name, actor.user_id, now, instructions, id],
    )
    .map_err(|err| {
        refusal(err, || {
            format!("the agent already has a context named {name:?}")
        })
    })?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "agent_context",
        id,
        "agent_context.created",
        &json!({
            "agent_id": agent_id,
            "name": name,
            "instructions_chars": chars(&instructions),
            "instructions_version": 1,
        }),
    )?;
    context_config(tx, id)
}

pub fn update_context(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    id: i64,
    patch: ContextPatch,
) -> Result<Context, StoreError> {
    let current = legacy_config(tx, id)?;
    authorize_write(tx, actor, current.agent_id)?;
    let name = patch.name.as_deref().map(clean_name).transpose()?;
    let instructions = patch
        .instructions
        .as_deref()
        .map(clean_instructions)
        .transpose()?;
    let rename = name.filter(|name| *name != current.name);
    let edit = instructions.filter(|text| *text != current.instructions);
    if edit.is_some() && current.status == "archived" {
        return Err(conflict("an archived context cannot be edited"));
    }
    if rename.is_none() && edit.is_none() {
        return Ok(current);
    }
    if let Some(name) = &rename {
        tx.execute(
            "UPDATE agent_context SET name = ?1, updated = ?2 WHERE id = ?3",
            params![name, now, id],
        )
        .map_err(|err| {
            refusal(err, || {
                format!("the agent already has a context named {name:?}")
            })
        })?;
        emit_as(
            tx,
            now,
            Some(actor.user_id),
            None,
            "agent_context",
            id,
            "agent_context.renamed",
            &json!({ "from": current.name, "to": name }),
        )?;
    }
    if let Some(text) = &edit {
        let version = current.instructions_version + 1;
        tx.execute(
            "UPDATE agent_context SET instructions = ?1, instructions_version = ?2,
                                      instructions_by = ?3, updated = ?4
             WHERE id = ?5",
            params![text, version, actor.user_id, now, id],
        )?;
        emit_as(
            tx,
            now,
            Some(actor.user_id),
            None,
            "agent_context",
            id,
            "agent_context.instructions_changed",
            &json!({ "version": version, "chars": chars(text) }),
        )?;
    }
    context_config(tx, id)
}

/// Drops the saved session so the next run starts fresh. Does nothing, and
/// logs nothing, when there is none.
pub fn reset_context(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    id: i64,
) -> Result<Context, StoreError> {
    let current = legacy_config(tx, id)?;
    authorize_write(tx, actor, current.agent_id)?;
    if !current.has_session {
        return Ok(current);
    }
    tx.execute(
        "UPDATE agent_context SET session_ref = NULL, updated = ?1 WHERE id = ?2",
        params![now, id],
    )?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "agent_context",
        id,
        "agent_context.reset",
        &json!({}),
    )?;
    context_config(tx, id)
}

/// Archives the context and drops its saved session. Does nothing, and logs
/// nothing, when it is already archived.
pub fn archive_context(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    id: i64,
) -> Result<Context, StoreError> {
    let current = legacy_config(tx, id)?;
    authorize_write(tx, actor, current.agent_id)?;
    if current.status == "archived" {
        return Ok(current);
    }
    tx.execute(
        "UPDATE agent_context SET status = 'archived', session_ref = NULL, updated = ?1
         WHERE id = ?2",
        params![now, id],
    )?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "agent_context",
        id,
        "agent_context.archived",
        &json!({}),
    )?;
    context_config(tx, id)
}

/// Deletes a context for good. Allowed for an archived context and for one no
/// run ever used; refused while a run of it is queued, starting or running.
/// The runs that used it keep their history: their `context_id` is cleared and
/// the name stays on them (`context_deleted_name`), so a run page reads
/// "deleted context <name>". Does nothing, and logs nothing, when the context
/// is already gone (the caller gets `NotFound`).
pub fn delete_context(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    id: i64,
) -> Result<(), StoreError> {
    let current = legacy_config(tx, id)?;
    authorize_write(tx, actor, current.agent_id)?;
    let busy: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE context_id = ?1
                        AND status IN ('queued', 'starting', 'running'))",
        [id],
        |row| row.get(0),
    )?;
    if busy {
        return Err(conflict(
            "a run of this context is waiting or going; wait for it or cancel it first",
        ));
    }
    let used: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE context_id = ?1)",
        [id],
        |row| row.get(0),
    )?;
    if current.status != "archived" && (used || current.last_used.is_some()) {
        return Err(conflict(
            "archive the context first: only an archived or never-used context can be deleted",
        ));
    }
    tx.execute(
        "UPDATE run SET context_deleted_name = ?1, context_id = NULL WHERE context_id = ?2",
        params![current.name, id],
    )?;
    tx.execute("DELETE FROM agent_context WHERE id = ?1", [id])?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "agent_context",
        id,
        "agent_context.deleted",
        &json!({ "agent_id": current.agent_id, "name": current.name }),
    )?;
    Ok(())
}

/// What a context has been used for, for the settings page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Usage {
    pub context_id: i64,
    pub runs: i64,
    /// How many of those runs reported a cost.
    pub runs_with_cost: i64,
    /// The sum of the reported costs, in millionths of a dollar.
    pub cost_micros: i64,
    /// Up to [`USAGE_ISSUES`] issues the runs worked on, newest first, as
    /// `(project key, number)`.
    pub issues: Vec<(String, i64)>,
    /// How many different issues in all.
    pub issue_count: i64,
}

pub const USAGE_ISSUES: usize = 5;

/// [`Usage`] of every context of an agent (including archived ones). Readable
/// by whoever may read the agent's contexts.
pub fn usage_of_agent(
    conn: &Connection,
    reader: &Principal,
    agent_id: i64,
) -> Result<Vec<Usage>, StoreError> {
    require_agent_exists(conn, agent_id)?;
    authorize_read(conn, reader, agent_id)?;
    let mut stmt = conn.prepare(
        "SELECT c.id, COUNT(r.id), COUNT(r.cost_micros), COALESCE(SUM(r.cost_micros), 0)
         FROM agent_context c LEFT JOIN run r ON r.context_id = c.id
         WHERE c.agent_id = ?1 GROUP BY c.id ORDER BY c.id",
    )?;
    let mut usages = stmt
        .query_map([agent_id], |row| {
            Ok(Usage {
                context_id: row.get(0)?,
                runs: row.get(1)?,
                runs_with_cost: row.get(2)?,
                cost_micros: row.get(3)?,
                issues: Vec::new(),
                issue_count: 0,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut issues = conn.prepare(
        "SELECT p.key, i.number FROM run r
         JOIN issue i ON i.id = r.issue_id JOIN project p ON p.id = i.project_id
         WHERE r.context_id = ?1 GROUP BY i.id ORDER BY MAX(r.id) DESC",
    )?;
    for usage in &mut usages {
        let all = issues
            .query_map([usage.context_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<Result<Vec<(String, i64)>, _>>()?;
        usage.issue_count = i64::try_from(all.len()).unwrap_or(i64::MAX);
        usage.issues = all.into_iter().take(USAGE_ISSUES).collect();
    }
    Ok(usages)
}

/// One change of a context's instructions, from the event log.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Revision {
    pub version: i64,
    pub by: String,
    pub time: i64,
}

/// The last `limit` versions of the instructions, newest first: who wrote each
/// and when. The old texts are not kept (events never hold them), and events
/// older than the retention window are gone, so the list can be short.
pub fn instruction_history(
    conn: &Connection,
    reader: &Principal,
    id: i64,
    limit: usize,
) -> Result<Vec<Revision>, StoreError> {
    let context = legacy_config(conn, id)?;
    authorize_read(conn, reader, context.agent_id)?;
    let mut stmt = conn.prepare(
        "SELECT COALESCE(json_extract(e.payload_json, '$.version'),
                        json_extract(e.payload_json, '$.instructions_version')), COALESCE(u.name, ''), e.time
         FROM event e LEFT JOIN user u ON u.id = e.actor_id
         WHERE e.entity_kind = 'agent_context' AND e.entity_id = ?1
           AND e.kind IN ('agent_context.created', 'agent_context.instructions_changed')
         ORDER BY e.id DESC LIMIT ?2",
    )?;
    let rows = stmt.query_map(
        params![id, i64::try_from(limit).unwrap_or(i64::MAX)],
        |row| {
            Ok(Revision {
                version: row.get::<_, Option<i64>>(0)?.unwrap_or_default().max(1),
                by: row.get(1)?,
                time: row.get(2)?,
            })
        },
    )?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Records that a run used the context and what session it left behind
/// (`None` leaves the saved session as it was). For the runner; it is
/// operational state, so it writes no event and checks no permission.
pub fn record_use(
    tx: &Transaction<'_>,
    now: i64,
    id: i64,
    run_id: i64,
    session_ref: Option<&str>,
) -> Result<Context, StoreError> {
    let current = context_config(tx, id)?;
    if current.status == "archived" {
        return Err(conflict("an archived context cannot be used"));
    }
    if let Some(reference) = session_ref
        && (reference.is_empty()
            || chars(reference) > MAX_SESSION_REF_CHARS
            || reference.contains('\0'))
    {
        return Err(invalid(format!(
            "the session reference must be 1-{MAX_SESSION_REF_CHARS} characters without NUL"
        )));
    }
    check_run_of(tx, &current, run_id)?;
    // Runs of a context go one at a time, so a run with a lower id than the one
    // that last used it is a late or repeated report of an older run.
    if newer_run_owns(&current, run_id) {
        return Ok(current);
    }
    // A question continues a saved session and never starts the one that is
    // saved. Nor is it the run that owns the context: a run that does work may
    // have been queued before it.
    // A chat is a session of its own to go on with, so it may start one.
    if crate::questions::is_question(tx, run_id)?
        && crate::card_chats::of_run(tx, run_id)?.is_none()
    {
        tx.execute(
            "UPDATE agent_context
             SET last_used = ?1,
                 session_ref = CASE WHEN session_ref IS NULL THEN NULL
                               ELSE COALESCE(?2, session_ref) END
             WHERE id = ?3",
            params![now, session_ref, id],
        )?;
        return context_config(tx, id);
    }
    // What a review leaves behind is not kept: the saved session stays the
    // one that did the work, for when the card is sent back.
    let session_ref = match session_ref {
        Some(_) if sits_out(tx, id, run_id)? => None,
        Some(session) if crate::threads::is_base(tx, id, session)? => None,
        other => other,
    };
    if !is_review(tx, run_id)? {
        crate::threads::note_work(tx, id)?;
    }
    tx.execute(
        "UPDATE agent_context
         SET last_used = ?1, last_run_id = ?2, session_ref = COALESCE(?3, session_ref)
         WHERE id = ?4",
        params![now, run_id, session_ref, id],
    )?;
    context_config(tx, id)
}

fn check_run_of(conn: &Connection, context: &Context, run_id: i64) -> Result<(), StoreError> {
    let run_agent: Option<i64> = conn
        .query_row("SELECT agent_id FROM run WHERE id = ?1", [run_id], |row| {
            row.get(0)
        })
        .optional()?;
    if run_agent == Some(context.agent_id) {
        Ok(())
    } else {
        Err(invalid("the run does not belong to the context's agent"))
    }
}

fn newer_run_owns(context: &Context, run_id: i64) -> bool {
    context.last_run_id.is_some_and(|last| last > run_id)
}

/// Records that `version` of the instructions went out in the first message of
/// `run_id`, so a resumed session is not told them again. Like [`record_use`]
/// it is operational state (no event) and ignores an older run.
pub fn mark_instructions_sent(
    tx: &Transaction<'_>,
    id: i64,
    run_id: i64,
    version: i64,
) -> Result<(), StoreError> {
    let current = context_config(tx, id)?;
    check_run_of(tx, &current, run_id)?;
    // A review's session is not kept, so the saved one was not told.
    if newer_run_owns(&current, run_id) || sits_out(tx, id, run_id)? {
        return Ok(());
    }
    tx.execute(
        "UPDATE agent_context SET instructions_sent_version = ?1 WHERE id = ?2",
        params![version, id],
    )?;
    Ok(())
}

/// The mark of the standing part of the first message the saved session was
/// last told; `None` when it was told none.
pub fn standing_sent(conn: &Connection, id: i64) -> Result<Option<String>, StoreError> {
    let mark: String = conn.query_row(
        "SELECT standing_sent FROM agent_context WHERE id = ?1",
        [id],
        |row| row.get(0),
    )?;
    Ok((!mark.is_empty()).then_some(mark))
}

/// Records the standing part that went out in the first message of `run_id`
/// (`""` for none). Guarded like [`mark_instructions_sent`].
pub fn mark_standing_sent(
    tx: &Transaction<'_>,
    id: i64,
    run_id: i64,
    mark: &str,
) -> Result<(), StoreError> {
    let current = context_config(tx, id)?;
    check_run_of(tx, &current, run_id)?;
    if newer_run_owns(&current, run_id) || sits_out(tx, id, run_id)? {
        return Ok(());
    }
    tx.execute(
        "UPDATE agent_context SET standing_sent = ?1 WHERE id = ?2",
        params![mark, id],
    )?;
    Ok(())
}

/// A person says that `version` of the instructions may be used in runs.
/// People only (an agent is refused). `Conflict` when the instructions changed
/// since the person looked, so what was read is what is approved. Approving
/// what is already usable (a person's own text, an approved version) changes
/// nothing and writes no event.
pub fn approve_instructions(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    id: i64,
    version: i64,
) -> Result<Context, StoreError> {
    if actor.role == Role::Agent {
        return Err(Rejection::Forbidden(
            "only a person can approve a context's instructions".into(),
        )
        .into());
    }
    let current = legacy_config(tx, id)?;
    if current.instructions_version != version {
        return Err(conflict(format!(
            "the instructions are at version {}, not {version}; read them again before approving",
            current.instructions_version
        )));
    }
    if current.status == "archived" {
        return Err(conflict("an archived context cannot be changed"));
    }
    if current.instructions_approved {
        return Ok(current);
    }
    tx.execute(
        "UPDATE agent_context
         SET instructions_approved_version = ?1, instructions_approved_by = ?2, updated = ?3
         WHERE id = ?4",
        params![version, actor.user_id, now, id],
    )?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "agent_context",
        id,
        "agent_context.instructions_approved",
        &json!({ "version": version, "by": actor.user_id }),
    )?;
    context_config(tx, id)
}

/// A run's resume failed and it starts the context fresh: the saved session is
/// dropped, the instructions count as not sent (a new session needs them) and
/// the restart is counted and logged. Ignores an older run.
pub fn restart_context(
    tx: &Transaction<'_>,
    now: i64,
    id: i64,
    run_id: i64,
) -> Result<Context, StoreError> {
    let current = context_config(tx, id)?;
    check_run_of(tx, &current, run_id)?;
    if newer_run_owns(&current, run_id) {
        return Ok(current);
    }
    tx.execute(
        "UPDATE agent_context
         SET session_ref = NULL, instructions_sent_version = 0, standing_sent = '',
             restarts = restarts + 1,
             restarted_at = ?1, last_used = ?1, last_run_id = ?2
         WHERE id = ?3",
        params![now, run_id, id],
    )?;
    // Aurora's own sessions are not in the log, so neither is their restart.
    let owned: bool = tx.query_row(
        "SELECT project_owned FROM agent_context WHERE id = ?1",
        [id],
        |row| row.get(0),
    )?;
    if !owned {
        emit_as(
            tx,
            now,
            None,
            None,
            "agent_context",
            id,
            "agent_context.restarted",
            &json!({ "run_id": run_id }),
        )?;
    }
    context_config(tx, id)
}

// ---- rules: which context a run uses ----

/// Rules an agent may have.
pub const MAX_RULES: usize = 50;

/// What a rule looks at on the issue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleKind {
    /// The issue has the label of that name.
    Label,
    /// The issue has the type of that name.
    IssueType,
}

impl RuleKind {
    fn as_str(self) -> &'static str {
        match self {
            RuleKind::Label => "label",
            RuleKind::IssueType => "issue_type",
        }
    }

    fn parse(text: &str) -> Option<RuleKind> {
        match text {
            "label" => Some(RuleKind::Label),
            "issue_type" => Some(RuleKind::IssueType),
            _ => None,
        }
    }
}

/// One condition and the context NAME it selects. Names are compared without
/// regard to case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub kind: RuleKind,
    pub value: String,
    pub context: String,
}

/// An agent's rules, first match wins, and the context name for an issue no
/// rule matches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    #[serde(default)]
    pub rules: Vec<Rule>,
    #[serde(default)]
    pub default_context: Option<String>,
}

fn clean_rules(new: Rules) -> Result<Rules, StoreError> {
    if new.rules.len() > MAX_RULES {
        return Err(invalid(format!("at most {MAX_RULES} rules")));
    }
    let mut rules = Vec::with_capacity(new.rules.len());
    for rule in new.rules {
        rules.push(Rule {
            kind: rule.kind,
            value: clean_name(&rule.value)?,
            context: clean_name(&rule.context)?,
        });
    }
    let default_context = new.default_context.as_deref().map(clean_name).transpose()?;
    Ok(Rules {
        rules,
        default_context,
    })
}

fn rules_of(conn: &Connection, agent_id: i64) -> Result<Rules, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT kind, value, context FROM agent_context_rule WHERE agent_id = ?1
         ORDER BY position",
    )?;
    let rows = stmt.query_map([agent_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut rules = Vec::new();
    for row in rows {
        let (kind, value, context) = row?;
        let kind = RuleKind::parse(&kind).ok_or_else(|| invalid("a stored rule has no kind"))?;
        rules.push(Rule {
            kind,
            value,
            context,
        });
    }
    let default_context = conn.query_row(
        "SELECT default_context FROM agent WHERE id = ?1",
        [agent_id],
        |row| row.get(0),
    )?;
    Ok(Rules {
        rules,
        default_context,
    })
}

pub fn get_rules(
    conn: &Connection,
    reader: &Principal,
    agent_id: i64,
) -> Result<Rules, StoreError> {
    require_agent_exists(conn, agent_id)?;
    authorize_read(conn, reader, agent_id)?;
    rules_of(conn, agent_id)
}

/// Replaces the agent's rules and default. The same permissions as writing a
/// context (a person, or the agent itself when it may manage contexts). A
/// change that changes nothing writes no event.
pub fn set_rules(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    agent_id: i64,
    new: Rules,
) -> Result<Rules, StoreError> {
    authorize_write(tx, actor, agent_id)?;
    let new = clean_rules(new)?;
    if rules_of(tx, agent_id)? == new {
        return Ok(new);
    }
    tx.execute(
        "DELETE FROM agent_context_rule WHERE agent_id = ?1",
        [agent_id],
    )?;
    for (index, rule) in new.rules.iter().enumerate() {
        tx.execute(
            "INSERT INTO agent_context_rule (agent_id, position, kind, value, context)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                agent_id,
                i64::try_from(index + 1).unwrap_or(i64::MAX),
                rule.kind.as_str(),
                rule.value,
                rule.context
            ],
        )?;
    }
    tx.execute(
        "UPDATE agent SET default_context = ?1 WHERE id = ?2",
        params![new.default_context, agent_id],
    )?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "agent",
        agent_id,
        "agent.context_rules_changed",
        &json!({ "rules": new.rules.len(), "default_context": new.default_context }),
    )?;
    Ok(new)
}

/// How a run's context is named in the request that starts it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Pick {
    /// Nobody chose: the agent's own rules decide.
    #[default]
    Auto,
    /// A person chose one of the agent's contexts.
    Id(i64),
    /// A person named a context; it is made when it does not exist.
    Name(String),
}

/// The context of a new run and why.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Choice {
    pub context: Option<i64>,
    /// Short words for the run page: `chosen by hand`, `single-context
    /// agent`, `rule 2 (label "ui")`, `default context`. `None` without a
    /// context.
    pub reason: Option<String>,
    /// A rule or the default names a context that cannot be used (archived).
    /// The run does not start; say why.
    pub problem: Option<String>,
}

struct Facts {
    labels: Vec<String>,
    issue_type: String,
}

fn issue_facts(conn: &Connection, issue_id: i64) -> Result<Facts, StoreError> {
    let issue_type: String = conn.query_row(
        "SELECT t.name FROM issue i JOIN issue_type t ON t.id = i.type_id WHERE i.id = ?1",
        [issue_id],
        |row| row.get(0),
    )?;
    let mut stmt = conn.prepare(
        "SELECT l.name FROM issue_label il JOIN label l ON l.id = il.label_id
         WHERE il.issue_id = ?1",
    )?;
    let labels = stmt
        .query_map([issue_id], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Facts { labels, issue_type })
}

fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// The first rule that matches, with its 1-based number, else the default.
fn target_name(rules: &Rules, facts: &Facts) -> Option<(String, String)> {
    for (index, rule) in rules.rules.iter().enumerate() {
        let hit = match rule.kind {
            RuleKind::Label => facts.labels.iter().any(|l| same_name(l, &rule.value)),
            RuleKind::IssueType => same_name(&facts.issue_type, &rule.value),
        };
        if hit {
            let what = match rule.kind {
                RuleKind::Label => "label",
                RuleKind::IssueType => "issue type",
            };
            return Some((
                rule.context.clone(),
                format!("rule {} ({what} {:?})", index + 1, rule.value),
            ));
        }
    }
    rules
        .default_context
        .clone()
        .map(|name| (name, "default context".to_string()))
}

/// Preview legacy routing without creating a session or changing an issue.
pub(crate) fn suggested_tags(
    conn: &Connection,
    project: i64,
    agent: i64,
    mode: &str,
    name: &str,
) -> Result<Vec<crate::project_contexts::SuggestedIssue>, StoreError> {
    let rules = rules_of(conn, agent)?;
    let mut stmt = conn.prepare(
        "SELECT i.id, i.number, i.title FROM issue i JOIN agent a ON a.user_id = i.assignee_id
         WHERE i.project_id = ?1 AND a.id = ?2 AND i.archived = 0 AND i.context_id IS NULL
         ORDER BY i.updated DESC, i.id DESC LIMIT 200",
    )?;
    let rows = stmt.query_map(params![project, agent], |row| {
        Ok((row.get::<_, i64>(0)?, row.get(1)?, row.get(2)?))
    })?;
    let mut suggested = Vec::new();
    for row in rows {
        let (id, number, title) = row?;
        if mode == "single"
            || target_name(&rules, &issue_facts(conn, id)?)
                .is_some_and(|(target, _)| same_name(&target, name))
        {
            suggested.push(crate::project_contexts::SuggestedIssue { number, title });
        }
    }
    Ok(suggested)
}

/// The agent's context of that name, active or archived: `(id, active)`.
fn find_by_name(
    conn: &Connection,
    agent_id: i64,
    name: &str,
) -> Result<Option<(i64, bool)>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT id, status = 'active' FROM agent_context
             WHERE agent_id = ?1 AND project_owned = 0 AND lower(name) = lower(?2) ORDER BY name = ?2 DESC, id LIMIT 1",
            params![agent_id, name],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

fn make_context(
    tx: &Transaction<'_>,
    now: i64,
    agent_id: i64,
    name: &str,
    creator: i64,
    by_rule: bool,
) -> Result<i64, StoreError> {
    let id = next_id(tx)?;
    tx.execute(
        "INSERT INTO agent_context (id, agent_id, name, created_by, created, updated,
                                    instructions_by, created_by_rule)
         VALUES (?6, ?1, ?2, ?3, ?4, ?4, ?3, ?5)",
        params![agent_id, name, creator, now, by_rule, id],
    )?;
    emit_as(
        tx,
        now,
        Some(creator),
        None,
        "agent_context",
        id,
        "agent_context.created",
        &json!({
            "agent_id": agent_id,
            "name": name,
            "instructions_chars": 0,
            "instructions_version": 1,
            "by_rule": by_rule,
        }),
    )?;
    Ok(id)
}

/// The context a new run of `agent_id` for `issue_id` uses, and why.
///
/// In this order: the one a person picked (by id, or by name, made when it
/// does not exist); a single-context agent's only context (made on first need,
/// named by the rule that matches, else `main`); the first rule that matches
/// the issue; the agent's default; no context. A name a rule or the default
/// gives that does not exist is made, empty and marked as made by a rule. One
/// a rule gives that is archived is a [`Choice::problem`], never another
/// context in its place; the same by a person is an error.
pub fn choose_context(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    agent_id: i64,
    issue_id: i64,
    pick: &Pick,
) -> Result<Choice, StoreError> {
    let (mode, user_id): (String, i64) = tx.query_row(
        "SELECT context_mode, user_id FROM agent WHERE id = ?1",
        [agent_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let single = mode == "single";
    let by = |reason: &str| Choice {
        context: None,
        reason: Some(reason.to_string()),
        problem: None,
    };
    let own_active = |id: i64| -> Result<Choice, StoreError> {
        let context = legacy_config(tx, id)?;
        if context.agent_id != agent_id {
            return Err(invalid("the context belongs to another agent"));
        }
        if context.status == "archived" {
            return Err(conflict("an archived context cannot be used"));
        }
        Ok(Choice {
            context: Some(id),
            ..by("chosen by hand")
        })
    };
    let only: Option<i64> = if single {
        tx.query_row(
            "SELECT id FROM agent_context WHERE agent_id = ?1 AND status = 'active' AND project_owned = 0
             ORDER BY id LIMIT 1",
            [agent_id],
            |row| row.get(0),
        )
        .optional()?
    } else {
        None
    };
    let wanted = match pick {
        Pick::Id(id) => return own_active(*id),
        Pick::Name(name) => Some((clean_name(name)?, "chosen by hand".to_string(), false)),
        Pick::Auto => {
            let facts = issue_facts(tx, issue_id)?;
            target_name(&rules_of(tx, agent_id)?, &facts).map(|(name, why)| (name, why, true))
        }
    };
    if single {
        // One lasting context: whatever names another context is noted, not followed.
        if let Some(id) = only {
            let reason = match (&wanted, context_config(tx, id)?) {
                (Some((name, why, _)), context) if !same_name(name, &context.name) => {
                    format!("single-context agent ({why} named {name:?}, which is not its context)")
                }
                _ => "single-context agent".to_string(),
            };
            return Ok(Choice {
                context: Some(id),
                ..by(&reason)
            });
        }
        let (name, why, by_rule) = match wanted {
            Some(wanted) => wanted,
            None => (
                free_main_name(tx, agent_id)?,
                "single-context agent".to_string(),
                false,
            ),
        };
        return named(
            tx,
            now,
            actor.unwrap_or(user_id),
            agent_id,
            &name,
            &why,
            by_rule,
        );
    }
    let Some((name, why, by_rule)) = wanted else {
        return Ok(Choice::default());
    };
    named(
        tx,
        now,
        actor.unwrap_or(user_id),
        agent_id,
        &name,
        &why,
        by_rule,
    )
}

/// A name's context: used when active, made when missing, a problem (rule) or
/// an error (person) when archived.
fn named(
    tx: &Transaction<'_>,
    now: i64,
    creator: i64,
    agent_id: i64,
    name: &str,
    why: &str,
    by_rule: bool,
) -> Result<Choice, StoreError> {
    match find_by_name(tx, agent_id, name)? {
        Some((id, true)) => Ok(Choice {
            context: Some(id),
            reason: Some(why.to_string()),
            problem: None,
        }),
        Some((_, false)) if by_rule => Ok(Choice {
            context: None,
            reason: None,
            problem: Some(format!(
                "{why} names the context {name:?}, which is archived; the run did not start. \
                 Change the rule or make the context again under another name"
            )),
        }),
        Some((_, false)) => Err(conflict(format!("the context {name:?} is archived"))),
        None => {
            let id = make_context(tx, now, agent_id, name, creator, by_rule)?;
            Ok(Choice {
                context: Some(id),
                reason: Some(if by_rule {
                    format!("{why}; context created by the rule")
                } else {
                    format!("{why}; context created")
                }),
                problem: None,
            })
        }
    }
}

/// The first of `main`, `main-2`, ... no context of the agent has, archived
/// ones included (they keep their names).
fn free_main_name(conn: &Connection, agent_id: i64) -> Result<String, StoreError> {
    let mut name = "main".to_string();
    let mut n = 1;
    while find_by_name(conn, agent_id, &name)?.is_some() {
        n += 1;
        name = format!("main-{n}");
    }
    Ok(name)
}

/// What a run does with its context, decided from the context as it is when
/// the run starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartPlan {
    /// The run continues the saved session.
    pub resume: bool,
    /// Instructions to put in the first message, and their version.
    pub instructions: Option<(String, i64)>,
    /// Something to say on the run (instructions held back).
    pub note: Option<String>,
}

/// Sent with a fresh session, and again on the next run after an edit; held
/// back until a person approves what an agent wrote.
pub fn plan_start(context: &Context) -> StartPlan {
    let resume = context.has_session;
    let mut plan = StartPlan {
        resume,
        instructions: None,
        note: None,
    };
    let due = !resume || context.instructions_version != context.instructions_sent_version;
    if due && !context.instructions.trim().is_empty() {
        if context.instructions_approved {
            plan.instructions = Some((context.instructions.clone(), context.instructions_version));
        } else {
            plan.note = Some(
                "the context's instructions were written by an agent and wait for a person's \
                 approval; they were not sent"
                    .to_string(),
            );
        }
    }
    plan
}

/// Whether the run leaves the saved session alone: a review does, unless the
/// session is its team's thread on the card and no work was done in it.
pub(crate) fn sits_out(
    conn: &Connection,
    context_id: i64,
    run_id: i64,
) -> Result<bool, StoreError> {
    Ok(is_review(conn, run_id)? && crate::threads::worked(conn, context_id)?.unwrap_or(true))
}

/// [`plan_start`] for the run `run_id`: a review never continues the session
/// that did the work, so it does not judge it from inside.
pub fn plan_run(
    conn: &Connection,
    context: &Context,
    run_id: i64,
) -> Result<StartPlan, StoreError> {
    if !sits_out(conn, context.id, run_id)? {
        let mut plan = plan_start(context);
        if !context.has_session
            && let Some(replaced) = crate::project_contexts::engine_replaced(conn, context.id)?
        {
            let why = format!("{replaced}, so this run started a new session");
            plan.note = Some(match plan.note {
                Some(held) => format!("{why}; {held}"),
                None => why.to_string(),
            });
        }
        if !context.has_session
            && let Some(why) = crate::threads::base_unused(conn, context.id)?
        {
            let why = format!("the team's base was not used: {why}");
            plan.note = Some(match plan.note {
                Some(held) => format!("{held}; {why}"),
                None => why,
            });
        }
        return Ok(plan);
    }
    let mut fresh = context.clone();
    fresh.has_session = false;
    let mut plan = plan_start(&fresh);
    if context.has_session {
        let why = "this run is a review, so it started a fresh session";
        plan.note = Some(match plan.note {
            Some(held) => format!("{why}; {held}"),
            None => why.to_string(),
        });
    }
    Ok(plan)
}

/// Whether the run acts as a review: asked for by a review request, or a
/// workflow step that calls itself a review or a validation (by its node's key
/// or role, by the block's key when it has no node, or by how its message
/// begins). The restart of a review is one too.
pub(crate) fn is_review(conn: &Connection, run_id: i64) -> Result<bool, StoreError> {
    let mut id = run_id;
    // A restart carries neither the trigger nor the workflow step over.
    while let Some(original) = conn
        .query_row("SELECT restart_of FROM run WHERE id = ?1", [id], |row| {
            row.get::<_, Option<i64>>(0)
        })
        .optional()?
        .flatten()
        .filter(|original| *original < id)
    {
        id = original;
    }
    let found: Option<(bool, String, String)> = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM event e WHERE e.id = r.trigger_event_id
                               AND e.kind IN ('review.opened', 'review.reviewer_requested')),
                    CASE WHEN COALESCE(r.workflow_node, '') <> ''
                         THEN r.workflow_node || ' ' || COALESCE(
                              (SELECT json_extract(n.body_json, '$.role') FROM workflow_node n
                               WHERE n.workflow_id = r.workflow_id
                                 AND n.node_key = r.workflow_node), '')
                         ELSE COALESCE(r.workflow_link, '') END,
                    COALESCE(r.workflow_message, '')
             FROM run r WHERE r.id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((requested, names, message)) = found else {
        return Ok(false);
    };
    let says_review = |text: &str| {
        let text = text.to_lowercase();
        text.contains("review") || text.contains("validat")
    };
    Ok(requested
        || says_review(&names)
        || message.split_whitespace().next().is_some_and(says_review))
}
