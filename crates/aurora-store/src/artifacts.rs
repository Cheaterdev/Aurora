//! Artifacts of a card: results that are not source code (a screenshot, an
//! icon, a report, a build), each with revisions that are kept for good.
//!
//! An artifact is a name on a card (unique per card); every upload under it is
//! a numbered revision. A revision's content is one of
//!
//! * a **file** in the managed folder, named by the SHA-256 of its bytes, so
//!   equal files are stored once however many revisions use them, or
//! * an **external** reference (a URL or an immutable id) that Aurora keeps
//!   and never fetches.
//!
//! # Writing a file
//!
//! [`put_file`] writes the bytes to a temporary name, flushes, renames them to
//! `<folder>/<first two hex digits>/<hash>` and flushes the folder
//! ([`crate::fsio`]), so the final name only ever holds a whole file. The
//! caller does that *before* the transaction that adds the revision row: a
//! crash in between leaves a whole file no row points at (harmless, and found
//! again by the next upload of the same bytes), never a row without its file
//! and never half a file under a final name.
//!
//! # Limits and settings
//!
//! At most [`DEFAULT_MAX_FILE_BYTES`] (25 MiB) per file and
//! [`DEFAULT_MAX_PROJECT_BYTES`] (1 GiB) of revisions per project, counting
//! every revision that has its file (a repeated file counts again: simple and
//! on the safe side). Both, and the folder, are server settings
//! ([`SETTING_MAX_FILE`], [`SETTING_MAX_PROJECT`], [`SETTING_DIR`]); the folder
//! defaults to `artifacts` beside the database. External references have size
//! 0. A file that does not fit makes [`crate::artifact_retention`] remove older
//! ones in the same transaction, and is refused only when that is not enough.
//!
//! # Serving
//!
//! [`serving`] decides how a stored revision may be sent to a browser: only
//! media types on [`ALLOWED_MEDIA_TYPES`] are ever stated as such (anything
//! else goes out as `application/octet-stream`), and only plain raster images
//! and plain text go out inline; everything else, SVG and HTML included, is an
//! attachment. The HTTP layer adds `nosniff` and a sandboxing policy.
//!
//! # Events
//!
//! Entity kind `issue`, the card's id; delivery is at least once.
//!
//! * `artifact.created` `{artifact_id, name, kind}`
//! * `artifact.revision_added` `{artifact_id, revision_id, revision, storage,
//!   size, media_type, sha256, run_id}`; a new artifact emits both.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::Serialize;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::StoreError;
use crate::artifact_retention;
use crate::artifact_review::ApprovalState;
use crate::auth::Principal;
use crate::links::IssueRef;
use crate::projects::{Project, conflict, emit, get_project, invalid, not_found};
use crate::settings;

pub const DEFAULT_MAX_FILE_BYTES: i64 = 25 * 1024 * 1024;
pub const DEFAULT_MAX_PROJECT_BYTES: i64 = 1024 * 1024 * 1024;
/// Server settings (see [`crate::settings`]): bytes, bytes, an absolute path.
pub const SETTING_MAX_FILE: &str = "artifact_max_file_bytes";
pub const SETTING_MAX_PROJECT: &str = "artifact_max_project_bytes";
pub const SETTING_DIR: &str = "artifact_dir";
/// `on` (the default) or `off`: whether agents are told about the attach tool.
pub const SETTING_ENABLED: &str = "artifacts_enabled";
pub const MAX_NOTE_CHARS: usize = 1000;
pub const MAX_NAME_CHARS: usize = 200;
pub const MAX_REFERENCE_CHARS: usize = 2000;
pub const MAX_SOURCE_REVISION_CHARS: usize = 100;
/// No setting may allow more than this per file or project (10 TiB).
pub const MAX_SETTING_BYTES: i64 = 10 * 1024 * 1024 * 1024 * 1024;

/// The kinds an artifact can have, for a client that wants to say.
pub const KINDS: &[&str] = &["image", "text", "report", "build", "file", "link"];

