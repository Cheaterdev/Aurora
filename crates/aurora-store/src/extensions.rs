//! Extensions: out-of-process programs that read events and act on the board
//! through the REST API, within permissions the owner granted.
//!
//! An extension is registered from a [`Manifest`]. Registration creates, in one
//! transaction, the extension record, the user it acts as (role `agent`, no
//! password, shown as kind `extension`), its API key and its event cursor, and
//! the `extension.registered` event. The key is returned once, in
//! [`NewExtension::key`]; only its hash is stored.
//!
//! # Permissions
//!
//! [`PERMISSIONS`] is the fixed catalogue. A request made with an extension's
//! key is allowed only if the route (or MCP tool) is covered by a permission
//! the extension holds: the gate itself lives in the HTTP layer
//! (`crate::extensions` in the `aurora` crate) and defaults to refusing. The
//! key's scope is `write` so that an extension that holds a write permission
//! can use it; reads and writes are told apart by permission, not by scope.
//!
//! # Events
//!
//! [`deliver`] returns the events after the extension's cursor that it may read
//! ([`kind_permission`]) and has subscribed to, in a stable [`Envelope`], and
//! [`ack`] moves the cursor. Delivery is at-least-once, like every consumer.

use std::collections::{BTreeSet, HashMap};

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::StoreError;
use crate::auth::{self, Principal, Role};
use crate::events::{self, Cursor, Event, EventFilter, Start};
use crate::projects::{Rejection, conflict, emit_as, invalid, not_found};

/// The version of the extension contract this build serves.
pub const API_VERSION: i64 = 1;
/// Every contract version this build serves, side by side.
pub const SUPPORTED_API_VERSIONS: &[i64] = &[1];

pub const MAX_NAME_CHARS: usize = 40;
pub const MAX_DESCRIPTION_CHARS: usize = 500;
const MAX_VERSION_CHARS: usize = 64;
/// How many batches of events one delivery looks through before it answers
/// with what it has, so a long run of events the extension may not read does
/// not make one request scan the whole log.
const MAX_SCAN_BATCHES: usize = 20;

/// The permission catalogue: name and what it allows.
pub const PERMISSIONS: &[(&str, &str)] = &[
    (
        "events.read",
        "Read the extension's own event feed and acknowledge it. Which events arrive depends on the other read permissions.",
    ),
    (
        "issues.read",
        "Read projects, columns, issue types, labels, issues, their history and links. Delivers issue, project, column, issue type, label and link events.",
    ),
    (
        "issues.write",
        "Create, edit, move, archive and unarchive issues.",
    ),
    (
        "comments.read",
        "Read comments on issues. Delivers comment events.",
    ),
    (
        "comments.write",
        "Add comments to issues, and edit or delete the extension's own.",
    ),
    (
        "documents.read",
        "Read documents, their revisions and links. Delivers document events.",
    ),
    (
        "documents.write",
        "Create, edit, move, archive and restore documents and manage their links.",
    ),
    ("links.write", "Add and remove links between issues."),
    (
        "runs.read",
        "Read agent runs (not their transcripts). Delivers run events.",
    ),
    (
        "automations.manage",
        "Read, create, change, turn on and off, and delete automation rules, and read their firing log.",
    ),
    (
        "workflows.manage",
        "Read, check, create, change, turn off and delete agent workflows. Turning one on is left to a person.",
    ),
    (
        "webhooks.manage",
        "Read, create, change, turn on and off, and delete webhooks, rotate their secrets, send test pings, redeliver, and read their delivery log.",
    ),
    (
        "dashboards.manage",
        "Read dashboards and their data, check definitions, and create, replace and delete the dashboards the extension itself shipped.",
    ),
];

pub fn is_permission(name: &str) -> bool {
    PERMISSIONS.iter().any(|(known, _)| *known == name)
}

/// The permission that lets an extension read events of `kind`, `None` for
/// kinds that are never delivered to extensions (users, keys, agents, backups
/// and the extension registry itself).
pub fn kind_permission(kind: &str) -> Option<&'static str> {
    let family = kind.split_once('.')?.0;
    match family {
        // Gate events are about a card's work: its runs, firings and moves. A
        // change is read like the task it belongs to.
        "issue" | "project" | "column" | "issue_type" | "label" | "link" | "gate" | "change" => {
            Some("issues.read")
        }
        "comment" => Some("comments.read"),
        "document" => Some("documents.read"),
        "run" => Some("runs.read"),
        _ => None,
    }
}

