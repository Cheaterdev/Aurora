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
//!   instructions_version}`
//! * `agent_context.renamed` `{from, to}`
//! * `agent_context.instructions_changed` `{version, chars}`
//! * `agent_context.reset` `{}`: the saved session was dropped
//! * `agent_context.archived` `{}`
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
    /// Whether a saved session is held. Always shown.
    pub has_session: bool,
    /// The opaque saved session; `None` for an agent reader.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_ref: Option<String>,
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

fn clean_name(name: &str) -> Result<String, StoreError> {
    let name = name.trim();
    if (1..=MAX_NAME_CHARS).contains(&chars(name)) && !name.chars().any(char::is_control) {
        Ok(name.to_string())
    } else {
        Err(invalid(format!(
            "name must be 1-{MAX_NAME_CHARS} characters without control characters"
        )))
    }
}

fn clean_instructions(text: &str) -> Result<String, StoreError> {
    if chars(text) > MAX_INSTRUCTIONS_CHARS || text.contains('\0') {
        return Err(invalid(format!(
            "instructions must be at most {MAX_INSTRUCTIONS_CHARS} characters without NUL"
        )));
    }
    Ok(text.to_string())
}

const SELECT: &str = "SELECT c.id, c.agent_id, c.name, c.status, c.created, c.updated,
        c.last_used, c.last_run_id, c.instructions, c.instructions_version, c.session_ref,
        cu.id, cu.name, cu.kind, iu.id, iu.name, iu.kind
     FROM agent_context c
     JOIN user cu ON cu.id = c.created_by
     JOIN user iu ON iu.id = c.instructions_by";

fn context_row(row: &Row<'_>) -> rusqlite::Result<Context> {
    let session_ref: Option<String> = row.get(10)?;
    Ok(Context {
        id: row.get(0)?,
        agent_id: row.get(1)?,
        name: row.get(2)?,
        status: row.get(3)?,
        created: row.get(4)?,
        updated: row.get(5)?,
        last_used: row.get(6)?,
        last_run_id: row.get(7)?,
        instructions: row.get(8)?,
        instructions_version: row.get(9)?,
        has_session: session_ref.is_some(),
        session_ref,
        created_by: Author {
            id: row.get(11)?,
            name: row.get(12)?,
            kind: row.get(13)?,
        },
        instructions_by: Author {
            id: row.get(14)?,
            name: row.get(15)?,
            kind: row.get(16)?,
        },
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

pub fn get_context(conn: &Connection, reader: &Principal, id: i64) -> Result<Context, StoreError> {
    let context = context_config(conn, id)?;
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
        "{SELECT} WHERE c.agent_id = ?1 AND (?2 OR c.status = 'active') ORDER BY c.id"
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
            "SELECT COUNT(*) FROM agent_context WHERE agent_id = ?1 AND status = 'active'",
            [agent_id],
            |row| row.get(0),
        )?;
        if active > 0 {
            return Err(conflict(
                "the agent is single-context and already has its context",
            ));
        }
    }
    tx.execute(
        "INSERT INTO agent_context (agent_id, name, created_by, created, updated, instructions,
                                    instructions_by)
         VALUES (?1, ?2, ?3, ?4, ?4, ?5, ?3)",
        params![agent_id, name, actor.user_id, now, instructions],
    )
    .map_err(|err| {
        refusal(err, || {
            format!("the agent already has a context named {name:?}")
        })
    })?;
    let id = tx.last_insert_rowid();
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
    let current = context_config(tx, id)?;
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
    let current = context_config(tx, id)?;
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
    let current = context_config(tx, id)?;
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
    let run_agent: Option<i64> = tx
        .query_row("SELECT agent_id FROM run WHERE id = ?1", [run_id], |row| {
            row.get(0)
        })
        .optional()?;
    if run_agent != Some(current.agent_id) {
        return Err(invalid("the run does not belong to the context's agent"));
    }
    tx.execute(
        "UPDATE agent_context
         SET last_used = ?1, last_run_id = ?2, session_ref = COALESCE(?3, session_ref)
         WHERE id = ?4",
        params![now, run_id, session_ref, id],
    )?;
    context_config(tx, id)
}