/// Media types a revision may carry. Anything else is refused at upload.
pub const ALLOWED_MEDIA_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/avif",
    "image/bmp",
    "image/svg+xml",
    "text/plain",
    "text/markdown",
    "text/csv",
    "text/html",
    "text/xml",
    "application/json",
    "application/xml",
    "application/pdf",
    "application/zip",
    "application/gzip",
    "application/x-tar",
    "application/octet-stream",
];

/// Types that are safe to show in the page itself: raster images that cannot
/// carry script, and text a browser shows as text.
const INLINE_MEDIA_TYPES: &[&str] = &[
    "image/png",
    "image/jpeg",
    "image/gif",
    "image/webp",
    "image/avif",
    "image/bmp",
    "text/plain",
    "text/markdown",
    "text/csv",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Revision {
    pub id: i64,
    pub artifact_id: i64,
    pub number: i64,
    /// `file` or `external`.
    pub storage: String,
    pub sha256: Option<String>,
    /// The URL or id of an `external` revision.
    pub reference: Option<String>,
    pub size: i64,
    pub media_type: String,
    pub run_id: Option<i64>,
    pub source_revision: Option<String>,
    pub created: i64,
    pub created_by: Option<i64>,
    /// Whether a person approved or rejected it ([`crate::artifact_review`]).
    pub review_state: ApprovalState,
    /// What the agent that attached it said about it.
    pub note: Option<String>,
    /// When retention removed the file; the hash and size stay.
    pub file_removed: Option<i64>,
}

impl Revision {
    /// The revision is a stored file that is still there.
    pub fn has_file(&self) -> bool {
        self.sha256.is_some() && self.file_removed.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Artifact {
    pub id: i64,
    pub issue: IssueRef,
    pub kind: String,
    pub name: String,
    pub created: i64,
    pub created_by: Option<i64>,
    pub revision_count: i64,
    /// The newest revision.
    pub latest: Option<Revision>,
    /// Oldest first; empty in a list ([`list_artifacts`]).
    pub revisions: Vec<Revision>,
}

/// What a revision holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Content {
    /// A file already written with [`put_file`].
    File {
        sha256: String,
        size: i64,
    },
    External {
        reference: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewRevision {
    pub content: Content,
    pub media_type: String,
    pub run_id: Option<i64>,
    pub source_revision: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewArtifact {
    pub name: String,
    /// One of [`KINDS`]; chosen from the media type when absent.
    pub kind: Option<String>,
    pub revision: NewRevision,
}

/// The size limits in effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Limits {
    pub max_file_bytes: i64,
    pub max_project_bytes: i64,
}

/// The settings as the API shows them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StorageSettings {
    pub max_file_bytes: i64,
    pub max_project_bytes: i64,
    /// The folder in effect; `default` says whether it is the built-in one.
    pub dir: String,
    pub default_dir: bool,
    /// Agents are told about `attach_artifact` in their first message.
    pub enabled: bool,
}

// ---- media types and serving ----

/// The bare lower-case media type of `value` (parameters dropped), if it is
/// on [`ALLOWED_MEDIA_TYPES`].
pub fn clean_media_type(value: &str) -> Result<String, StoreError> {
    let bare = value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if ALLOWED_MEDIA_TYPES.contains(&bare.as_str()) {
        Ok(bare)
    } else {
        Err(invalid(format!(
            "media type {:?} is not allowed; use one of {} (application/octet-stream for anything else)",
            value.chars().take(80).collect::<String>(),
            ALLOWED_MEDIA_TYPES.join(", ")
        )))
    }
}

/// How a revision is sent to a browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Serving {
    /// The `Content-Type` to state.
    pub content_type: &'static str,
    pub inline: bool,
    /// A name for `Content-Disposition`: ASCII letters, digits and `._- `.
    pub file_name: String,
}

/// The `Content-Type` and disposition for a stored `media_type` and the
/// artifact's `name`. A type that is not on the allow-list (a row from a
/// future version, say) goes out as an opaque attachment.
pub fn serving(media_type: &str, name: &str) -> Serving {
    let known = ALLOWED_MEDIA_TYPES.iter().find(|t| **t == media_type);
    let content_type = known.copied().unwrap_or("application/octet-stream");
    let file_name: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | ' ') {
                c
            } else {
                '_'
            }
        })
        .take(100)
        .collect();
    Serving {
        content_type,
        inline: INLINE_MEDIA_TYPES.contains(&content_type),
        file_name: if file_name.trim().is_empty() {
            "artifact".to_string()
        } else {
            file_name
        },
    }
}