/// The name of the event cursor of the extension called `name`.
pub fn cursor_name(name: &str) -> String {
    format!("{CURSOR_PREFIX}{name}")
}

/// Consumers with this prefix belong to an extension and are not managed
/// through the consumer endpoints.
pub const CURSOR_PREFIX: &str = "extension.";

/// What an extension declares about itself; the body of a registration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    pub api_version: i64,
    #[serde(default)]
    pub description: String,
    pub permissions: Vec<String>,
    /// Event kinds (`issue.moved`) or families (`issue.*`); `None`: everything
    /// the extension may read.
    #[serde(default)]
    pub subscribes: Option<Vec<String>>,
}

/// A registered extension as people see it: never the key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Extension {
    pub id: i64,
    pub name: String,
    /// The user the extension acts as.
    pub user_id: i64,
    pub version: String,
    pub api_version: i64,
    pub description: String,
    pub permissions: Vec<String>,
    pub subscribes: Option<Vec<String>>,
    pub enabled: bool,
    pub created_by: i64,
    pub created: i64,
    pub updated: i64,
    /// The first characters of the key. Not serialized: anything that looks
    /// like a key must stay out of stored responses. The prefix is listed with
    /// the user's keys (`GET /keys?user_id=`).
    #[serde(skip_serializing)]
    pub key_prefix: String,
    pub key_last_used: Option<i64>,
}

/// A registration's result: the only time the key is available.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct NewExtension {
    #[serde(flatten)]
    pub extension: Extension,
    pub key: String,
    pub cursor: Cursor,
}

impl std::fmt::Debug for NewExtension {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewExtension")
            .field("extension", &self.extension)
            .field("key", &"[redacted]")
            .field("cursor", &self.cursor)
            .finish()
    }
}

/// What the HTTP layer needs to gate and serve one extension's requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub id: i64,
    pub name: String,
    pub enabled: bool,
    pub permissions: BTreeSet<String>,
    pub subscribes: Option<Vec<String>>,
}

impl Grant {
    pub fn may(&self, permission: &str) -> bool {
        self.permissions.contains(permission)
    }

    /// Whether an event of `kind` is delivered: readable and subscribed to.
    pub fn receives(&self, kind: &str) -> bool {
        let Some(needed) = kind_permission(kind) else {
            return false;
        };
        if !self.may("events.read") || !self.may(needed) {
            return false;
        }
        match &self.subscribes {
            None => true,
            Some(list) => list.iter().any(|entry| subscription_matches(entry, kind)),
        }
    }
}

pub(crate) fn subscription_matches(entry: &str, kind: &str) -> bool {
    match entry.strip_suffix('*') {
        Some(prefix) => kind.starts_with(prefix),
        None => entry == kind,
    }
}

// ---- manifest rules ----

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && name.chars().count() <= MAX_NAME_CHARS
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !name.ends_with('-')
        && !name.contains("--")
}

fn valid_version(version: &str) -> bool {
    if version.len() > MAX_VERSION_CHARS {
        return false;
    }
    let (core, rest) = match version.find(['-', '+']) {
        Some(at) => version.split_at(at),
        None => (version, ""),
    };
    let numbers: Vec<&str> = core.split('.').collect();
    numbers.len() == 3
        && numbers
            .iter()
            .all(|n| !n.is_empty() && n.len() <= 9 && n.chars().all(|c| c.is_ascii_digit()))
        && rest
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '+' | '.'))
}

/// A subscription is an event kind (`issue.moved`) or a family (`issue.*`) of
/// kinds an extension can be sent at all.
pub(crate) fn valid_subscription(entry: &str) -> bool {
    let shaped = entry.split_once('.').is_some_and(|(family, rest)| {
        !family.is_empty()
            && family.chars().all(|c| c.is_ascii_lowercase() || c == '_')
            && (rest == "*"
                || (!rest.is_empty() && rest.chars().all(|c| c.is_ascii_lowercase() || c == '_')))
    });
    // `issue.*` and `issue.moved` both resolve to a family that has readable kinds.
    shaped && kind_permission(&entry.replace('*', "x")).is_some()
}

