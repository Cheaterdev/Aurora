//! What a run started by a coordinator agent is told about its project beyond
//! the task: the pinned notes, the latest handoffs and the state of the board.
//!
//! Everything here is read-only, bounded and deterministic: the same data
//! gives the same text. A worker gets none of it, and neither does an agent
//! that is not registered for the project, whatever its role: the notes and
//! the board are project data, and the allow-list decides who may read those.
//!
//! * Notes: the body of the pinned document, at most [`MAX_NOTES_BYTES`]; a
//!   longer one is cut at a character boundary and ends with a marker that
//!   names the limit and links the document.
//! * Handoffs: the last agent comment of each card in a completed column, the
//!   newest [`MAX_HANDOFFS`] of them, each reduced to its first line.
//! * Board state: the number of cards per state type, and the open cards that
//!   need a person (labelled `decision`, or waiting for confirmation), at most
//!   [`MAX_NEEDS_PERSON`].

use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

use super::context::iso8601;
use super::lang::cut_text;
use crate::StoreError;

/// The notes in a prompt are at most this many bytes of the document body.
pub const MAX_NOTES_BYTES: usize = 32 * 1024;
/// The handoff list has at most this many entries.
pub const MAX_HANDOFFS: usize = 20;
/// The "needs a person" list has at most this many entries.
pub const MAX_NEEDS_PERSON: usize = 20;
/// A handoff's first line is cut to this many characters.
const MAX_LINE_CHARS: usize = 200;
/// The label that marks a card as waiting for a person's decision.
pub const DECISION_LABEL: &str = "decision";

/// The values a coordinator's first message adds; empty for everybody else.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CoordinatorLayers {
    pub coordinator: bool,
    pub notes: String,
    pub handoffs: Vec<Value>,
    pub counts: Vec<Value>,
    pub needs_person: Vec<Value>,
    pub needs_person_omitted: i64,
    /// Something was cut to stay within the limits.
    pub truncated: bool,
}

/// `text` cut to [`MAX_NOTES_BYTES`] at a character boundary, with the marker
/// when it was cut. `link` is where the whole document is.
pub fn cap_notes(text: &str, link: &str) -> (String, bool) {
    if text.len() <= MAX_NOTES_BYTES {
        return (text.to_string(), false);
    }
    let mut end = MAX_NOTES_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (
        format!(
            "{}\n\n[The notes are longer than {} KiB and were cut here. Read the whole document: {link}]",
            text[..end].trim_end(),
            MAX_NOTES_BYTES / 1024
        ),
        true,
    )
}

fn first_line(body: &str) -> String {
    let line = body
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    cut_text(line, MAX_LINE_CHARS).unwrap_or_else(|| line.to_string())
}

/// The layers for a run of `agent_id` on a card of the project `project_id`
/// (key `key`). `base` is the server's public URL without a trailing slash.
pub fn layers_for(
    conn: &Connection,
    agent_id: i64,
    project_id: i64,
    key: &str,
    base: Option<&str>,
) -> Result<CoordinatorLayers, StoreError> {
    let role: Option<String> = conn
        .query_row("SELECT role FROM agent WHERE id = ?1", [agent_id], |row| {
            row.get(0)
        })
        .optional()?;
    if role.as_deref() != Some("coordinator") {
        return Ok(CoordinatorLayers::default());
    }
    let registered: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM agent_project WHERE agent_id = ?1 AND project_id = ?2)",
        params![agent_id, project_id],
        |row| row.get(0),
    )?;
    if !registered {
        return Ok(CoordinatorLayers::default());
    }
    project_layers(conn, project_id, key, base)
}