fn default_kind(media_type: &str, external: bool) -> &'static str {
    if external {
        "link"
    } else if media_type.starts_with("image/") {
        "image"
    } else if media_type.starts_with("text/") {
        "text"
    } else {
        "file"
    }
}

// ---- settings and folder ----

fn number_setting(conn: &Connection, key: &str, default: i64) -> Result<i64, StoreError> {
    Ok(settings::get(conn, key)?
        .and_then(|v| v.parse::<i64>().ok())
        .filter(|v| *v > 0)
        .unwrap_or(default))
}

/// The size limits in effect.
pub fn limits(conn: &Connection) -> Result<Limits, StoreError> {
    Ok(Limits {
        max_file_bytes: number_setting(conn, SETTING_MAX_FILE, DEFAULT_MAX_FILE_BYTES)?,
        max_project_bytes: number_setting(conn, SETTING_MAX_PROJECT, DEFAULT_MAX_PROJECT_BYTES)?,
    })
}

/// The managed folder: the setting, else `artifacts` beside the database
/// file `db`.
pub fn folder(conn: &Connection, db: &Path) -> Result<PathBuf, StoreError> {
    Ok(match settings::get(conn, SETTING_DIR)? {
        Some(dir) => PathBuf::from(dir),
        None => default_folder(db),
    })
}

fn default_folder(db: &Path) -> PathBuf {
    db.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join("artifacts")
}

pub fn storage_settings(conn: &Connection, db: &Path) -> Result<StorageSettings, StoreError> {
    let limits = limits(conn)?;
    let stored = settings::get(conn, SETTING_DIR)?;
    Ok(StorageSettings {
        max_file_bytes: limits.max_file_bytes,
        max_project_bytes: limits.max_project_bytes,
        default_dir: stored.is_none(),
        dir: stored.unwrap_or_else(|| default_folder(db).to_string_lossy().into_owned()),
        enabled: enabled(conn)?,
    })
}

/// Whether artifacts are turned on (they are, until an owner turns them off).
pub fn enabled(conn: &Connection) -> Result<bool, StoreError> {
    Ok(settings::get(conn, SETTING_ENABLED)?.as_deref() != Some("off"))
}

/// A change to the storage settings; `None` leaves a value alone, an empty
/// string for `dir` (or `0` for a limit) goes back to the default.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsChange {
    pub max_file_bytes: Option<i64>,
    pub max_project_bytes: Option<i64>,
    pub dir: Option<String>,
    pub enabled: Option<bool>,
}

/// Owner only; each value is checked by [`crate::settings::set`].
pub fn change_settings(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    db: &Path,
    change: &SettingsChange,
) -> Result<StorageSettings, StoreError> {
    let number = |value: i64| (value != 0).then(|| value.to_string());
    if let Some(value) = change.max_file_bytes {
        settings::set(tx, now, actor, SETTING_MAX_FILE, number(value).as_deref())?;
    }
    if let Some(value) = change.max_project_bytes {
        settings::set(
            tx,
            now,
            actor,
            SETTING_MAX_PROJECT,
            number(value).as_deref(),
        )?;
    }
    if let Some(dir) = &change.dir {
        settings::set(tx, now, actor, SETTING_DIR, Some(dir))?;
    }
    if let Some(on) = change.enabled {
        settings::set(
            tx,
            now,
            actor,
            SETTING_ENABLED,
            Some(if on { "on" } else { "off" }),
        )?;
    }
    storage_settings(tx, db)
}

