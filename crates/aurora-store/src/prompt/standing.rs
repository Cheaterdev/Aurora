//! The standing part of a first message: what holds for every run of a session
//! (the context's area, the other contexts, the project rules, how to work).
//! A resumed session is told it again only when its text changed.

use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};

use super::builtin::STANDING_LAYER;
use super::lang::{self, Vars};
use crate::StoreError;
use crate::areas;
use crate::projects::invalid;
use crate::write_limit::Limit;

pub(super) struct Standing {
    pub text: String,
    /// The text names the folders of the task's context.
    pub has_area: bool,
}

impl Standing {
    pub fn mark(&self) -> String {
        format!("{:x}", Sha256::digest(self.text.as_bytes()))
    }
}

pub(super) fn compose(
    conn: &Connection,
    vars: &Vars,
    project_id: i64,
    number: i64,
    context: Option<i64>,
    limit: Option<&Limit>,
) -> Result<Standing, StoreError> {
    let area = area(conn, context, limit)?;
    let has_area = area.is_some();
    let layer = lang::parse(STANDING_LAYER)
        .map_err(|err| invalid(format!("the built-in standing part: {err}")))?;
    let parts = [
        area,
        crate::follow_up::statement(conn, project_id, number, context)?,
        Some(lang::render(&layer, vars).text),
    ];
    let text = parts
        .iter()
        .flatten()
        .map(|part| part.trim())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n");
    Ok(Standing {
        text: format!("{text}\n"),
        has_area,
    })
}

/// The lines saying what a context owns, each starting with a line break.
pub(super) fn ownership(owns: &str, paths: &[String]) -> String {
    let mut text = String::new();
    if !owns.is_empty() {
        text.push_str(&format!("\nIt owns: {owns}"));
    }
    if !paths.is_empty() {
        let folders = areas::folder_summary(paths).join(", ");
        text.push_str(&format!("\nIts folders: {folders}"));
    }
    text
}

/// What the task's context owns, in words and folders; `None` without one.
pub(super) fn area(
    conn: &Connection,
    context: Option<i64>,
    limit: Option<&Limit>,
) -> Result<Option<String>, StoreError> {
    let found: Option<(String, String, String)> = conn
        .query_row(
            "SELECT name, owns, paths FROM project_context WHERE id = ?1 AND archived = 0",
            params![context],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((name, owns, raw)) = found else {
        return Ok(None);
    };
    // A limited run is told the folders of the limit it has.
    let paths = match limit {
        Some(limit) => limit.paths.clone(),
        None => serde_json::from_str(&raw).unwrap_or_default(),
    };
    let folders = |paths: &[String]| areas::folder_summary(paths).join(", ");
    let mut text = format!("## Your area\nThis task belongs to the context \"{name}\".");
    text.push_str(&ownership(&owns, &paths));
    match limit {
        Some(limit) if !limit.shared.is_empty() => text.push_str(&format!(
            "\nShared folders, which any context may change: {}",
            folders(&limit.shared)
        )),
        None if !paths.is_empty() => text.push_str(
            "\nKeep to these folders; if the work needs code outside them, say so in your \
             handoff comment.",
        ),
        _ => {}
    }
    Ok(Some(text))
}
