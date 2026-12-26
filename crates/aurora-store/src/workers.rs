//! Remote workers: machines that run agents for this server.
//!
//! The owner makes a one-time pairing code ([`create_pairing_code`]); the
//! worker program sends it back with its machine name and [`pair`] creates, in
//! one transaction, the worker row, a user of its own, a key of the kind
//! [`KeyKind::Worker`](crate::auth::KeyKind) bound to it and the first
//! version of its settings. That key reaches only the worker routes (the HTTP
//! layer checks [`Authenticated::worker`](crate::auth::Authenticated)).
//! [`revoke`] stops the key and the user for good and ends the leases of the
//! worker's active runs (`interrupted`, see [`crate::remote_runs`]).
//!
//! Settings are kept on the server, one row per change with a growing version
//! number, so the worker can tell a change from a repeat and the history is
//! kept. Every pairing, revocation and settings change writes its event
//! (`worker.paired`, `worker.revoked`, `worker.settings_changed`) in the same
//! transaction as the change. Repeating a change is harmless: revoking a
//! revoked worker and saving the settings it already has change nothing, and a
//! used pairing code is refused.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::StoreError;
use crate::auth::{self, Principal, sha256_hex};
use crate::failpoints::{self, Point};
use crate::projects::{Rejection, conflict, emit_as, invalid, not_found, refusal};

/// How long a pairing code can be used.
pub const PAIRING_CODE_LIFETIME_MS: i64 = 10 * 60 * 1000;
/// The lease a worker holds on a run unless its settings say otherwise.
pub const DEFAULT_LEASE_SECS: u32 = 5 * 60;
pub const MIN_LEASE_SECS: u32 = 30;
pub const MAX_LEASE_SECS: u32 = 24 * 60 * 60;
/// The most runs at once a setting may allow, for the worker or one tool.
pub const MAX_RUNS: u32 = 32;
const MAX_NAME_CHARS: usize = 100;
const MAX_TOOL_NAME_CHARS: usize = 40;
const MAX_PATH_CHARS: usize = 1024;
const MAX_VERSION_CHARS: usize = 100;
const MAX_ADDRESS_CHARS: usize = 100;
/// The most entries any one list or map in the settings may have.
const MAX_ENTRIES: usize = 200;
/// No 0/O or 1/I, so a code read aloud or from a screen is not mistaken.
const CODE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const CODE_CHARS: usize = 8;
const CODE_REFUSED: &str = "the pairing code is unknown, used or expired";

// ---- types ----

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Worker {
    pub id: i64,
    pub name: String,
    /// The user the worker acts as; it has no password and only the worker key.
    pub user_id: i64,
    /// The first characters of the worker's key, to recognise it in a list.
    pub key_prefix: String,
    /// The worker program's version, as it said when pairing.
    pub version: String,
    pub paired_by: Option<i64>,
    pub created: i64,
    pub revoked: Option<i64>,
    pub last_seen: Option<i64>,
    pub last_address: Option<String>,
}

impl Worker {
    pub fn is_revoked(&self) -> bool {
        self.revoked.is_some()
    }
}

/// A tool the owner added by hand: the name runs refer to and the command
/// that checks it is there (for example `mytool --version`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct CustomTool {
    pub name: String,
    pub test_command: String,
}

/// A worker's settings, edited on the server and sent to the worker with every
/// poll answer. Missing fields read as their defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `false`: paused. A paused worker claims nothing new; its runs finish.
    pub enabled: bool,
    /// Runs at once on the whole worker.
    pub max_runs: u32,
    /// Runs at once per tool name; a tool not listed is limited by `max_runs`.
    pub tool_runs: BTreeMap<String, u32>,
    /// The agents (by id) whose runs it takes. `None`: any agent placed on a
    /// worker; an empty list: none.
    pub agents: Option<Vec<i64>>,
    /// The projects (by key) whose runs it takes. `None`: any; empty: none.
    pub projects: Option<Vec<String>>,
    /// Where the worker keeps its clones, working copies and run folders.
    /// `None`: the worker's own default.
    pub work_dir: Option<String>,
    /// Tool name to the program to run instead of the one the worker found.
    pub tool_paths: BTreeMap<String, String>,
    pub custom_tools: Vec<CustomTool>,
    /// How long a claimed run stays the worker's without a heartbeat.
    pub lease_secs: u32,
    /// Project key to the clone address this worker uses for that project.
    pub clone_urls: BTreeMap<String, String>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            enabled: true,
            max_runs: 1,
            tool_runs: BTreeMap::new(),
            agents: None,
            projects: None,
            work_dir: None,
            tool_paths: BTreeMap::new(),
            custom_tools: Vec::new(),
            lease_secs: DEFAULT_LEASE_SECS,
            clone_urls: BTreeMap::new(),
        }
    }
}