/// Checks a settings value; see [`crate::settings::set`].
pub(crate) fn check_setting(key: &str, value: &str) -> Result<String, StoreError> {
    match key {
        SETTING_MAX_FILE | SETTING_MAX_PROJECT => match value.trim().parse::<i64>() {
            Ok(n) if (1..=MAX_SETTING_BYTES).contains(&n) => Ok(n.to_string()),
            _ => Err(invalid(format!(
                "{key} must be a number of bytes from 1 to {MAX_SETTING_BYTES}"
            ))),
        },
        SETTING_ENABLED => match value.trim() {
            "on" | "off" => Ok(value.trim().to_string()),
            _ => Err(invalid(format!("{key} must be on or off"))),
        },
        _ => {
            let value = value.trim();
            if value.chars().count() > 500
                || value.contains('\0')
                || !Path::new(value).is_absolute()
            {
                return Err(invalid(
                    "the artifact folder must be an absolute path of at most 500 characters",
                ));
            }
            Ok(value.to_string())
        }
    }
}

// ---- files ----

/// The SHA-256 of `bytes` as 64 lower-case hex digits.
pub fn hash_of(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn is_hash(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Where the file with this hash lives (or would live) in `folder`.
pub fn file_path(folder: &Path, sha256: &str) -> Result<PathBuf, StoreError> {
    if !is_hash(sha256) {
        return Err(invalid("not a SHA-256"));
    }
    Ok(folder.join(&sha256[..2]).join(sha256))
}

/// Stores `bytes` under their hash and returns it. An equal file that is
/// already there is left alone. See the module docs for the crash behaviour.
pub fn put_file(folder: &Path, bytes: &[u8]) -> std::io::Result<String> {
    let sha256 = hash_of(bytes);
    let path = folder.join(&sha256[..2]).join(&sha256);
    if path.is_file() {
        return Ok(sha256);
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::fsio::write_atomic_with(&path, bytes, || {
        crate::failpoints::hit(crate::failpoints::Point::ArtifactMidUpload);
    })?;
    Ok(sha256)
}

// ---- reads ----

const REVISION_SELECT: &str = "SELECT r.id, r.artifact_id, r.number, r.storage, r.sha256,
        r.reference, r.size, r.media_type, r.run_id, r.source_revision, r.created, r.created_by,
        r.review_state,
        r.note, r.file_removed
     FROM artifact_revision r";

fn revision_row(row: &Row<'_>) -> rusqlite::Result<Revision> {
    Ok(Revision {
        id: row.get(0)?,
        artifact_id: row.get(1)?,
        number: row.get(2)?,
        storage: row.get(3)?,
        sha256: row.get(4)?,
        reference: row.get(5)?,
        size: row.get(6)?,
        media_type: row.get(7)?,
        run_id: row.get(8)?,
        source_revision: row.get(9)?,
        created: row.get(10)?,
        created_by: row.get(11)?,
        review_state: row.get(12)?,
        note: row.get(13)?,
        file_removed: row.get(14)?,
    })
}

fn revisions_of(conn: &Connection, artifact_id: i64) -> Result<Vec<Revision>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "{REVISION_SELECT} WHERE r.artifact_id = ?1 ORDER BY r.number"
    ))?;
    let rows = stmt.query_map([artifact_id], revision_row)?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

const ARTIFACT_SELECT: &str = "SELECT a.id, i.number, a.kind, a.name, a.created, a.created_by
     FROM artifact a JOIN issue i ON i.id = a.issue_id";

fn artifact_row(row: &Row<'_>, key: &str) -> rusqlite::Result<Artifact> {
    let number: i64 = row.get(1)?;
    Ok(Artifact {
        id: row.get(0)?,
        issue: IssueRef {
            number,
            identifier: format!("{key}-{number}"),
        },
        kind: row.get(2)?,
        name: row.get(3)?,
        created: row.get(4)?,
        created_by: row.get(5)?,
        revision_count: 0,
        latest: None,
        revisions: Vec::new(),
    })
}

fn fill(conn: &Connection, artifact: &mut Artifact, with_all: bool) -> Result<(), StoreError> {
    let mut all = revisions_of(conn, artifact.id)?;
    artifact.revision_count = i64::try_from(all.len()).unwrap_or(i64::MAX);
    artifact.latest = all.last().cloned();
    if with_all {
        artifact.revisions = std::mem::take(&mut all);
    }
    Ok(())
}

fn issue_id(conn: &Connection, project: &Project, number: i64) -> Result<i64, StoreError> {
    conn.query_row(
        "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
        [project.id, number],
        |row| row.get(0),
    )
    .optional()?
    .ok_or_else(|| not_found("issue"))
}

/// The artifacts of a card in creation order, each with its newest revision.
pub fn list_artifacts(
    conn: &Connection,
    project_key: &str,
    issue_number: i64,
) -> Result<Vec<Artifact>, StoreError> {
    let project = get_project(conn, project_key)?;
    let issue_id = issue_id(conn, &project, issue_number)?;
    let mut stmt = conn.prepare(&format!(
        "{ARTIFACT_SELECT} WHERE a.issue_id = ?1 ORDER BY a.id"
    ))?;
    let mut found = stmt
        .query_map([issue_id], |row| artifact_row(row, &project.key))?
        .collect::<Result<Vec<_>, _>>()?;
    for artifact in &mut found {
        fill(conn, artifact, false)?;
    }
    Ok(found)
}

/// How many artifacts a card has.
pub fn count_artifacts(
    conn: &Connection,
    project_key: &str,
    issue_number: i64,
) -> Result<i64, StoreError> {
    let project = get_project(conn, project_key)?;
    let issue_id = issue_id(conn, &project, issue_number)?;
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM artifact WHERE issue_id = ?1",
        [issue_id],
        |row| row.get(0),
    )?)
}

