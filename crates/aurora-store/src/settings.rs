//! Server settings that an owner can change while the server runs, stored in
//! the `setting` table. A change and its `setting.changed` event are written
//! in one transaction; [`crate::Store::set_public_url`] adds the request id.
//!
//! The public address is the first such setting. A start flag or environment
//! variable (`--public-url`, `AURORA_PUBLIC_URL`) wins over the stored value;
//! [`LiveUrl`] holds both and is what every reader of the address asks, so a
//! change is seen without a restart.

use std::sync::{Arc, RwLock};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;

use crate::StoreError;
use crate::auth::Principal;
use crate::projects::{Rejection, emit_as, invalid};

/// The key of the public base URL.
pub const PUBLIC_URL: &str = "public_url";

/// Where the public address in effect comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddressSource {
    /// `--public-url` or `AURORA_PUBLIC_URL`; the stored value is ignored.
    Flag,
    /// The value an owner saved.
    Stored,
    /// Neither: links stay relative and workers are handed no runs.
    None,
}

impl AddressSource {
    pub fn as_str(self) -> &'static str {
        match self {
            AddressSource::Flag => "flag",
            AddressSource::Stored => "stored",
            AddressSource::None => "none",
        }
    }
}

/// The public address as the settings page shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicAddress {
    /// The address in effect, without a trailing slash.
    pub current: Option<String>,
    pub source: AddressSource,
    /// What an owner saved, also while a flag overrides it.
    pub stored: Option<String>,
}

/// The stored public address together with the event id it was read at, so
/// that two changes finishing out of order cannot leave the older value.
#[derive(Debug, Default)]
struct Seen {
    at_event: i64,
    value: Option<String>,
}

/// The public address as it is now; cheap to clone, all clones see a change.
#[derive(Debug, Clone)]
pub struct LiveUrl {
    flag: Option<String>,
    stored: Arc<RwLock<Seen>>,
}

impl LiveUrl {
    pub(crate) fn new(flag: Option<String>, at_event: i64, stored: Option<String>) -> LiveUrl {
        LiveUrl {
            flag,
            stored: Arc::new(RwLock::new(Seen {
                at_event,
                value: stored,
            })),
        }
    }

    /// The address in effect: the flag, else the stored value, else none.
    pub fn current(&self) -> Option<String> {
        self.address().current
    }

    pub fn address(&self) -> PublicAddress {
        let stored = self
            .stored
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .value
            .clone();
        let (current, source) = match (&self.flag, &stored) {
            (Some(flag), _) => (Some(flag.clone()), AddressSource::Flag),
            (None, Some(value)) => (Some(value.clone()), AddressSource::Stored),
            (None, None) => (None, AddressSource::None),
        };
        PublicAddress {
            current,
            source,
            stored,
        }
    }

    /// Takes a value read inside a committed write; an older read is ignored.
    pub(crate) fn observe(&self, at_event: i64, value: Option<String>) {
        let mut seen = self
            .stored
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if at_event >= seen.at_event {
            *seen = Seen { at_event, value };
        }
    }
}

/// The stored value of `key`; `None` when it was never set or was cleared.
pub fn get(conn: &Connection, key: &str) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row("SELECT value FROM setting WHERE key = ?1", [key], |row| {
            row.get::<_, Option<String>>(0)
        })
        .optional()?
        .flatten())
}

/// Checks a value for `key` and returns it as it is stored; a blank value
/// means clearing the setting.
fn checked(key: &str, value: Option<&str>) -> Result<Option<String>, StoreError> {
    let Some(value) = value.filter(|v| !v.trim().is_empty()) else {
        return Ok(None);
    };
    match key {
        PUBLIC_URL => crate::normalize_public_url(value)
            .map(Some)
            .map_err(|reason| invalid(format!("the public address {reason}"))),
        crate::artifacts::SETTING_MAX_FILE
        | crate::artifacts::SETTING_MAX_PROJECT
        | crate::artifacts::SETTING_DIR
        | crate::artifacts::SETTING_ENABLED => {
            crate::artifacts::check_setting(key, value).map(Some)
        }
        crate::team_base::FAR_COMMITS_SETTING => value
            .trim()
            .parse::<u64>()
            .ok()
            .filter(|n| *n <= crate::team_base::MAX_FAR_COMMITS)
            .map(|n| Some(n.to_string()))
            .ok_or_else(|| {
                invalid(format!(
                    "far_commits must be a whole number up to {}",
                    crate::team_base::MAX_FAR_COMMITS
                ))
            }),
        crate::thread_retention::KEEP_DAYS_SETTING => value
            .trim()
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=crate::thread_retention::MAX_KEEP_DAYS).contains(n))
            .map(|n| Some(n.to_string()))
            .ok_or_else(|| {
                invalid(format!(
                    "the days threads are kept must be a whole number from 1 to {}, or empty",
                    crate::thread_retention::MAX_KEEP_DAYS
                ))
            }),
        _ => Err(invalid(format!("there is no setting named {key:?}"))),
    }
}

/// Stores `value` for `key` (`None` or blank clears it) with one
/// `setting.changed` event in the same transaction. Only an owner may; a
/// value already in effect writes nothing. Returns the stored value.
pub fn set(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    value: Option<&str>,
) -> Result<Option<String>, StoreError> {
    if !actor.is_owner() {
        return Err(Rejection::Forbidden("only an owner can change server settings".into()).into());
    }
    let new = checked(key, value)?;
    let old = get(tx, key)?;
    if old == new {
        return Ok(new);
    }
    let id: i64 = tx.query_row(
        "INSERT INTO setting (key, value, updated) VALUES (?1, ?2, ?3)
         ON CONFLICT (key) DO UPDATE SET value = excluded.value, updated = excluded.updated
         RETURNING id",
        params![key, new, now],
        |row| row.get(0),
    )?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "setting",
        id,
        "setting.changed",
        &json!({ "key": key, "from": old, "to": new }),
    )?;
    Ok(new)
}
