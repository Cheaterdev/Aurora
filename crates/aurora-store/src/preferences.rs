//! What a user chose for their own view of the pages. A user can only change
//! their own preference, so the functions take the acting user's id and no
//! other.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Map, Value};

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
    /// A softer, grey dark theme.
    Graphite,
}

impl Theme {
    pub const ALL: [Theme; 5] = [
        Theme::Auto,
        Theme::Light,
        Theme::Dark,
        Theme::Aurora,
        Theme::Graphite,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Theme::Auto => "auto",
            Theme::Light => "light",
            Theme::Dark => "dark",
            Theme::Aurora => "aurora",
            Theme::Graphite => "graphite",
        }
    }

    pub fn parse(text: &str) -> Option<Theme> {
        Theme::ALL.into_iter().find(|theme| theme.as_str() == text)
    }
}

/// The colour of links, primary buttons and focus rings. `Pearl` is the
/// component library's own black and white; the others replace its primary
/// colour.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Accent {
    Iris,
    Ember,
    Lime,
    Sky,
    Rose,
    #[default]
    Pearl,
}

impl Accent {
    pub const ALL: [Accent; 6] = [
        Accent::Iris,
        Accent::Ember,
        Accent::Lime,
        Accent::Sky,
        Accent::Rose,
        Accent::Pearl,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Accent::Iris => "iris",
            Accent::Ember => "ember",
            Accent::Lime => "lime",
            Accent::Sky => "sky",
            Accent::Rose => "rose",
            Accent::Pearl => "pearl",
        }
    }

    pub fn parse(text: &str) -> Option<Accent> {
        Accent::ALL
            .into_iter()
            .find(|accent| accent.as_str() == text)
    }
}

/// Everything a user chose about how the pages look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Appearance {
    pub theme: Theme,
    pub accent: Accent,
    /// A translucent sidebar. Kept stored for old data; the pages no longer
    /// draw it or offer it.
    pub glass: bool,
}

impl Default for Appearance {
    fn default() -> Self {
        Appearance {
            theme: Theme::default(),
            accent: Accent::default(),
            glass: true,
        }
    }
}

/// The settings to change; a `None` keeps what is stored.
#[derive(Debug, Clone, Copy, Default)]
pub struct AppearanceChange<'a> {
    pub theme: Option<&'a str>,
    pub accent: Option<&'a str>,
    pub glass: Option<bool>,
}

/// The user's settings; the defaults when they never chose any.
pub fn appearance(conn: &Connection, user_id: i64) -> Result<Appearance, StoreError> {
    let stored: Option<(String, String, bool)> = conn
        .query_row(
            "SELECT theme, accent, glass FROM user_preference WHERE user_id = ?1",
            [user_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    Ok(
        stored.map_or_else(Appearance::default, |(theme, accent, glass)| Appearance {
            theme: Theme::parse(&theme).unwrap_or_default(),
            accent: Accent::parse(&accent).unwrap_or_default(),
            glass,
        }),
    )
}

/// The user's theme; [`Theme::Auto`] when they never chose one.
pub fn theme(conn: &Connection, user_id: i64) -> Result<Theme, StoreError> {
    Ok(appearance(conn, user_id)?.theme)
}

/// Stores the user's choices, with one `user.preference_changed` event naming
/// what changed, in the same transaction. Choosing what is already in effect
/// writes nothing, and one refused value refuses the whole change.
pub fn set_appearance(
    tx: &Transaction<'_>,
    now: i64,
    user_id: i64,
    change: AppearanceChange<'_>,
) -> Result<Appearance, StoreError> {
    let old = appearance(tx, user_id)?;
    let mut new = old;
    if let Some(choice) = change.theme {
        new.theme = Theme::parse(choice)
            .ok_or_else(|| invalid("theme must be one of auto, light, dark, aurora or graphite"))?;
    }
    if let Some(choice) = change.accent {
        new.accent = Accent::parse(choice).ok_or_else(|| {
            invalid("accent must be one of iris, ember, lime, sky, rose or pearl")
        })?;
    }
    if let Some(glass) = change.glass {
        new.glass = glass;
    }

    let mut changed = Map::new();
    if new.theme != old.theme {
        changed.insert("theme".into(), new.theme.as_str().into());
    }
    if new.accent != old.accent {
        changed.insert("accent".into(), new.accent.as_str().into());
    }
    if new.glass != old.glass {
        changed.insert("glass".into(), new.glass.into());
    }
    if changed.is_empty() {
        return Ok(new);
    }
    tx.execute(
        "INSERT INTO user_preference (user_id, theme, accent, glass) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (user_id) DO UPDATE
         SET theme = excluded.theme, accent = excluded.accent, glass = excluded.glass",
        params![user_id, new.theme.as_str(), new.accent.as_str(), new.glass],
    )?;
    emit_as(
        tx,
        now,
        Some(user_id),
        None,
        "user",
        user_id,
        "user.preference_changed",
        &Value::Object(changed),
    )?;
    Ok(new)
}

/// How the board draws a project's ideas.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BoardView {
    /// A list of ideas, each with its progress and its tasks.
    #[default]
    Detailed,
    /// Each idea as a card in its column.
    Compact,
}

impl BoardView {
    pub fn as_str(self) -> &'static str {
        match self {
            BoardView::Detailed => "detailed",
            BoardView::Compact => "compact",
        }
    }

    pub fn parse(text: &str) -> Option<BoardView> {
        [BoardView::Detailed, BoardView::Compact]
            .into_iter()
            .find(|view| view.as_str() == text)
    }
}