/// One artifact of the project with all its revisions.
pub fn get_artifact(
    conn: &Connection,
    project_key: &str,
    artifact_id: i64,
) -> Result<Artifact, StoreError> {
    let project = get_project(conn, project_key)?;
    load(conn, &project, artifact_id)
}

fn load(conn: &Connection, project: &Project, artifact_id: i64) -> Result<Artifact, StoreError> {
    let mut artifact = conn
        .query_row(
            &format!("{ARTIFACT_SELECT} WHERE a.id = ?1 AND i.project_id = ?2"),
            params![artifact_id, project.id],
            |row| artifact_row(row, &project.key),
        )
        .optional()?
        .ok_or_else(|| not_found("artifact"))?;
    fill(conn, &mut artifact, true)?;
    Ok(artifact)
}

/// A revision with the name of its artifact, for serving it.
pub fn get_revision(
    conn: &Connection,
    project_key: &str,
    artifact_id: i64,
    number: i64,
) -> Result<(String, Revision), StoreError> {
    let project = get_project(conn, project_key)?;
    let name: String = conn
        .query_row(
            "SELECT a.name FROM artifact a JOIN issue i ON i.id = a.issue_id
             WHERE a.id = ?1 AND i.project_id = ?2",
            params![artifact_id, project.id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| not_found("artifact"))?;
    let revision = conn
        .query_row(
            &format!("{REVISION_SELECT} WHERE r.artifact_id = ?1 AND r.number = ?2"),
            params![artifact_id, number],
            revision_row,
        )
        .optional()?
        .ok_or_else(|| not_found("revision"))?;
    Ok((name, revision))
}

/// Bytes used by the revisions that have their file.
pub fn project_usage(conn: &Connection, project_id: i64) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT COALESCE(SUM(r.size), 0) FROM artifact_revision r
         JOIN artifact a ON a.id = r.artifact_id
         JOIN issue i ON i.id = a.issue_id
         WHERE i.project_id = ?1 AND r.file_removed IS NULL",
        [project_id],
        |row| row.get(0),
    )?)
}