/// One version of a worker's settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingsVersion {
    pub version: i64,
    pub settings: Settings,
    pub changed_by: Option<i64>,
    pub changed: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolStatus {
    Ok,
    Missing,
    Broken,
}

impl ToolStatus {
    fn as_str(self) -> &'static str {
        match self {
            ToolStatus::Ok => "ok",
            ToolStatus::Missing => "missing",
            ToolStatus::Broken => "broken",
        }
    }

    fn parse(text: &str) -> Option<ToolStatus> {
        Some(match text {
            "ok" => ToolStatus::Ok,
            "missing" => ToolStatus::Missing,
            "broken" => ToolStatus::Broken,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SignedIn {
    Yes,
    No,
    Unknown,
}

impl SignedIn {
    fn as_str(self) -> &'static str {
        match self {
            SignedIn::Yes => "yes",
            SignedIn::No => "no",
            SignedIn::Unknown => "unknown",
        }
    }

    fn parse(text: &str) -> Option<SignedIn> {
        Some(match text {
            "yes" => SignedIn::Yes,
            "no" => SignedIn::No,
            "unknown" => SignedIn::Unknown,
            _ => return None,
        })
    }
}

/// What a worker reported about one tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    pub version: String,
    pub path: String,
    pub status: ToolStatus,
    pub signed_in: SignedIn,
}

/// A pairing code, shown once.
#[derive(Clone, PartialEq, Eq)]
pub struct NewPairingCode {
    /// `ABCD-EFGH`.
    pub code: String,
    /// Unix milliseconds.
    pub expires: i64,
}

impl fmt::Debug for NewPairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NewPairingCode")
            .field("code", &"[redacted]")
            .field("expires", &self.expires)
            .finish()
    }
}

/// What [`pair`] made: the only time the worker key is available.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct Paired {
    pub worker: Worker,
    pub key: String,
    pub settings: SettingsVersion,
}

impl fmt::Debug for Paired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Paired")
            .field("worker", &self.worker)
            .field("key", &"[redacted]")
            .field("settings", &self.settings)
            .finish()
    }
}

/// What the worker program says about itself when it pairs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairRequest<'a> {
    pub code: &'a str,
    /// The machine name; it names the worker on the Workers page.
    pub name: &'a str,
    pub version: &'a str,
    /// Where the request came from, as the HTTP layer saw it.
    pub address: Option<&'a str>,
}

// ---- small checks ----

fn forbidden(reason: &str) -> StoreError {
    Rejection::Forbidden(reason.to_string()).into()
}

fn require_owner(actor: &Principal) -> Result<(), StoreError> {
    if actor.is_owner() {
        Ok(())
    } else {
        Err(forbidden("only the owner can manage workers"))
    }
}

/// Trimmed text of 1 to `max` characters without control characters.
fn clean_text(what: &str, text: &str, max: usize) -> Result<String, StoreError> {
    let text = text.trim();
    if (1..=max).contains(&text.chars().count()) && !text.chars().any(char::is_control) {
        Ok(text.to_string())
    } else {
        Err(invalid(format!(
            "{what} must be 1-{max} characters without control characters"
        )))
    }
}

/// Like [`clean_text`], but empty is allowed.
fn optional_text(what: &str, text: &str, max: usize) -> Result<String, StoreError> {
    if text.trim().is_empty() {
        Ok(String::new())
    } else {
        clean_text(what, text, max)
    }
}

