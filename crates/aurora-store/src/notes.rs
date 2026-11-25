//! Coordinator notes: one document of a project, pinned as the notes a
//! coordinating agent starts from.
//!
//! * The pin is `project.notes_document_id`. A project has at most one pinned
//!   document; pinning another replaces it (one event). The document must
//!   belong to the project and must not be archived.
//! * Only an owner pins and unpins. Agents and members are refused.
//! * Archiving the pinned document unpins it in the same transaction, with
//!   its own event, so the pin never points at a hidden document.
//! * Reading who may see the notes is the document API's job: the pin only
//!   says which document it is.
//!
//! Events (entity kind `project`): `project.notes_pinned`
//! `{document_id, title, previous?}` and `project.notes_unpinned`
//! `{document_id, reason}` where reason is `unpinned` or `archived`.

use rusqlite::{Connection, OptionalExtension, Transaction};
use serde::Serialize;
use serde_json::json;

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::projects::{Rejection, conflict, emit, get_project, not_found};

/// The pinned document of a project, as the project page and the API show it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PinnedNotes {
    pub document_id: i64,
    pub title: String,
    /// Characters of the body.
    pub chars: i64,
    pub revision: i64,
    /// When the document last changed, in milliseconds.
    pub updated: i64,
}

/// What a project says about its notes: `pinned` is `None` when nothing is pinned.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NotesInfo {
    pub project: String,
    pub pinned: Option<PinnedNotes>,
}

fn require_owner(actor: &Principal) -> Result<(), StoreError> {
    if actor.role == Role::Owner {
        Ok(())
    } else {
        Err(Rejection::Forbidden("only an owner can pin coordinator notes".into()).into())
    }
}

fn pinned_id(conn: &Connection, project_id: i64) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT notes_document_id FROM project WHERE id = ?1",
            [project_id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten())
}

/// The pinned notes of the project with this key.
pub fn info(conn: &Connection, key: &str) -> Result<NotesInfo, StoreError> {
    let project = get_project(conn, key)?;
    let pinned = match pinned_id(conn, project.id)? {
        Some(id) => conn
            .query_row(
                "SELECT id, title, length(body), revision, updated FROM document WHERE id = ?1",
                [id],
                |row| {
                    Ok(PinnedNotes {
                        document_id: row.get(0)?,
                        title: row.get(1)?,
                        chars: row.get(2)?,
                        revision: row.get(3)?,
                        updated: row.get(4)?,
                    })
                },
            )
            .optional()?,
        None => None,
    };
    Ok(NotesInfo {
        project: project.key,
        pinned,
    })
}

/// Pins a document of the project as its coordinator notes, replacing a
/// pinned one. Pinning what is already pinned writes nothing. Errors: not an
/// owner (forbidden), a document of another project or none (not found), an
/// archived document (conflict).
pub fn pin(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    document_id: i64,
) -> Result<NotesInfo, StoreError> {
    require_owner(actor)?;
    let project = get_project(tx, key)?;
    let found: Option<(String, bool)> = tx
        .query_row(
            "SELECT title, archived FROM document WHERE id = ?1 AND project_id = ?2",
            [document_id, project.id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (title, archived) = found.ok_or_else(|| not_found("document"))?;
    if archived {
        return Err(conflict("an archived document cannot be the notes"));
    }
    let previous = pinned_id(tx, project.id)?;
    if previous == Some(document_id) {
        return info(tx, key);
    }
    tx.execute(
        "UPDATE project SET notes_document_id = ?1 WHERE id = ?2",
        [document_id, project.id],
    )?;
    let mut payload = json!({ "document_id": document_id, "title": title });
    if let (Some(previous), Some(map)) = (previous, payload.as_object_mut()) {
        map.insert("previous".into(), json!(previous));
    }
    emit(
        tx,
        now,
        actor,
        project.id,
        "project",
        project.id,
        "project.notes_pinned",
        &payload,
    )?;
    info(tx, key)
}

/// Removes the pin. Nothing pinned writes nothing. Owners only.
pub fn unpin(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
) -> Result<NotesInfo, StoreError> {
    require_owner(actor)?;
    let project = get_project(tx, key)?;
    release(tx, now, actor, project.id, None, "unpinned")?;
    info(tx, key)
}

/// Clears the pin of `project_id` when it points at `document_id` (any
/// document when `None`) and records why. Used by [`unpin`] and when a
/// document is archived.
pub(crate) fn release(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    document_id: Option<i64>,
    reason: &str,
) -> Result<(), StoreError> {
    let Some(pinned) = pinned_id(tx, project_id)? else {
        return Ok(());
    };
    if document_id.is_some_and(|id| id != pinned) {
        return Ok(());
    }
    tx.execute(
        "UPDATE project SET notes_document_id = NULL WHERE id = ?1",
        [project_id],
    )?;
    emit(
        tx,
        now,
        actor,
        project_id,
        "project",
        project_id,
        "project.notes_unpinned",
        &json!({ "document_id": pinned, "reason": reason }),
    )?;
    Ok(())
}