/// The refusal for a file of `size` bytes in a project that has `used` that
/// cannot be freed, or `None` when it fits. The text names the limit that was
/// hit.
pub fn size_refusal(limits: &Limits, used: i64, size: i64) -> Option<String> {
    if size > limits.max_file_bytes {
        Some(format!(
            "the file is {size} bytes; at most {} bytes (a file) are accepted",
            limits.max_file_bytes
        ))
    } else if used.saturating_add(size) > limits.max_project_bytes {
        Some(format!(
            "this project's artifacts use {used} of {} bytes; a file of {size} bytes does not fit",
            limits.max_project_bytes
        ))
    } else {
        None
    }
}

// ---- writes ----

fn clean_name(name: &str) -> Result<String, StoreError> {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(invalid(format!(
            "an artifact name must be 1-{MAX_NAME_CHARS} characters without control characters"
        )));
    }
    Ok(name.to_string())
}

fn clean_revision(
    tx: &Transaction<'_>,
    project: &Project,
    issue_id: i64,
    new: NewRevision,
) -> Result<NewRevision, StoreError> {
    let media_type = clean_media_type(&new.media_type)?;
    match &new.content {
        Content::File { sha256, size } => {
            if !is_hash(sha256) || *size < 0 {
                return Err(invalid("a file revision needs its SHA-256 and size"));
            }
        }
        Content::External { reference } => {
            let reference = reference.trim();
            if reference.is_empty()
                || reference.chars().count() > MAX_REFERENCE_CHARS
                || reference.chars().any(char::is_control)
            {
                return Err(invalid(format!(
                    "an external reference must be 1-{MAX_REFERENCE_CHARS} characters without control characters"
                )));
            }
        }
    }
    if let Some(source) = &new.source_revision
        && (source.is_empty()
            || source.chars().count() > MAX_SOURCE_REVISION_CHARS
            || source.chars().any(char::is_control))
    {
        return Err(invalid(format!(
            "source revision must be 1-{MAX_SOURCE_REVISION_CHARS} characters without control characters"
        )));
    }
    if let Some(run) = new.run_id {
        let on_card: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM run WHERE id = ?1 AND issue_id = ?2 AND project_id = ?3)",
            params![run, issue_id, project.id],
            |row| row.get(0),
        )?;
        if !on_card {
            return Err(invalid(format!("run {run} is not a run of this card")));
        }
    }
    Ok(NewRevision {
        media_type,
        content: match new.content {
            Content::External { reference } => Content::External {
                reference: reference.trim().to_string(),
            },
            file => file,
        },
        ..new
    })
}

fn insert_revision(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    issue_id: i64,
    artifact_id: i64,
    new: &NewRevision,
) -> Result<(), StoreError> {
    let (storage, sha256, reference, size) = match &new.content {
        Content::File { sha256, size } => ("file", Some(sha256.as_str()), None, *size),
        Content::External { reference } => ("external", None, Some(reference.as_str()), 0),
    };
    let number: i64 = tx.query_row(
        "SELECT COALESCE(MAX(number), 0) + 1 FROM artifact_revision WHERE artifact_id = ?1",
        [artifact_id],
        |row| row.get(0),
    )?;
    tx.execute(
        "INSERT INTO artifact_revision (artifact_id, number, storage, sha256, reference, size,
                                        media_type, run_id, source_revision, created, created_by)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            artifact_id,
            number,
            storage,
            sha256,
            reference,
            size,
            new.media_type,
            new.run_id,
            new.source_revision,
            now,
            actor.user_id,
        ],
    )?;
    let revision_id = tx.last_insert_rowid();
    emit(
        tx,
        now,
        actor,
        project.id,
        "issue",
        issue_id,
        "artifact.revision_added",
        &json!({
            "artifact_id": artifact_id,
            "revision_id": revision_id,
            "revision": number,
            "storage": storage,
            "size": size,
            "media_type": new.media_type,
            "sha256": sha256,
            "run_id": new.run_id,
        }),
    )?;
    if storage == "file" {
        // With the new row in, so that the one before it can make room; a
        // refusal rolls all of it back.
        artifact_retention::apply(tx, now, actor, project)?;
        let limits = artifact_retention::limits_for(tx, project.id)?;
        let others = project_usage(tx, project.id)? - size;
        if let Some(reason) = size_refusal(&limits, others, size) {
            return Err(conflict(reason));
        }
    }
    Ok(())
}