/// Checks a manifest and returns it with permissions and subscriptions sorted
/// and without duplicates.
pub fn validate_manifest(manifest: &Manifest) -> Result<Manifest, StoreError> {
    let mut manifest = manifest.clone();
    manifest.name = manifest.name.trim().to_string();
    if !valid_name(&manifest.name) {
        return Err(invalid(format!(
            "extension name must be 1-{MAX_NAME_CHARS} characters: lowercase letters, digits and single '-', starting with a letter"
        )));
    }
    if !valid_version(&manifest.version) {
        return Err(invalid(
            "version must be semantic version text such as 1.2.3 (optionally -pre or +build)",
        ));
    }
    if !SUPPORTED_API_VERSIONS.contains(&manifest.api_version) {
        let supported: Vec<String> = SUPPORTED_API_VERSIONS.iter().map(i64::to_string).collect();
        return Err(invalid(format!(
            "api_version {} is not supported; this server serves: {}",
            manifest.api_version,
            supported.join(", ")
        )));
    }
    if manifest.description.chars().count() > MAX_DESCRIPTION_CHARS
        || manifest.description.chars().any(char::is_control)
    {
        return Err(invalid(format!(
            "description must be at most {MAX_DESCRIPTION_CHARS} characters without control characters"
        )));
    }
    if let Some(unknown) = manifest.permissions.iter().find(|p| !is_permission(p)) {
        let known: Vec<&str> = PERMISSIONS.iter().map(|(name, _)| *name).collect();
        return Err(invalid(format!(
            "unknown permission {unknown:?}; the permissions are: {}",
            known.join(", ")
        )));
    }
    manifest.permissions = manifest
        .permissions
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if let Some(list) = &manifest.subscribes {
        if let Some(bad) = list.iter().find(|entry| !valid_subscription(entry)) {
            return Err(invalid(format!(
                "cannot subscribe to {bad:?}: use an event kind such as issue.moved or a family such as issue.*, of the kinds extensions can read"
            )));
        }
        let held: BTreeSet<&str> = manifest.permissions.iter().map(String::as_str).collect();
        for entry in list {
            // A family needs at least one kind the extension may read.
            let readable = ALL_READABLE_KINDS
                .iter()
                .filter(|kind| subscription_matches(entry, kind))
                .any(|kind| kind_permission(kind).is_some_and(|needed| held.contains(needed)));
            if !readable || !held.contains("events.read") {
                return Err(invalid(format!(
                    "cannot subscribe to {entry:?}: it needs events.read and the read permission for those events ({})",
                    kind_permission(&entry.replace('*', "x")).unwrap_or("events.read")
                )));
            }
        }
        manifest.subscribes = Some(
            list.iter()
                .cloned()
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
        );
    }
    Ok(manifest)
}

/// The kinds the catalogue can deliver, to resolve a family subscription.
const ALL_READABLE_KINDS: &[&str] = &[
    "project.created",
    "project.updated",
    "column.created",
    "column.renamed",
    "column.deleted",
    "column.reordered",
    "issue_type.created",
    "issue_type.renamed",
    "issue_type.deleted",
    "label.created",
    "label.renamed",
    "label.recolored",
    "label.deleted",
    "issue.created",
    "issue.updated",
    "issue.moved",
    "issue.archived",
    "issue.unarchived",
    "issue.completion_refused",
    "issue.move_refused",
    "issue.confirmation_required",
    "issue.ready_for_confirmation",
    "issue.confirmed",
    "issue.sent_back",
    "issue.readiness_passed",
    "issue.readiness_skipped",
    "issue.readiness_refused",
    "issue.readiness_marked",
    "issue.removal_requested",
    "issue.removal_explained",
    "issue.removal_options",
    "issue.removal_unassessed",
    "issue.removal_decided",
    "issue.removal_restored",
    "issue.removal_waiting",
    "issue.removal_wait_ended",
    "issue.removal_reminder",
    "issue.removal_withdrawn",
    "issue.comments_moved",
    "link.added",
    "link.removed",
    "comment.created",
    "comment.edited",
    "comment.deleted",
    "document.created",
    "document.updated",
    "document.moved",
    "document.archived",
    "document.unarchived",
    "document.restored",
    "document.link_added",
    "document.link_removed",
    "run.created",
    "run.promoted",
    "run.started",
    "run.finished",
    "run.limit_hit",
    "run.worktree_removed",
    "change.created",
    "change.revision_added",
    "change.state_changed",
    "change.integrated",
    "change.conflicted",
    "review.opened",
    "review.reviewer_requested",
    "review.decision_recorded",
    "review.thread_resolved",
    "review.thread_reopened",
    "gate.decided",
    "gate.overridden",
];