/// What [`layers_for`] tells, for a caller that has already decided who may
/// read the project.
pub(crate) fn project_layers(
    conn: &Connection,
    project_id: i64,
    key: &str,
    base: Option<&str>,
) -> Result<CoordinatorLayers, StoreError> {
    let url = |path: String| match base {
        Some(base) => format!("{base}{path}"),
        None => path,
    };
    let mut layers = CoordinatorLayers {
        coordinator: true,
        ..CoordinatorLayers::default()
    };

    let pinned: Option<(i64, String)> = conn
        .query_row(
            "SELECT d.id, d.body FROM project p JOIN document d ON d.id = p.notes_document_id
             WHERE p.id = ?1 AND d.archived = 0",
            [project_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((id, body)) = pinned {
        let (text, cut) = cap_notes(&body, &url(format!("/p/{key}/documents/{id}")));
        layers.notes = text;
        layers.truncated |= cut;
    }

    {
        let mut stmt = conn.prepare(
            "SELECT i.number, i.title, c.id, c.created, c.body
             FROM issue i
             JOIN \"column\" col ON col.id = i.column_id
             JOIN comment c ON c.id = (
                 SELECT MAX(c2.id) FROM comment c2 JOIN user u2 ON u2.id = c2.author_id
                 WHERE c2.issue_id = i.id AND c2.deleted IS NULL
                   -- A human team's card is reported by its members.
                   AND (u2.kind = 'agent' OR EXISTS (
                            SELECT 1 FROM human_team_member m
                            WHERE m.team_user_id = i.assignee_id AND m.user_id = c2.author_id)))
             WHERE i.project_id = ?1 AND i.archived = 0 AND col.state_type = 'completed'
             ORDER BY c.created DESC, c.id DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![project_id, MAX_HANDOFFS as i64], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (number, title, comment, created, body) = row?;
            layers.handoffs.push(json!({
                "key": format!("{key}-{number}"),
                "title": title,
                "url": url(format!("/p/{key}/{number}#comment-{comment}")),
                "created": iso8601(created),
                "line": first_line(&body),
            }));
        }
    }

    {
        let mut counted = std::collections::HashMap::new();
        let mut stmt = conn.prepare(
            "SELECT col.state_type, COUNT(*) FROM issue i
             JOIN \"column\" col ON col.id = i.column_id
             WHERE i.project_id = ?1 AND i.archived = 0 GROUP BY col.state_type",
        )?;
        let rows = stmt.query_map([project_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (state, count) = row?;
            counted.insert(state, count);
        }
        for state in [
            "idea",
            "proposal",
            "backlog",
            "unstarted",
            "started",
            "completed",
            "canceled",
        ] {
            layers.counts.push(json!({
                "state_type": state,
                "count": counted.get(state).copied().unwrap_or(0),
            }));
        }
    }

    {
        let mut stmt = conn.prepare(
            "SELECT i.number, i.title,
                    COALESCE(ic.state = 'ready', 0),
                    EXISTS (SELECT 1 FROM issue_label il JOIN label l ON l.id = il.label_id
                            WHERE il.issue_id = i.id AND l.name = ?3 COLLATE NOCASE)
             FROM issue i
             JOIN \"column\" col ON col.id = i.column_id
             LEFT JOIN issue_confirmation ic ON ic.issue_id = i.id
             WHERE i.project_id = ?1 AND i.archived = 0
               AND col.state_type NOT IN ('completed', 'canceled')
               AND (COALESCE(ic.state = 'ready', 0)
                    OR EXISTS (SELECT 1 FROM issue_label il JOIN label l ON l.id = il.label_id
                               WHERE il.issue_id = i.id AND l.name = ?3 COLLATE NOCASE))
             ORDER BY i.number LIMIT ?2",
        )?;
        let rows = stmt.query_map(
            params![project_id, (MAX_NEEDS_PERSON + 1) as i64, DECISION_LABEL],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, bool>(2)?,
                    row.get::<_, bool>(3)?,
                ))
            },
        )?;
        for row in rows {
            let (number, title, waiting, decision) = row?;
            if layers.needs_person.len() == MAX_NEEDS_PERSON {
                layers.needs_person_omitted = 1;
                layers.truncated = true;
                break;
            }
            let reason = match (waiting, decision) {
                (true, true) => "waiting for confirmation; labelled decision",
                (true, false) => "waiting for confirmation",
                _ => "labelled decision",
            };
            layers.needs_person.push(json!({
                "key": format!("{key}-{number}"),
                "title": title,
                "reason": reason,
            }));
        }
        if layers.needs_person_omitted > 0 {
            let total: i64 = conn.query_row(
                "SELECT COUNT(*) FROM issue i
                 JOIN \"column\" col ON col.id = i.column_id
                 LEFT JOIN issue_confirmation ic ON ic.issue_id = i.id
                 WHERE i.project_id = ?1 AND i.archived = 0
                   AND col.state_type NOT IN ('completed', 'canceled')
                   AND (COALESCE(ic.state = 'ready', 0)
                        OR EXISTS (SELECT 1 FROM issue_label il JOIN label l ON l.id = il.label_id
                                   WHERE il.issue_id = i.id AND l.name = ?2 COLLATE NOCASE))",
                params![project_id, DECISION_LABEL],
                |row| row.get(0),
            )?;
            layers.needs_person_omitted = total - MAX_NEEDS_PERSON as i64;
        }
    }
    Ok(layers)
}