/// Adds an artifact to a card with its first revision. A name already used on
/// the card is a conflict: add a revision to that artifact instead. Anyone who
/// may write may add; the revision's file must already be in the folder.
pub fn add_artifact(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    issue_number: i64,
    new: NewArtifact,
) -> Result<Artifact, StoreError> {
    let name = clean_name(&new.name)?;
    let project = get_project(tx, project_key)?;
    let issue_id = issue_id(tx, &project, issue_number)?;
    let revision = clean_revision(tx, &project, issue_id, new.revision)?;
    let kind = match new.kind {
        Some(kind) if KINDS.contains(&kind.as_str()) => kind,
        Some(kind) => {
            return Err(invalid(format!(
                "unknown artifact kind {:?}; the kinds are {}",
                kind.chars().take(40).collect::<String>(),
                KINDS.join(", ")
            )));
        }
        None => default_kind(
            &revision.media_type,
            matches!(revision.content, Content::External { .. }),
        )
        .to_string(),
    };
    let taken: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM artifact WHERE issue_id = ?1 AND name = ?2)",
        params![issue_id, name],
        |row| row.get(0),
    )?;
    if taken {
        return Err(conflict(format!(
            "this card already has an artifact named {name:?}; add a revision to it"
        )));
    }
    tx.execute(
        "INSERT INTO artifact (issue_id, kind, name, created, created_by)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![issue_id, kind, name, now, actor.user_id],
    )?;
    let artifact_id = tx.last_insert_rowid();
    emit(
        tx,
        now,
        actor,
        project.id,
        "issue",
        issue_id,
        "artifact.created",
        &json!({ "artifact_id": artifact_id, "name": name, "kind": kind }),
    )?;
    insert_revision(tx, now, actor, &project, issue_id, artifact_id, &revision)?;
    load(tx, &project, artifact_id)
}

/// Adds the next revision to an artifact of the project.
pub fn add_revision(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    artifact_id: i64,
    new: NewRevision,
) -> Result<Artifact, StoreError> {
    let project = get_project(tx, project_key)?;
    let issue_id: i64 = tx
        .query_row(
            "SELECT a.issue_id FROM artifact a JOIN issue i ON i.id = a.issue_id
             WHERE a.id = ?1 AND i.project_id = ?2",
            params![artifact_id, project.id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| not_found("artifact"))?;
    let revision = clean_revision(tx, &project, issue_id, new)?;
    insert_revision(tx, now, actor, &project, issue_id, artifact_id, &revision)?;
    load(tx, &project, artifact_id)
}

// ---- attaching from a run ----

/// The run an agent's key was made for, as far as attaching a file needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachRun {
    pub run_id: i64,
    pub project: String,
    pub issue_number: i64,
    pub agent: String,
    /// The folder the agent works in on this server: the run's own working
    /// copy, else the agent's `work_dir`. `None` when there is none, or the run
    /// is held by a remote worker (its folder is not on this machine).
    pub working_copy: Option<String>,
}

/// The run, still going, that `key` (an API key secret) was made for. `None`
/// for every other key.
pub fn run_for_key(conn: &Connection, key: &str) -> Result<Option<AttachRun>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT r.id, p.key, i.number, u.name,
                    CASE WHEN r.worker_id IS NOT NULL THEN NULL
                         WHEN r.worktree_state IN ('created', 'kept') THEN r.worktree_path
                         ELSE a.work_dir END
             FROM api_key k
             JOIN run r ON r.key_id = k.id
             JOIN project p ON p.id = r.project_id
             JOIN issue i ON i.id = r.issue_id
             JOIN agent a ON a.id = r.agent_id
             JOIN user u ON u.id = a.user_id
             WHERE k.key_hash = ?1 AND r.status IN ('starting', 'running')",
            [crate::auth::sha256_hex(key)],
            |row| {
                Ok(AttachRun {
                    run_id: row.get(0)?,
                    project: row.get(1)?,
                    issue_number: row.get(2)?,
                    agent: row.get(3)?,
                    working_copy: row.get(4)?,
                })
            },
        )
        .optional()?)
}