// ---- reading ----

const SELECT: &str = "SELECT e.id, e.name, e.user_id, e.version, e.api_version, e.description,
        e.permissions, e.subscribes, e.enabled, e.created_by, e.created, e.updated,
        k.prefix, k.last_used
    FROM extension e JOIN api_key k ON k.id = e.key_id";

fn json_list(row: &Row<'_>, at: usize) -> rusqlite::Result<Vec<String>> {
    let text: String = row.get(at)?;
    serde_json::from_str(&text).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(at, rusqlite::types::Type::Text, Box::new(err))
    })
}

fn extension_row(row: &Row<'_>) -> rusqlite::Result<Extension> {
    let subscribes: Option<String> = row.get(7)?;
    let subscribes = subscribes
        .map(|text| serde_json::from_str(&text))
        .transpose()
        .map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(err))
        })?;
    Ok(Extension {
        id: row.get(0)?,
        name: row.get(1)?,
        user_id: row.get(2)?,
        version: row.get(3)?,
        api_version: row.get(4)?,
        description: row.get(5)?,
        permissions: json_list(row, 6)?,
        subscribes,
        enabled: row.get(8)?,
        created_by: row.get(9)?,
        created: row.get(10)?,
        updated: row.get(11)?,
        key_prefix: row.get(12)?,
        key_last_used: row.get(13)?,
    })
}

fn require_owner(actor: &Principal) -> Result<(), StoreError> {
    if actor.is_owner() {
        Ok(())
    } else {
        Err(Rejection::Forbidden("only the owner can manage extensions".into()).into())
    }
}

fn require_person(actor: &Principal) -> Result<(), StoreError> {
    if actor.role == Role::Agent {
        Err(Rejection::Forbidden("only people can list extensions".into()).into())
    } else {
        Ok(())
    }
}

pub fn get_extension(conn: &Connection, id: i64) -> Result<Extension, StoreError> {
    conn.query_row(&format!("{SELECT} WHERE e.id = ?1"), [id], extension_row)
        .optional()?
        .ok_or_else(|| not_found("extension"))
}

/// Everybody who is a person may look; agents and extensions may not.
pub fn get_for(conn: &Connection, actor: &Principal, id: i64) -> Result<Extension, StoreError> {
    require_person(actor)?;
    get_extension(conn, id)
}

pub fn list_extensions(conn: &Connection, actor: &Principal) -> Result<Vec<Extension>, StoreError> {
    require_person(actor)?;
    let mut stmt = conn.prepare(&format!("{SELECT} ORDER BY e.name"))?;
    let rows = stmt.query_map([], extension_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The extension a user is, if it is one.
pub fn extension_of_user(conn: &Connection, user_id: i64) -> Result<Option<Extension>, StoreError> {
    Ok(conn
        .query_row(
            &format!("{SELECT} WHERE e.user_id = ?1"),
            [user_id],
            extension_row,
        )
        .optional()?)
}

/// The grant of the extension a user is; `None` for everybody else.
pub fn grant_of(conn: &Connection, user_id: i64) -> Result<Option<Grant>, StoreError> {
    Ok(extension_of_user(conn, user_id)?.map(|ext| Grant {
        id: ext.id,
        name: ext.name,
        enabled: ext.enabled,
        permissions: ext.permissions.into_iter().collect(),
        subscribes: ext.subscribes,
    }))
}

// ---- lifecycle ----

fn registered_payload(ext: &Extension) -> Value {
    json!({
        "name": ext.name, "version": ext.version, "api_version": ext.api_version,
        "permissions": ext.permissions, "subscribes": ext.subscribes,
        "enabled": ext.enabled, "user_id": ext.user_id, "key_prefix": ext.key_prefix,
    })
}

/// Registers an extension: record, user, key, cursor and event in the caller's
/// transaction, so a crash leaves all of them or none. Owner only. `Conflict`
/// if the name is taken.
pub fn register(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    manifest: &Manifest,
    start: Start,
) -> Result<NewExtension, StoreError> {
    require_owner(actor)?;
    let manifest = validate_manifest(manifest)?;
    let taken: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM extension WHERE name = ?1)",
        [&manifest.name],
        |row| row.get(0),
    )?;
    if taken {
        return Err(conflict(format!(
            "an extension named {} already exists",
            manifest.name
        )));
    }
    let user = auth::create_extension_user(tx, now, actor, &manifest.name)?;
    let key = auth::create_key(
        tx,
        now,
        actor,
        user.id,
        &format!("extension {}", manifest.name),
        auth::Scope::Write,
    )?;
    let permissions = serde_json::to_string(&manifest.permissions)?;
    let subscribes = manifest
        .subscribes
        .as_ref()
        .map(serde_json::to_string)
        .transpose()?;
    tx.execute(
        "INSERT INTO extension (name, user_id, key_id, version, api_version, description,
                                permissions, subscribes, enabled, created_by, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9, ?10, ?10)",
        params![
            manifest.name,
            user.id,
            key.info.id,
            manifest.version,
            manifest.api_version,
            manifest.description,
            permissions,
            subscribes,
            actor.user_id,
            now
        ],
    )?;
    let ext = get_extension(tx, tx.last_insert_rowid())?;
    let (cursor, _) = events::register_consumer(tx, now, &cursor_name(&ext.name), start)?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "extension",
        ext.id,
        "extension.registered",
        &registered_payload(&ext),
    )?;
    crate::failpoints::hit(crate::failpoints::Point::ExtensionMidRegister);
    Ok(NewExtension {
        extension: ext,
        key: key.key,
        cursor,
    })
}