/// What a user chose for the boards of all projects.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Board {
    pub view: BoardView,
    /// The tasks of the ideas are drawn as cards of their own too.
    pub task_cards: bool,
}

pub fn board(conn: &Connection, user_id: i64) -> Result<Board, StoreError> {
    let stored: Option<(String, bool)> = conn
        .query_row(
            "SELECT board_view, task_cards FROM user_preference WHERE user_id = ?1",
            [user_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    Ok(
        stored.map_or_else(Board::default, |(view, task_cards)| Board {
            view: BoardView::parse(&view).unwrap_or_default(),
            task_cards,
        }),
    )
}

/// As [`set_appearance`]: a `None` keeps what is stored, and choosing what is
/// already in effect writes nothing.
pub fn set_board(
    tx: &Transaction<'_>,
    now: i64,
    user_id: i64,
    view: Option<&str>,
    task_cards: Option<bool>,
) -> Result<Board, StoreError> {
    let old = board(tx, user_id)?;
    let mut new = old;
    if let Some(view) = view {
        new.view = BoardView::parse(view)
            .ok_or_else(|| invalid("the board's view must be detailed or compact"))?;
    }
    if let Some(task_cards) = task_cards {
        new.task_cards = task_cards;
    }
    let mut changed = Map::new();
    if new.view != old.view {
        changed.insert("board_view".into(), new.view.as_str().into());
    }
    if new.task_cards != old.task_cards {
        changed.insert("task_cards".into(), new.task_cards.into());
    }
    if changed.is_empty() {
        return Ok(new);
    }
    // The table's own default accent is not the one drawn for a user without a
    // row, so a first row takes the look in effect.
    let look = appearance(tx, user_id)?;
    tx.execute(
        "INSERT INTO user_preference (user_id, theme, accent, glass, board_view, task_cards)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT (user_id) DO UPDATE
         SET board_view = excluded.board_view, task_cards = excluded.task_cards",
        params![
            user_id,
            look.theme.as_str(),
            look.accent.as_str(),
            look.glass,
            new.view.as_str(),
            new.task_cards
        ],
    )?;
    emit_as(
        tx,
        now,
        Some(user_id),
        None,
        "user",
        user_id,
        "user.preference_changed",
        &Value::Object(changed),
    )?;
    Ok(new)
}

/// [`set_appearance`] for the theme alone.
pub fn set_theme(
    tx: &Transaction<'_>,
    now: i64,
    user_id: i64,
    choice: &str,
) -> Result<Theme, StoreError> {
    let change = AppearanceChange {
        theme: Some(choice),
        ..Default::default()
    };
    Ok(set_appearance(tx, now, user_id, change)?.theme)
}