/// What an agent hands over; the file is already in the folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attach {
    pub name: String,
    pub kind: Option<String>,
    pub media_type: String,
    pub sha256: String,
    pub size: i64,
    pub note: Option<String>,
    /// The commit the run's working copy is at, read by the server.
    pub source_revision: Option<String>,
}

/// Attaches the file to the run's own card: a new artifact, or the next
/// revision when the card already has one of that name. The run and the
/// source revision are the server's, never the caller's. Also records the
/// attachment on the run (`run.artifact_attached`, entity `run`, payload
/// `{artifact_id, name, revision, revision_id, issue}`).
pub fn attach_from_run(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    run: &AttachRun,
    attach: Attach,
) -> Result<Artifact, StoreError> {
    let note = match attach.note.as_deref().map(str::trim) {
        Some("") | None => None,
        Some(note) if note.chars().count() > MAX_NOTE_CHARS => {
            return Err(invalid(format!(
                "a note is at most {MAX_NOTE_CHARS} characters"
            )));
        }
        Some(note) => Some(note.to_string()),
    };
    let name = clean_name(&attach.name)?;
    let revision = NewRevision {
        content: Content::File {
            sha256: attach.sha256,
            size: attach.size,
        },
        media_type: attach.media_type,
        run_id: Some(run.run_id),
        source_revision: attach.source_revision,
    };
    let project = get_project(tx, &run.project)?;
    let issue = issue_id(tx, &project, run.issue_number)?;
    let existing: Option<i64> = tx
        .query_row(
            "SELECT id FROM artifact WHERE issue_id = ?1 AND name = ?2",
            params![issue, name],
            |row| row.get(0),
        )
        .optional()?;
    let artifact = match existing {
        Some(id) => add_revision(tx, now, actor, &run.project, id, revision)?,
        None => add_artifact(
            tx,
            now,
            actor,
            &run.project,
            run.issue_number,
            NewArtifact {
                name,
                kind: attach.kind,
                revision,
            },
        )?,
    };
    let Some(latest) = artifact.latest.clone() else {
        return Ok(artifact);
    };
    if note.is_some() {
        tx.execute(
            "UPDATE artifact_revision SET note = ?1 WHERE id = ?2",
            params![note, latest.id],
        )?;
    }
    emit(
        tx,
        now,
        actor,
        project.id,
        "run",
        run.run_id,
        "run.artifact_attached",
        &json!({
            "artifact_id": artifact.id,
            "name": artifact.name,
            "revision": latest.number,
            "revision_id": latest.id,
            "issue": artifact.issue.identifier,
        }),
    )?;
    load(tx, &project, artifact.id)
}

/// One artifact a run attached, for the run's page and record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunArtifact {
    pub artifact_id: i64,
    pub name: String,
    pub revision: i64,
    /// A path under `/api/v1` that shows the artifact.
    pub link: String,
    pub created: i64,
}

/// The revisions `run_id` attached, oldest first.
pub fn attached_by_run(conn: &Connection, run_id: i64) -> Result<Vec<RunArtifact>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT a.id, a.name, r.number, r.created, p.key
         FROM artifact_revision r
         JOIN artifact a ON a.id = r.artifact_id
         JOIN issue i ON i.id = a.issue_id
         JOIN project p ON p.id = i.project_id
         WHERE r.run_id = ?1 ORDER BY r.id",
    )?;
    let rows = stmt.query_map([run_id], |row| {
        let id: i64 = row.get(0)?;
        let key: String = row.get(4)?;
        Ok(RunArtifact {
            artifact_id: id,
            name: row.get(1)?,
            revision: row.get(2)?,
            link: format!("/api/v1/projects/{key}/artifacts/{id}"),
            created: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}