/// Replaces the manifest of an extension: the name stays, the version must
/// change. The key and the cursor are kept; narrower permissions apply to the
/// very next request. Owner only.
pub fn update_manifest(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    id: i64,
    manifest: &Manifest,
) -> Result<Extension, StoreError> {
    require_owner(actor)?;
    let old = get_extension(tx, id)?;
    let manifest = validate_manifest(manifest)?;
    if manifest.name != old.name {
        return Err(invalid(
            "an extension cannot be renamed; register a new one",
        ));
    }
    if manifest.version == old.version {
        return Err(conflict(format!(
            "the extension is already at version {}; bump the version to update the manifest",
            old.version
        )));
    }
    tx.execute(
        "UPDATE extension SET version = ?1, api_version = ?2, description = ?3,
                permissions = ?4, subscribes = ?5, updated = ?6 WHERE id = ?7",
        params![
            manifest.version,
            manifest.api_version,
            manifest.description,
            serde_json::to_string(&manifest.permissions)?,
            manifest
                .subscribes
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?,
            now,
            id
        ],
    )?;
    let ext = get_extension(tx, id)?;
    let mut payload = registered_payload(&ext);
    payload["previous_version"] = json!(old.version);
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "extension",
        id,
        "extension.updated",
        &payload,
    )?;
    Ok(ext)
}

/// Switches the extension off or on. Off: its key finds nothing (401) and it
/// receives nothing, but the record and its cursor stay. Repeating the call
/// changes nothing and writes no event. Owner only.
pub fn set_enabled(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    id: i64,
    enabled: bool,
) -> Result<Extension, StoreError> {
    require_owner(actor)?;
    let ext = get_extension(tx, id)?;
    if ext.enabled == enabled {
        return Ok(ext);
    }
    tx.execute(
        "UPDATE extension SET enabled = ?1, updated = ?2 WHERE id = ?3",
        params![enabled, now, id],
    )?;
    auth::set_user_disabled(tx, ext.user_id, !enabled)?;
    let kind = if enabled {
        "extension.enabled"
    } else {
        "extension.disabled"
    };
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "extension",
        id,
        kind,
        &json!({ "name": ext.name }),
    )?;
    get_extension(tx, id)
}

/// Gives the extension a new key; the old one stops working with the commit.
/// Owner only. The secret is returned once.
pub fn rotate_key(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    id: i64,
) -> Result<auth::NewKey, StoreError> {
    require_owner(actor)?;
    let key_id: i64 = tx
        .query_row("SELECT key_id FROM extension WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .optional()?
        .ok_or_else(|| not_found("extension"))?;
    auth::rotate_key(tx, now, actor, key_id)
}

/// Removes the extension: its key is revoked, its cursor deleted (so it no
/// longer holds back event pruning) and its name freed. The user row stays,
/// switched off, because past events point at it. Owner only.
pub fn delete(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    id: i64,
) -> Result<(), StoreError> {
    require_owner(actor)?;
    let ext = get_extension(tx, id)?;
    let key_id: i64 = tx.query_row("SELECT key_id FROM extension WHERE id = ?1", [id], |row| {
        row.get(0)
    })?;
    auth::revoke_key(tx, now, actor, key_id)?;
    tx.execute(
        "DELETE FROM consumer_cursor WHERE name = ?1",
        [cursor_name(&ext.name)],
    )?;
    crate::dashboards::delete_of_extension(tx, now, actor.user_id, id)?;
    tx.execute("DELETE FROM extension WHERE id = ?1", [id])?;
    auth::retire_user(
        tx,
        ext.user_id,
        &format!("{} (deleted extension {})", ext.name, ext.id),
    )?;
    emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "extension",
        id,
        "extension.deleted",
        &json!({ "name": ext.name, "version": ext.version }),
    )?;
    Ok(())
}