fn tool_name(name: &str) -> Result<String, StoreError> {
    let name = name.trim();
    let ok = (1..=MAX_TOOL_NAME_CHARS).contains(&name.len())
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if ok {
        Ok(name.to_string())
    } else {
        Err(invalid(format!(
            "a tool name must be 1-{MAX_TOOL_NAME_CHARS} characters of A-Z a-z 0-9 . _ -"
        )))
    }
}

fn runs_limit(what: &str, value: u32) -> Result<u32, StoreError> {
    if (1..=MAX_RUNS).contains(&value) {
        Ok(value)
    } else {
        Err(invalid(format!("{what} must be 1 to {MAX_RUNS}")))
    }
}

fn not_too_many(what: &str, len: usize) -> Result<(), StoreError> {
    if len > MAX_ENTRIES {
        Err(invalid(format!("at most {MAX_ENTRIES} {what}")))
    } else {
        Ok(())
    }
}

/// Git credentials stay on the worker: an address with a password in it
/// (`https://user:secret@host/...`) would put one in the database and in
/// every poll answer.
fn clone_url(url: &str) -> Result<String, StoreError> {
    let url = clean_text("a clone address", url, MAX_PATH_CHARS)?;
    crate::projects::clean_repo_url("a clone address", Some(&url))?
        .ok_or_else(|| invalid("a clone address must not be empty"))
}

fn project_exists(conn: &Connection, key: &str) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM project WHERE key = ?1)",
        [key],
        |row| row.get(0),
    )?)
}

fn project_key(conn: &Connection, key: &str) -> Result<String, StoreError> {
    let key = key.trim().to_string();
    if project_exists(conn, &key)? {
        Ok(key)
    } else {
        Err(invalid(format!("there is no project {key}")))
    }
}

/// The settings as they will be stored: checked, trimmed, lists sorted and
/// without repeats, so equal settings compare equal.
fn normalized(conn: &Connection, s: &Settings) -> Result<Settings, StoreError> {
    let max_runs = runs_limit("runs at once", s.max_runs)?;
    not_too_many("tool limits", s.tool_runs.len())?;
    let mut tool_runs = BTreeMap::new();
    for (name, runs) in &s.tool_runs {
        tool_runs.insert(
            tool_name(name)?,
            runs_limit("runs at once for a tool", *runs)?,
        );
    }
    let agents = match &s.agents {
        None => None,
        Some(ids) => {
            not_too_many("agents", ids.len())?;
            let ids: BTreeSet<i64> = ids.iter().copied().collect();
            for id in &ids {
                let exists: bool = conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM agent WHERE id = ?1)",
                    [id],
                    |row| row.get(0),
                )?;
                if !exists {
                    return Err(invalid(format!("there is no agent {id}")));
                }
            }
            Some(ids.into_iter().collect())
        }
    };
    let projects = match &s.projects {
        None => None,
        Some(keys) => {
            not_too_many("projects", keys.len())?;
            let mut out = BTreeSet::new();
            for key in keys {
                out.insert(project_key(conn, key)?);
            }
            Some(out.into_iter().collect())
        }
    };
    let work_dir = match s.work_dir.as_deref().map(str::trim) {
        None | Some("") => None,
        Some(dir) => Some(clean_text("the working folder", dir, MAX_PATH_CHARS)?),
    };
    not_too_many("tool paths", s.tool_paths.len())?;
    let mut tool_paths = BTreeMap::new();
    for (name, path) in &s.tool_paths {
        tool_paths.insert(
            tool_name(name)?,
            clean_text("a tool path", path, MAX_PATH_CHARS)?,
        );
    }
    not_too_many("custom tools", s.custom_tools.len())?;
    let mut custom_tools = Vec::with_capacity(s.custom_tools.len());
    let mut seen = BTreeSet::new();
    for tool in &s.custom_tools {
        let name = tool_name(&tool.name)?;
        if !seen.insert(name.clone()) {
            return Err(invalid(format!("the custom tool {name} is listed twice")));
        }
        custom_tools.push(CustomTool {
            name,
            test_command: clean_text("a test command", &tool.test_command, MAX_PATH_CHARS)?,
        });
    }
    custom_tools.sort();
    if !(MIN_LEASE_SECS..=MAX_LEASE_SECS).contains(&s.lease_secs) {
        return Err(invalid(format!(
            "the lease must be {MIN_LEASE_SECS} to {MAX_LEASE_SECS} seconds"
        )));
    }
    not_too_many("clone addresses", s.clone_urls.len())?;
    let mut clone_urls = BTreeMap::new();
    for (key, url) in &s.clone_urls {
        clone_urls.insert(project_key(conn, key)?, clone_url(url)?);
    }
    Ok(Settings {
        enabled: s.enabled,
        max_runs,
        tool_runs,
        agents,
        projects,
        work_dir,
        tool_paths,
        custom_tools,
        lease_secs: s.lease_secs,
        clone_urls,
    })
}

