//! What a user chose for their own view of the pages. A user can only change
//! their own preference, so the functions take the acting user's id and no
//! other.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;

use crate::StoreError;
use crate::projects::{emit_as, invalid};

/// The colour theme of the pages.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Theme {
    /// Light or dark, as the system says.
    #[default]
    Auto,
    Light,
    Dark,
    /// Dark with an animated accent.
    Aurora,
}

impl Theme {
    pub const ALL: [Theme; 4] = [Theme::Auto, Theme::Light, Theme::Dark, Theme::Aurora];

    pub fn as_str(self) -> &'static str {
        match self {
            Theme::Auto => "auto",
            Theme::Light => "light",
            Theme::Dark => "dark",
            Theme::Aurora => "aurora",
        }
    }

    pub fn parse(text: &str) -> Option<Theme> {
        Theme::ALL.into_iter().find(|theme| theme.as_str() == text)
    }
}

/// The user's theme; [`Theme::Auto`] when they never chose one.
pub fn theme(conn: &Connection, user_id: i64) -> Result<Theme, StoreError> {
    let stored: Option<String> = conn
        .query_row(
            "SELECT theme FROM user_preference WHERE user_id = ?1",
            [user_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(stored.as_deref().and_then(Theme::parse).unwrap_or_default())
}

/// Stores the user's choice, with the `user.preference_changed` event in the
/// same transaction. Choosing what is already in effect writes nothing.
pub fn set_theme(
    tx: &Transaction<'_>,
    now: i64,
    user_id: i64,
    choice: &str,
) -> Result<Theme, StoreError> {
    let chosen = Theme::parse(choice)
        .ok_or_else(|| invalid("theme must be one of auto, light, dark or aurora"))?;
    if theme(tx, user_id)? == chosen {
        return Ok(chosen);
    }
    tx.execute(
        "INSERT INTO user_preference (user_id, theme) VALUES (?1, ?2)
         ON CONFLICT (user_id) DO UPDATE SET theme = excluded.theme",
        params![user_id, chosen.as_str()],
    )?;
    emit_as(
        tx,
        now,
        Some(user_id),
        None,
        "user",
        user_id,
        "user.preference_changed",
        &json!({ "theme": chosen.as_str() }),
    )?;
    Ok(chosen)
}