// ---- events in ----

/// Who did something, as an extension sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActorView {
    pub id: i64,
    pub name: String,
    /// `human`, `agent` or `extension`.
    pub kind: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Subject {
    pub kind: String,
    pub id: i64,
}

/// One event as delivered to an extension: the stable shape of contract
/// version 1. Fields are only ever added within a version.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Envelope {
    pub id: i64,
    pub kind: String,
    /// Unix milliseconds.
    pub time: i64,
    pub actor: Option<ActorView>,
    pub subject: Subject,
    /// The project key, for events that belong to a project.
    pub project: Option<String>,
    pub payload: Value,
    pub api_version: i64,
}

/// A page of events for one extension.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Delivery {
    pub api_version: i64,
    pub events: Vec<Envelope>,
    /// Acknowledge this id to move past `events` and past the events that were
    /// looked at and left out. Never behind the last event in `events`.
    pub through: i64,
    /// More events are waiting after `through`.
    pub more: bool,
    /// The extension's stored cursor.
    pub cursor: Cursor,
}

/// The envelope of one event, as extensions and webhooks receive it.
pub fn envelope(
    conn: &Connection,
    cache: &mut HashMap<i64, Option<ActorView>>,
    e: Event,
) -> Envelope {
    let actor = e.actor.and_then(|id| {
        cache
            .entry(id)
            .or_insert_with(|| {
                auth::get_user(conn, id).ok().map(|user| ActorView {
                    id: user.id,
                    name: user.name,
                    kind: user.kind,
                })
            })
            .clone()
    });
    Envelope {
        id: e.id,
        kind: e.kind,
        time: e.created,
        actor,
        subject: Subject {
            kind: e.entity_kind,
            id: e.entity_id,
        },
        project: e.project,
        payload: e.payload,
        api_version: API_VERSION,
    }
}

/// The events the extension may read and has subscribed to, after `after`
/// (default: its stored cursor), oldest first. Does not move the cursor.
pub fn deliver(
    conn: &Connection,
    grant: &Grant,
    after: Option<i64>,
    limit: Option<i64>,
) -> Result<Delivery, StoreError> {
    let cursor = events::get_cursor(conn, &cursor_name(&grant.name))?;
    let start = after.unwrap_or(cursor.last_event_id);
    let limit = usize::try_from(
        limit
            .unwrap_or(events::DEFAULT_LIMIT)
            .clamp(1, events::MAX_LIMIT),
    )
    .unwrap_or(1);
    let mut cache = HashMap::new();
    let mut out = Vec::new();
    let mut through = start;
    let mut more = false;
    'scan: for _ in 0..MAX_SCAN_BATCHES {
        let batch = events::read_events(
            conn,
            through,
            Some(events::MAX_LIMIT),
            &EventFilter::default(),
        )?;
        let full = i64::try_from(batch.len()).is_ok_and(|n| n == events::MAX_LIMIT);
        for e in batch {
            if grant.receives(&e.kind) {
                if out.len() >= limit {
                    more = true;
                    break 'scan;
                }
                through = e.id;
                out.push(envelope(conn, &mut cache, e));
            } else {
                through = e.id;
            }
        }
        if !full {
            break;
        }
    }
    // The scan may have stopped at its batch limit with events still behind it.
    more = more || events::latest_event_id(conn)? > through;
    Ok(Delivery {
        api_version: API_VERSION,
        events: out,
        through,
        more,
        cursor,
    })
}

/// Moves the extension's cursor to `up_to` (see [`events::ack`]).
pub fn ack(
    tx: &Transaction<'_>,
    now: i64,
    grant: &Grant,
    up_to: i64,
) -> Result<Cursor, StoreError> {
    events::ack(tx, now, &cursor_name(&grant.name), up_to)
}