// ---- reading ----

const WORKER_SELECT: &str = "SELECT w.id, w.name, w.user_id, k.prefix, w.version, w.paired_by,
        w.created, w.revoked, w.last_seen, w.last_address
    FROM workers w JOIN api_key k ON k.id = w.key_id";

fn worker_row(row: &Row<'_>) -> rusqlite::Result<Worker> {
    Ok(Worker {
        id: row.get(0)?,
        name: row.get(1)?,
        user_id: row.get(2)?,
        key_prefix: row.get(3)?,
        version: row.get(4)?,
        paired_by: row.get(5)?,
        created: row.get(6)?,
        revoked: row.get(7)?,
        last_seen: row.get(8)?,
        last_address: row.get(9)?,
    })
}

pub fn get_worker(conn: &Connection, id: i64) -> Result<Worker, StoreError> {
    conn.query_row(
        &format!("{WORKER_SELECT} WHERE w.id = ?1"),
        [id],
        worker_row,
    )
    .optional()?
    .ok_or_else(|| not_found("worker"))
}

/// Every worker, revoked ones included, oldest first.
pub fn list_workers(conn: &Connection) -> Result<Vec<Worker>, StoreError> {
    let mut stmt = conn.prepare(&format!("{WORKER_SELECT} ORDER BY w.id"))?;
    let rows = stmt.query_map([], worker_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The worker a user was made for, revoked or not.
pub fn worker_of_user(conn: &Connection, user_id: i64) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT id FROM workers WHERE user_id = ?1",
            [user_id],
            |row| row.get(0),
        )
        .optional()?)
}

fn settings_row(row: &Row<'_>) -> rusqlite::Result<SettingsVersion> {
    let text: String = row.get(1)?;
    let settings = serde_json::from_str(&text).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(err))
    })?;
    Ok(SettingsVersion {
        version: row.get(0)?,
        settings,
        changed_by: row.get(2)?,
        changed: row.get(3)?,
    })
}

/// The worker's current settings.
pub fn settings(conn: &Connection, worker_id: i64) -> Result<SettingsVersion, StoreError> {
    conn.query_row(
        "SELECT version, settings_json, changed_by, changed FROM worker_settings
         WHERE worker_id = ?1 ORDER BY version DESC LIMIT 1",
        [worker_id],
        settings_row,
    )
    .optional()?
    .ok_or_else(|| not_found("worker"))
}

/// Why a worker is no longer one a team's saved session can be continued on.
/// Being offline or paused is not: the worker is expected back.
pub(crate) enum Gone {
    Removed,
    NotTaking,
}

pub(crate) fn gone(
    conn: &Connection,
    worker_id: i64,
    agent_id: i64,
    project: &str,
) -> Result<Option<Gone>, StoreError> {
    if get_worker(conn, worker_id)?.is_revoked() {
        return Ok(Some(Gone::Removed));
    }
    let settings = settings(conn, worker_id)?.settings;
    let takes = settings
        .agents
        .as_ref()
        .is_none_or(|ids| ids.contains(&agent_id))
        && settings
            .projects
            .as_ref()
            .is_none_or(|keys| keys.iter().any(|key| key == project));
    Ok((!takes).then_some(Gone::NotTaking))
}

/// Every version of the worker's settings, newest first.
pub fn settings_history(
    conn: &Connection,
    worker_id: i64,
) -> Result<Vec<SettingsVersion>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT version, settings_json, changed_by, changed FROM worker_settings
         WHERE worker_id = ?1 ORDER BY version DESC",
    )?;
    let rows = stmt.query_map([worker_id], settings_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// What the worker last reported about its tools, by name.
pub fn list_tools(conn: &Connection, worker_id: i64) -> Result<Vec<(Tool, i64)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT name, version, path, status, signed_in, checked FROM worker_tools
         WHERE worker_id = ?1 ORDER BY name",
    )?;
    let rows = stmt.query_map([worker_id], |row| {
        let status: String = row.get(3)?;
        let signed_in: String = row.get(4)?;
        let bad = |at: usize, text: String| {
            rusqlite::Error::FromSqlConversionFailure(
                at,
                rusqlite::types::Type::Text,
                format!("unknown value {text}").into(),
            )
        };
        Ok((
            Tool {
                name: row.get(0)?,
                version: row.get(1)?,
                path: row.get(2)?,
                status: ToolStatus::parse(&status).ok_or_else(|| bad(3, status.clone()))?,
                signed_in: SignedIn::parse(&signed_in).ok_or_else(|| bad(4, signed_in.clone()))?,
            },
            row.get(5)?,
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// A run a worker holds now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeldRun {
    pub run_id: i64,
    /// The project key.
    pub project: String,
    pub issue_number: i64,
    /// The agent user's name.
    pub agent: String,
    /// `starting` or `running`.
    pub status: String,
}

/// The runs the worker holds (`starting` or `running`), oldest first.
pub fn held_runs(conn: &Connection, worker_id: i64) -> Result<Vec<HeldRun>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT r.id, p.key, i.number, u.name, r.status
         FROM run r JOIN project p ON p.id = r.project_id JOIN issue i ON i.id = r.issue_id
              JOIN agent a ON a.id = r.agent_id JOIN user u ON u.id = a.user_id
         WHERE r.worker_id = ?1 AND r.status IN ('starting', 'running') ORDER BY r.id",
    )?;
    let rows = stmt.query_map([worker_id], |row| {
        Ok(HeldRun {
            run_id: row.get(0)?,
            project: row.get(1)?,
            issue_number: row.get(2)?,
            agent: row.get(3)?,
            status: row.get(4)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

// ---- pairing ----

fn random_code() -> Result<String, StoreError> {
    let mut bytes = [0_u8; CODE_CHARS];
    getrandom::fill(&mut bytes).map_err(|_| StoreError::Random)?;
    let chars: String = bytes
        .iter()
        .map(|b| char::from(CODE_ALPHABET[usize::from(b & 0x1f)]))
        .collect();
    Ok(format!("{}-{}", &chars[..4], &chars[4..]))
}

/// The code as it is hashed: capitals, without the dash and spaces. `None` for
/// anything that cannot be a code we made.
fn code_digest(code: &str) -> Option<String> {
    let plain: String = code
        .chars()
        .filter(|c| *c != '-' && !c.is_whitespace())
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let ok = plain.len() == CODE_CHARS && plain.bytes().all(|b| CODE_ALPHABET.contains(&b));
    ok.then(|| sha256_hex(&plain))
}

/// Makes a pairing code, valid for [`PAIRING_CODE_LIFETIME_MS`] and usable
/// once. Owner only. Unused codes that have expired are dropped. Like a
/// session, a code is a short-lived credential and writes no event; the
/// pairing that uses it does.
pub fn create_pairing_code(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
) -> Result<NewPairingCode, StoreError> {
    require_owner(actor)?;
    tx.execute(
        "DELETE FROM pairing_codes WHERE used IS NULL AND expires <= ?1",
        [now],
    )?;
    let code = random_code()?;
    let digest = code_digest(&code).ok_or(StoreError::Random)?;
    let expires = now.saturating_add(PAIRING_CODE_LIFETIME_MS);
    tx.execute(
        "INSERT INTO pairing_codes (code_hash, created_by, created, expires)
         VALUES (?1, ?2, ?3, ?4)",
        params![digest, actor.user_id, now, expires],
    )?;
    Ok(NewPairingCode { code, expires })
}

/// Uses a pairing code: makes the worker, its user, its key and its first
/// settings, marks the code used and writes `worker.paired`, all in `tx`.
/// `Unauthorized` for a code that is unknown, used or expired (one answer for
/// all three); `Conflict` when a live worker already has the name.
pub fn pair(
    tx: &Transaction<'_>,
    now: i64,
    request: &PairRequest<'_>,
) -> Result<Paired, StoreError> {
    let refused = || StoreError::from(Rejection::Unauthorized(CODE_REFUSED.into()));
    let digest = code_digest(request.code).ok_or_else(refused)?;
    let (code_id, created_by): (i64, i64) = tx
        .query_row(
            "SELECT id, created_by FROM pairing_codes
             WHERE code_hash = ?1 AND used IS NULL AND expires > ?2",
            params![digest, now],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or_else(refused)?;
    let name = clean_text("a worker name", request.name, MAX_NAME_CHARS)?;
    let version = optional_text("a worker version", request.version, MAX_VERSION_CHARS)?;
    let address = request
        .address
        .map(|a| optional_text("an address", a, MAX_ADDRESS_CHARS))
        .transpose()?
        .filter(|a| !a.is_empty());
    let taken: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM workers WHERE name = ?1 COLLATE NOCASE AND revoked IS NULL)",
        [&name],
        |row| row.get(0),
    )?;
    if taken {
        return Err(conflict(format!(
            "a worker named {name} is already paired; revoke it first or use another name"
        )));
    }
    let user = auth::insert_user(
        tx,
        now,
        Some(created_by),
        &format!("worker {name}"),
        auth::Role::Agent,
        None,
    )?;
    let key = auth::create_worker_key(
        tx,
        now,
        Some(created_by),
        user.id,
        &format!("worker {name}"),
    )?;
    tx.execute(
        "INSERT INTO workers (name, user_id, key_id, version, paired_by, created, last_seen, last_address)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7)",
        params![name, user.id, key.info.id, version, created_by, now, address],
    )
    .map_err(|err| refusal(err, || format!("a worker named {name} is already paired")))?;
    let worker_id = tx.last_insert_rowid();
    let first = Settings::default();
    tx.execute(
        "INSERT INTO worker_settings (worker_id, version, settings_json, changed_by, changed)
         VALUES (?1, 1, ?2, ?3, ?4)",
        params![worker_id, serde_json::to_string(&first)?, created_by, now],
    )?;
    tx.execute(
        "UPDATE pairing_codes SET used = ?1, worker_id = ?2 WHERE id = ?3",
        params![now, worker_id, code_id],
    )?;
    let worker = get_worker(tx, worker_id)?;
    emit_as(
        tx,
        now,
        Some(created_by),
        None,
        "worker",
        worker_id,
        "worker.paired",
        &json!({
            "name": worker.name, "version": worker.version, "user_id": worker.user_id,
            "key_prefix": worker.key_prefix, "address": worker.last_address,
            "settings_version": 1,
        }),
    )?;
    failpoints::hit(Point::WorkerMidChange);
    Ok(Paired {
        worker,
        key: key.key,
        settings: settings(tx, worker_id)?,
    })
}

/// Revokes the worker: its key stops working, its user is switched off, its
/// active runs end `interrupted` with their keys revoked, and its name is
/// freed for a new pairing. Owner only. Revoking a revoked
/// worker changes nothing and writes no event.
pub fn revoke(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    worker_id: i64,
) -> Result<Worker, StoreError> {
    require_owner(actor)?;
    let worker = get_worker(tx, worker_id)?;
    if worker.is_revoked() {
        return Ok(worker);
    }
    let key_id: i64 = tx.query_row(
        "SELECT key_id FROM workers WHERE id = ?1",
        [worker_id],
        |row| row.get(0),
    )?;
    auth::revoke_key_as(tx, now, Some(actor.user_id), key_id)?;
    tx.execute(
        "UPDATE workers SET revoked = ?1 WHERE id = ?2",
        params![now, worker_id],
    )?;
    auth::retire_user(
        tx,
        worker.user_id,
        &format!("worker {} (revoked worker {})", worker.name, worker.id),
    )?;
    let interrupted = crate::remote_runs::end_worker_leases(tx, now, worker_id)?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "worker",
        worker_id,
        "worker.revoked",
        &json!({
            "name": worker.name, "key_prefix": worker.key_prefix,
            "interrupted_runs": interrupted,
        }),
    )?;
    failpoints::hit(Point::WorkerMidChange);
    get_worker(tx, worker_id)
}

// ---- settings ----

/// The top-level fields whose values differ, as `(old, new)` objects.
fn changed_fields(old: &Settings, new: &Settings) -> Result<(Value, Value), StoreError> {
    let old = serde_json::to_value(old)?;
    let new = serde_json::to_value(new)?;
    let mut before = serde_json::Map::new();
    let mut after = serde_json::Map::new();
    if let (Value::Object(old), Value::Object(new)) = (&old, &new) {
        for (field, value) in new {
            let was = old.get(field).cloned().unwrap_or(Value::Null);
            if &was != value {
                before.insert(field.clone(), was);
                after.insert(field.clone(), value.clone());
            }
        }
    }
    Ok((Value::Object(before), Value::Object(after)))
}

/// Saves new settings as the next version and writes
/// `worker.settings_changed` with the old and new values of what changed.
/// Owner only. `expected` is the version the editor started from: another
/// version is a `Conflict`, so two editors cannot overwrite each other
/// unseen. Saving the settings the worker already has (after the same
/// checks) changes nothing and returns the current version, so a repeat is
/// harmless. `Conflict` for a revoked worker.
pub fn update_settings(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    worker_id: i64,
    expected: Option<i64>,
    new: &Settings,
) -> Result<SettingsVersion, StoreError> {
    require_owner(actor)?;
    let worker = get_worker(tx, worker_id)?;
    if worker.is_revoked() {
        return Err(conflict("the worker is revoked"));
    }
    let current = settings(tx, worker_id)?;
    let new = normalized(tx, new)?;
    if new == current.settings {
        return Ok(current);
    }
    if let Some(expected) = expected
        && expected != current.version
    {
        return Err(conflict(format!(
            "the settings changed meanwhile (now version {}); reload and try again",
            current.version
        )));
    }
    let version = current.version + 1;
    tx.execute(
        "INSERT INTO worker_settings (worker_id, version, settings_json, changed_by, changed)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            worker_id,
            version,
            serde_json::to_string(&new)?,
            actor.user_id,
            now
        ],
    )?;
    let (old, changed) = changed_fields(&current.settings, &new)?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "worker",
        worker_id,
        "worker.settings_changed",
        &json!({ "name": worker.name, "version": version, "old": old, "new": changed }),
    )?;
    failpoints::hit(Point::WorkerMidChange);
    settings(tx, worker_id)
}

// ---- tools ----

/// Replaces what the worker reported about its tools. Status bookkeeping
/// like a key's `last_used`, so it writes no event; repeating it with the
/// same list changes nothing but `checked`. `Conflict` for a revoked worker.
pub fn record_tools(
    tx: &Transaction<'_>,
    now: i64,
    worker_id: i64,
    tools: &[Tool],
) -> Result<(), StoreError> {
    let worker = get_worker(tx, worker_id)?;
    if worker.is_revoked() {
        return Err(conflict("the worker is revoked"));
    }
    not_too_many("tools", tools.len())?;
    let mut clean = BTreeMap::new();
    for tool in tools {
        let name = tool_name(&tool.name)?;
        let row = (
            optional_text("a tool version", &tool.version, MAX_VERSION_CHARS)?,
            optional_text("a tool path", &tool.path, MAX_PATH_CHARS)?,
            tool.status,
            tool.signed_in,
        );
        if clean.insert(name.clone(), row).is_some() {
            return Err(invalid(format!("the tool {name} is listed twice")));
        }
    }
    tx.execute("DELETE FROM worker_tools WHERE worker_id = ?1", [worker_id])?;
    for (name, (version, path, status, signed_in)) in clean {
        tx.execute(
            "INSERT INTO worker_tools (worker_id, name, version, path, status, signed_in, checked)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                worker_id,
                name,
                version,
                path,
                status.as_str(),
                signed_in.as_str(),
                now
            ],
        )?;
    }
    Ok(())
}
