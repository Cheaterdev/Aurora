//! Webhooks: send the events of one project to another system, reliably.
//!
//! # How an event gets out
//!
//! Each webhook has its own event cursor (the consumer `webhook.<id>`).
//! [`step`] reads the next batch of events after it, writes one delivery row
//! for every event the webhook subscribes to and moves the cursor, all in one
//! transaction: a crash leaves both or neither, and `UNIQUE (webhook_id,
//! event_id)` keeps a repeated pass from creating a second row. The HTTP
//! sender (in the `aurora` crate) takes due rows with [`claim_due`], sends
//! them and settles each try with [`record_attempt`], which also decides
//! whether and when to try again.
//!
//! A try that was in flight when the process died is claimed again once its
//! lease ran out, so a receiver may see the same delivery twice. Every request
//! carries the same delivery id on each try so it can tell.
//!
//! # The secret
//!
//! The signing secret is generated here, returned once (creation and
//! rotation) and kept in `webhook_secret`, a table that no read path here
//! selects except [`claim_due`]. It cannot be hashed because it signs each
//! request. It never appears in an event, a log line or an API read; it is in
//! the data file and so in backups, like every other credential the server
//! needs to run.

use std::collections::HashMap;
use std::net::IpAddr;

use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::events::{self, EventFilter, Start};
use crate::extensions::{self, subscription_matches, valid_subscription};
use crate::projects::{Project, Rejection, conflict, emit_as, get_project, invalid, not_found};
use crate::workflows::LinkAction;

/// Consumers with this prefix belong to a webhook.
pub const CURSOR_PREFIX: &str = "webhook.";
/// The kind of the event a test ping writes.
pub const PING_KIND: &str = "webhook.ping";
/// The kind of the event a workflow's "send webhook" block writes. It goes to
/// the webhook the block names only, never by subscription.
pub const WORKFLOW_KIND: &str = "workflow.webhook_sent";
pub const MAX_NAME_CHARS: usize = 80;
pub const MAX_URL_CHARS: usize = 2048;
pub const MAX_KINDS: usize = 50;
/// How much of a receiver's answer is kept in the log.
pub const RESPONSE_CAP: usize = 4096;
pub const LOG_DEFAULT_LIMIT: i64 = 50;
pub const LOG_MAX_LIMIT: i64 = 200;
/// Events one pass of [`step`] looks at.
const STEP_BATCH: i64 = 200;
const SECRET_PREFIX: &str = "whsec_";
/// Longest error text kept in the log.
const ERROR_CAP: usize = 500;

pub fn cursor_name(id: i64) -> String {
    format!("{CURSOR_PREFIX}{id}")
}

// ---- settings ----

/// What the URL of a webhook may be, set by the owner when starting the server.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UrlPolicy {
    /// Plain `http` and private targets are allowed.
    pub allow_insecure: bool,
    /// Hosts (lower case) that may be private even without `allow_insecure`.
    pub allow_hosts: Vec<String>,
}

impl UrlPolicy {
    /// Whether the delivery to `host` may reach private addresses.
    pub fn host_allowed(&self, host: &str) -> bool {
        self.allow_insecure
            || self
                .allow_hosts
                .iter()
                .any(|h| h.eq_ignore_ascii_case(host))
    }

    /// Whether `host` may be reached over plain `http`: `localhost`, a host
    /// the owner allowed, or any host when insecure webhooks are allowed.
    pub fn plain_http_ok(&self, host: &str) -> bool {
        is_loopback_host(host) || self.host_allowed(host)
    }
}

/// When a failed try is tried again, and when to give up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retry {
    /// The wait after the first try, the second and so on; the last one repeats.
    pub delays_ms: Vec<u64>,
    /// Tries in one round (a person's redelivery starts a new round).
    pub max_attempts: u32,
    /// A delivery is given up when its next try would fall later than this
    /// after the round began.
    pub max_age_ms: i64,
    /// Consecutive failed tries after which the webhook switches itself off.
    pub disable_after: i64,
}

impl Default for Retry {
    fn default() -> Self {
        Retry {
            delays_ms: vec![10_000, 30_000, 120_000, 600_000, 3_600_000, 21_600_000],
            max_attempts: 7,
            max_age_ms: 24 * 3_600_000,
            disable_after: 50,
        }
    }
}

impl Retry {
    /// The wait before the try after `attempt` (1 is the first), moved by
    /// `jitter` in -1.0..=1.0 by up to a fifth.
    pub fn delay_ms(&self, attempt: u32, jitter: f64) -> i64 {
        let at = usize::try_from(attempt.saturating_sub(1)).unwrap_or(usize::MAX);
        let base = self
            .delays_ms
            .get(at)
            .or_else(|| self.delays_ms.last())
            .copied()
            .unwrap_or(10_000);
        let jitter = jitter.clamp(-1.0, 1.0);
        let moved = (base as f64) * (1.0 + 0.2 * jitter);
        moved.max(0.0) as i64
    }
}

// ---- URLs ----

/// A webhook URL taken apart. Only `http` and `https` are accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    pub https: bool,
    /// Lower case, without the brackets of an IPv6 address.
    pub host: String,
    pub port: u16,
    /// Path and query, starting with `/`.
    pub path_and_query: String,
}

pub fn parse_url(url: &str) -> Result<ParsedUrl, String> {
    if url.chars().count() > MAX_URL_CHARS {
        return Err(format!("the URL may be at most {MAX_URL_CHARS} characters"));
    }
    if url.bytes().any(|b| b <= 0x20 || b >= 0x7f) {
        return Err("the URL may not contain spaces, control or non-ASCII characters (use punycode and percent-encoding)".into());
    }
    if url.contains('#') {
        return Err("the URL may not have a fragment".into());
    }
    let (https, rest) = if let Some(rest) = strip_scheme(url, "https://") {
        (true, rest)
    } else if let Some(rest) = strip_scheme(url, "http://") {
        (false, rest)
    } else {
        return Err("the URL must start with https:// (or http:// where that is allowed)".into());
    };
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.contains('@') {
        return Err("the URL may not contain credentials".into());
    }
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (host, after) = inner.split_once(']').ok_or("the host is not valid")?;
        let port = match after {
            "" => None,
            _ => Some(after.strip_prefix(':').ok_or("the host is not valid")?),
        };
        if host.parse::<std::net::Ipv6Addr>().is_err() {
            return Err("the host is not a valid IPv6 address".into());
        }
        (host.to_ascii_lowercase(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host.to_ascii_lowercase(), Some(port)),
            None => (authority.to_ascii_lowercase(), None),
        }
    };
    let host_ok = !host.is_empty()
        && (host.contains(':')
            || host.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            }));
    if !host_ok {
        return Err("the host is not valid".into());
    }
    let port = match port {
        None => {
            if https {
                443
            } else {
                80
            }
        }
        Some(text) => text
            .parse::<u16>()
            .ok()
            .filter(|p| *p != 0)
            .ok_or("the port is not valid")?,
    };
    let path_and_query = if tail.is_empty() {
        "/".to_string()
    } else if tail.starts_with('?') {
        format!("/{tail}")
    } else {
        tail.to_string()
    };
    Ok(ParsedUrl {
        https,
        host,
        port,
        path_and_query,
    })
}

fn strip_scheme<'a>(url: &'a str, scheme: &str) -> Option<&'a str> {
    let head = url.get(..scheme.len())?;
    head.eq_ignore_ascii_case(scheme)
        .then(|| &url[scheme.len()..])
}

/// `localhost` and the loopback addresses.
pub fn is_loopback_host(host: &str) -> bool {
    host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// Why a delivery may not go to `ip` (private, loopback, link-local,
/// unique-local, multicast, metadata and similar), `None` when it may.
pub fn blocked_address(ip: IpAddr) -> Option<&'static str> {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            if v4.is_loopback() {
                Some("a loopback address")
            } else if v4.is_unspecified() || o[0] == 0 {
                Some("an unspecified address")
            } else if v4.is_link_local() {
                Some("a link-local address (this includes cloud metadata services)")
            } else if v4.is_private() {
                Some("a private address")
            } else if o[0] == 100 && (o[1] & 0xc0) == 64 {
                Some("a shared (carrier-grade NAT) address")
            } else if v4.is_multicast() {
                Some("a multicast address")
            } else if v4.is_broadcast()
                || o[0] >= 240
                || (o[0] == 192 && o[1] == 0 && o[2] == 0)
                || (o[0] == 192 && o[1] == 0 && o[2] == 2)
                || (o[0] == 198 && o[1] == 51 && o[2] == 100)
                || (o[0] == 203 && o[1] == 0 && o[2] == 113)
                || (o[0] == 198 && (o[1] & 0xfe) == 18)
            {
                Some("a reserved address")
            } else {
                None
            }
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return blocked_address(IpAddr::V4(v4));
            }
            let s = v6.segments();
            if v6.is_loopback() {
                Some("a loopback address")
            } else if v6.is_unspecified() {
                Some("an unspecified address")
            } else if (s[0] & 0xfe00) == 0xfc00 {
                Some("a unique-local address (this includes cloud metadata services)")
            } else if (s[0] & 0xffc0) == 0xfe80 {
                Some("a link-local address")
            } else if v6.is_multicast() {
                Some("a multicast address")
            } else if s[0] == 0x64 && s[1] == 0xff9b {
                // NAT64: the embedded IPv4 address is what is reached.
                let [a, b] = s[6].to_be_bytes();
                let [c, d] = s[7].to_be_bytes();
                blocked_address(IpAddr::V4(std::net::Ipv4Addr::new(a, b, c, d)))
            } else if s[0] == 0x2001 && s[1] == 0x0db8 {
                Some("a reserved address")
            } else {
                None
            }
        }
    }
}

/// Why `host`, as written, can never be delivered to: `localhost` or a literal
/// address that [`blocked_address`] names. Other names are only known when they
/// are resolved, at each try.
fn blocked_host(host: &str) -> Option<&'static str> {
    if host == "localhost" || host.ends_with(".localhost") {
        return Some("a loopback address");
    }
    host.parse::<IpAddr>().ok().and_then(blocked_address)
}

/// Checks a URL against the policy; returns it taken apart.
pub fn check_url(url: &str, policy: &UrlPolicy) -> Result<ParsedUrl, StoreError> {
    let parsed = parse_url(url).map_err(invalid)?;
    if !policy.host_allowed(&parsed.host)
        && let Some(why) = blocked_host(&parsed.host)
    {
        return Err(invalid(format!(
            "this URL can never be delivered to: {} is {why}, and webhooks only go to public addresses. To allow it, start the server with --webhook-allow-host {}",
            parsed.host, parsed.host
        )));
    }
    if !parsed.https && !policy.plain_http_ok(&parsed.host) {
        return Err(invalid(
            "the URL must be https; plain http is allowed only for hosts the server allows with --webhook-allow-host, or everywhere with --allow-insecure-webhooks",
        ));
    }
    Ok(parsed)
}

// ---- model ----

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Webhook {
    pub id: i64,
    pub project: String,
    pub name: String,
    pub url: String,
    pub kinds: Vec<String>,
    pub enabled: bool,
    /// Why the webhook is off, when the server switched it off.
    pub disabled_reason: Option<String>,
    pub consecutive_failures: i64,
    pub created_by: i64,
    pub created: i64,
    pub updated: i64,
    /// Deliveries still waiting to be sent or tried again.
    pub pending: i64,
    /// When the last try was made.
    pub last_attempt: Option<i64>,
}

/// A webhook with its secret, in the answer to a creation or a rotation: the
/// only time the secret is shown.
#[derive(Clone, PartialEq, Eq, Serialize)]
pub struct WithSecret {
    #[serde(flatten)]
    pub webhook: Webhook,
    pub secret: String,
}

impl std::fmt::Debug for WithSecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WithSecret")
            .field("webhook", &self.webhook)
            .field("secret", &"[redacted]")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewWebhook {
    pub name: String,
    pub url: String,
    pub kinds: Vec<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WebhookPatch {
    pub name: Option<String>,
    pub url: Option<String>,
    pub kinds: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Delivery {
    /// Also the `X-Aurora-Delivery` header, the same on every try.
    pub id: i64,
    pub webhook_id: i64,
    pub event_id: i64,
    pub kind: String,
    /// `pending`, `delivered` or `failed`.
    pub state: String,
    pub attempts: i64,
    pub next_attempt: Option<i64>,
    pub created: i64,
    pub finished: Option<i64>,
    /// The newest try, when there is one.
    pub last: Option<AttemptSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AttemptSummary {
    pub time: i64,
    pub outcome: String,
    pub status: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Attempt {
    pub attempt: i64,
    pub time: i64,
    /// `ok`, `failed` or `refused` (the address was not allowed).
    pub outcome: String,
    pub status: Option<i64>,
    pub duration_ms: i64,
    /// The start of the receiver's answer, cut at 4 KiB.
    pub response: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeliveryDetail {
    #[serde(flatten)]
    pub delivery: Delivery,
    pub attempt_log: Vec<Attempt>,
}

// ---- reading ----

const SELECT: &str =
    "SELECT w.id, p.key, w.name, w.url, w.kinds_json, w.enabled, w.disabled_reason,
        w.consecutive_failures, w.created_by, w.created, w.updated,
        (SELECT COUNT(*) FROM webhook_delivery d WHERE d.webhook_id = w.id AND d.state = 'pending'),
        (SELECT MAX(a.time) FROM webhook_attempt a JOIN webhook_delivery d ON d.id = a.delivery_id
          WHERE d.webhook_id = w.id)
    FROM webhook w JOIN project p ON p.id = w.project_id";

fn webhook_row(row: &Row<'_>) -> rusqlite::Result<Webhook> {
    let kinds: String = row.get(4)?;
    let kinds = serde_json::from_str(&kinds).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(4, rusqlite::types::Type::Text, Box::new(err))
    })?;
    Ok(Webhook {
        id: row.get(0)?,
        project: row.get(1)?,
        name: row.get(2)?,
        url: row.get(3)?,
        kinds,
        enabled: row.get(5)?,
        disabled_reason: row.get(6)?,
        consecutive_failures: row.get(7)?,
        created_by: row.get(8)?,
        created: row.get(9)?,
        updated: row.get(10)?,
        pending: row.get(11)?,
        last_attempt: row.get(12)?,
    })
}

fn load(conn: &Connection, project_key: &str, id: i64) -> Result<Webhook, StoreError> {
    conn.query_row(
        &format!("{SELECT} WHERE w.id = ?1 AND p.key = ?2"),
        params![id, project_key],
        webhook_row,
    )
    .optional()?
    .ok_or_else(|| not_found("webhook"))
}

fn is_extension(conn: &Connection, actor: &Principal) -> Result<bool, StoreError> {
    Ok(extensions::extension_of_user(conn, actor.user_id)?.is_some())
}

/// People may look, and so do extensions (their permission is checked where
/// the request enters). Agents may not.
fn require_reader(conn: &Connection, actor: &Principal) -> Result<(), StoreError> {
    if actor.role == Role::Agent && !is_extension(conn, actor)? {
        return Err(Rejection::Forbidden("agents cannot use webhooks".into()).into());
    }
    Ok(())
}

/// The owner manages webhooks, and so do extensions (their permission is
/// checked where the request enters). Members read; agents may not.
fn require_manager(conn: &Connection, actor: &Principal) -> Result<(), StoreError> {
    if actor.is_owner() || (actor.role == Role::Agent && is_extension(conn, actor)?) {
        return Ok(());
    }
    if actor.role == Role::Agent {
        return Err(Rejection::Forbidden("agents cannot use webhooks".into()).into());
    }
    Err(Rejection::Forbidden("only the owner can manage webhooks".into()).into())
}

pub fn list(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
) -> Result<Vec<Webhook>, StoreError> {
    require_reader(conn, actor)?;
    let project = get_project(conn, project_key)?;
    let mut stmt = conn.prepare(&format!("{SELECT} WHERE w.project_id = ?1 ORDER BY w.id"))?;
    let rows = stmt.query_map([project.id], webhook_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn get(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
    id: i64,
) -> Result<Webhook, StoreError> {
    require_reader(conn, actor)?;
    load(conn, project_key, id)
}

// ---- writing ----

pub fn generate_secret() -> Result<String, StoreError> {
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| StoreError::Random)?;
    Ok(format!("{SECRET_PREFIX}{}", hex(&bytes)))
}

/// Lower-case hexadecimal.
pub fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0x0f)]));
    }
    out
}

fn check_name(name: &str) -> Result<String, StoreError> {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(invalid(format!(
            "the name must be 1-{MAX_NAME_CHARS} characters without control characters"
        )));
    }
    Ok(name.to_string())
}

fn check_kinds(kinds: &[String]) -> Result<Vec<String>, StoreError> {
    // None at all is fine: such a webhook is an endpoint for workflows only.
    if kinds.len() > MAX_KINDS {
        return Err(invalid(format!("at most {MAX_KINDS} event kinds")));
    }
    if let Some(bad) = kinds.iter().find(|k| !valid_subscription(k)) {
        return Err(invalid(format!(
            "cannot send {bad:?}: use an event kind such as issue.moved or a family such as issue.*; users, keys, agents, backups, automations and webhooks are not sent"
        )));
    }
    let mut kinds = kinds.to_vec();
    kinds.sort();
    kinds.dedup();
    Ok(kinds)
}

/// The payload of a webhook event. The URL is reduced to its host: a query
/// string may carry a token, and the log is kept for good.
fn payload(hook: &Webhook) -> Value {
    let host = parse_url(&hook.url).map(|u| u.host).unwrap_or_default();
    json!({
        "name": hook.name,
        "host": host,
        "kinds": hook.kinds,
        "enabled": hook.enabled,
    })
}

fn emit_hook(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    project_id: i64,
    id: i64,
    kind: &str,
    payload: &Value,
) -> Result<(), StoreError> {
    emit_as(
        tx,
        now,
        actor,
        Some(project_id),
        "webhook",
        id,
        kind,
        payload,
    )
}

fn project_of(conn: &Connection, key: &str) -> Result<Project, StoreError> {
    get_project(conn, key)
}

pub fn create(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    new: NewWebhook,
    policy: &UrlPolicy,
) -> Result<WithSecret, StoreError> {
    require_manager(tx, actor)?;
    let project = project_of(tx, project_key)?;
    let name = check_name(&new.name)?;
    check_url(&new.url, policy)?;
    let kinds = check_kinds(&new.kinds)?;
    let taken: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM webhook WHERE project_id = ?1 AND name = ?2 COLLATE NOCASE)",
        params![project.id, name],
        |r| r.get(0),
    )?;
    if taken {
        return Err(conflict(format!(
            "project {} already has a webhook named {name}",
            project.key
        )));
    }
    let secret = generate_secret()?;
    tx.execute(
        "INSERT INTO webhook (project_id, name, url, kinds_json, enabled, created_by, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![
            project.id,
            name,
            new.url,
            serde_json::to_string(&kinds)?,
            new.enabled.unwrap_or(true),
            actor.user_id,
            now
        ],
    )?;
    let id = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO webhook_secret (webhook_id, secret) VALUES (?1, ?2)",
        params![id, secret],
    )?;
    events::register_consumer(tx, now, &cursor_name(id), Start::Latest)?;
    let webhook = load(tx, &project.key, id)?;
    emit_hook(
        tx,
        now,
        Some(actor.user_id),
        project.id,
        id,
        "webhook.created",
        &payload(&webhook),
    )?;
    Ok(WithSecret { webhook, secret })
}

pub fn update(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    patch: WebhookPatch,
    policy: &UrlPolicy,
) -> Result<Webhook, StoreError> {
    require_manager(tx, actor)?;
    let project = project_of(tx, project_key)?;
    let old = load(tx, project_key, id)?;
    let name = match &patch.name {
        Some(name) => check_name(name)?,
        None => old.name.clone(),
    };
    let url = match &patch.url {
        Some(url) => {
            check_url(url, policy)?;
            url.clone()
        }
        None => old.url.clone(),
    };
    let kinds = match &patch.kinds {
        Some(kinds) => check_kinds(kinds)?,
        None => old.kinds.clone(),
    };
    if name != old.name {
        let taken: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM webhook WHERE project_id = ?1 AND name = ?2 COLLATE NOCASE AND id <> ?3)",
            params![project.id, name, id],
            |r| r.get(0),
        )?;
        if taken {
            return Err(conflict(format!(
                "project {} already has a webhook named {name}",
                project.key
            )));
        }
    }
    if name == old.name && url == old.url && kinds == old.kinds {
        return Ok(old);
    }
    tx.execute(
        "UPDATE webhook SET name = ?1, url = ?2, kinds_json = ?3, updated = ?4 WHERE id = ?5",
        params![name, url, serde_json::to_string(&kinds)?, now, id],
    )?;
    let webhook = load(tx, project_key, id)?;
    emit_hook(
        tx,
        now,
        Some(actor.user_id),
        project.id,
        id,
        "webhook.updated",
        &payload(&webhook),
    )?;
    if name != old.name {
        crate::workflows::rename_webhook(tx, now, actor, &project, &old.name, &name)?;
    }
    Ok(webhook)
}

/// Switches a webhook on or off. Turning it on clears the failure count and
/// moves its cursor to the end of the log, so it sends what happens from now
/// on and does not replay what it missed. Repeating the call writes nothing.
pub fn set_enabled(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    enabled: bool,
) -> Result<Webhook, StoreError> {
    require_manager(tx, actor)?;
    let project = project_of(tx, project_key)?;
    let old = load(tx, project_key, id)?;
    if old.enabled == enabled {
        return Ok(old);
    }
    tx.execute(
        "UPDATE webhook SET enabled = ?1, disabled_reason = NULL, consecutive_failures = 0,
                updated = ?2 WHERE id = ?3",
        params![enabled, now, id],
    )?;
    if enabled {
        let latest = events::latest_event_id(tx)?;
        events::ack_background(tx, now, &cursor_name(id), latest)?;
    }
    let kind = if enabled {
        "webhook.enabled"
    } else {
        "webhook.disabled"
    };
    emit_hook(
        tx,
        now,
        Some(actor.user_id),
        project.id,
        id,
        kind,
        &json!({ "name": old.name }),
    )?;
    load(tx, project_key, id)
}

/// A workflow with a block that sends to a webhook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkflowUse {
    pub name: String,
    pub enabled: bool,
}

/// The workflows of the project that send to each webhook, by the webhook's
/// name in lower case (ASCII, as workflows match it). A webhook nothing sends
/// to has no entry.
pub fn usage(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
) -> Result<HashMap<String, Vec<WorkflowUse>>, StoreError> {
    require_reader(conn, actor)?;
    usage_of(conn, project_key)
}

fn usage_of(
    conn: &Connection,
    project_key: &str,
) -> Result<HashMap<String, Vec<WorkflowUse>>, StoreError> {
    let mut used: HashMap<String, Vec<WorkflowUse>> = HashMap::new();
    for workflow in crate::workflows::every_workflow(conn, project_key)? {
        let mut names: Vec<String> = workflow
            .definition
            .links
            .iter()
            .filter_map(|link| match &link.action {
                LinkAction::SendWebhook { webhook } => Some(webhook.to_ascii_lowercase()),
                _ => None,
            })
            .collect();
        names.sort();
        names.dedup();
        for name in names {
            used.entry(name).or_default().push(WorkflowUse {
                name: workflow.definition.name.clone(),
                enabled: workflow.enabled,
            });
        }
    }
    Ok(used)
}

/// Removes the webhook, its secret, its cursor and its delivery log. Refused
/// while a workflow sends to it; [`delete_used`] removes it all the same.
pub fn delete(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
) -> Result<(), StoreError> {
    remove(tx, now, actor, project_key, id, false)
}

/// [`delete`] for a caller who has said that workflows may lose the webhook.
/// Their blocks then fail until a webhook of that name exists again.
pub fn delete_used(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
) -> Result<(), StoreError> {
    remove(tx, now, actor, project_key, id, true)
}

fn remove(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    even_if_used: bool,
) -> Result<(), StoreError> {
    require_manager(tx, actor)?;
    let project = project_of(tx, project_key)?;
    let old = load(tx, project_key, id)?;
    if !even_if_used
        && let Some(uses) = usage_of(tx, project_key)?.get(&old.name.to_ascii_lowercase())
    {
        let names: Vec<&str> = uses.iter().map(|used| used.name.as_str()).collect();
        return Err(conflict(format!(
            "workflows send to webhook {}: {}; to delete it all the same, ask with force",
            old.name,
            names.join(", ")
        )));
    }
    tx.execute(
        "DELETE FROM consumer_cursor WHERE name = ?1",
        [cursor_name(id)],
    )?;
    tx.execute("DELETE FROM webhook WHERE id = ?1", [id])?;
    emit_hook(
        tx,
        now,
        Some(actor.user_id),
        project.id,
        id,
        "webhook.deleted",
        &json!({ "name": old.name }),
    )?;
    Ok(())
}

/// Gives the webhook a new secret; the old one stops signing with the commit.
pub fn rotate_secret(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
) -> Result<WithSecret, StoreError> {
    require_manager(tx, actor)?;
    let project = project_of(tx, project_key)?;
    let webhook = load(tx, project_key, id)?;
    let secret = generate_secret()?;
    tx.execute(
        "UPDATE webhook_secret SET secret = ?1 WHERE webhook_id = ?2",
        params![secret, id],
    )?;
    emit_hook(
        tx,
        now,
        Some(actor.user_id),
        project.id,
        id,
        "webhook.secret_rotated",
        &json!({ "name": webhook.name }),
    )?;
    Ok(WithSecret { webhook, secret })
}

// ---- the delivery log ----

const DELIVERY_SELECT: &str = "SELECT d.id, d.webhook_id, d.event_id, d.kind, d.state, d.attempts,
        d.next_attempt, d.created, d.finished,
        (SELECT a.time FROM webhook_attempt a WHERE a.delivery_id = d.id ORDER BY a.attempt DESC, a.id DESC LIMIT 1),
        (SELECT a.outcome FROM webhook_attempt a WHERE a.delivery_id = d.id ORDER BY a.attempt DESC, a.id DESC LIMIT 1),
        (SELECT a.status FROM webhook_attempt a WHERE a.delivery_id = d.id ORDER BY a.attempt DESC, a.id DESC LIMIT 1)
    FROM webhook_delivery d";

fn delivery_row(row: &Row<'_>) -> rusqlite::Result<Delivery> {
    let state: String = row.get(4)?;
    let next: i64 = row.get(6)?;
    let time: Option<i64> = row.get(9)?;
    let outcome: Option<String> = row.get(10)?;
    let status: Option<i64> = row.get(11)?;
    Ok(Delivery {
        id: row.get(0)?,
        webhook_id: row.get(1)?,
        event_id: row.get(2)?,
        kind: row.get(3)?,
        next_attempt: (state == "pending").then_some(next),
        state,
        attempts: row.get(5)?,
        created: row.get(7)?,
        finished: row.get(8)?,
        last: time.zip(outcome).map(|(time, outcome)| AttemptSummary {
            time,
            outcome,
            status,
        }),
    })
}

/// The deliveries of a webhook, newest first. `state` limits them to one
/// state; `before` is a delivery id to page from.
pub fn list_deliveries(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
    id: i64,
    state: Option<&str>,
    before: Option<i64>,
    limit: Option<i64>,
) -> Result<Vec<Delivery>, StoreError> {
    require_reader(conn, actor)?;
    load(conn, project_key, id)?;
    if let Some(state) = state
        && !matches!(state, "pending" | "delivered" | "failed")
    {
        return Err(invalid("state must be pending, delivered or failed"));
    }
    let limit = limit.unwrap_or(LOG_DEFAULT_LIMIT).clamp(1, LOG_MAX_LIMIT);
    let mut stmt = conn.prepare(&format!(
        "{DELIVERY_SELECT} WHERE d.webhook_id = ?1 AND (?2 IS NULL OR d.state = ?2)
           AND (?3 IS NULL OR d.id < ?3) ORDER BY d.id DESC LIMIT ?4"
    ))?;
    let rows = stmt.query_map(params![id, state, before, limit], delivery_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn load_delivery(
    conn: &Connection,
    webhook_id: i64,
    delivery_id: i64,
) -> Result<Delivery, StoreError> {
    conn.query_row(
        &format!("{DELIVERY_SELECT} WHERE d.id = ?1 AND d.webhook_id = ?2"),
        params![delivery_id, webhook_id],
        delivery_row,
    )
    .optional()?
    .ok_or_else(|| not_found("delivery"))
}

/// One delivery with every try made for it.
pub fn get_delivery(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
    id: i64,
    delivery_id: i64,
) -> Result<DeliveryDetail, StoreError> {
    require_reader(conn, actor)?;
    load(conn, project_key, id)?;
    let delivery = load_delivery(conn, id, delivery_id)?;
    let mut stmt = conn.prepare(
        "SELECT attempt, time, outcome, status, duration_ms, response, error
         FROM webhook_attempt WHERE delivery_id = ?1 ORDER BY attempt, id",
    )?;
    let rows = stmt.query_map([delivery_id], |row| {
        Ok(Attempt {
            attempt: row.get(0)?,
            time: row.get(1)?,
            outcome: row.get(2)?,
            status: row.get(3)?,
            duration_ms: row.get(4)?,
            response: row.get(5)?,
            error: row.get(6)?,
        })
    })?;
    Ok(DeliveryDetail {
        delivery,
        attempt_log: rows.collect::<Result<_, _>>()?,
    })
}

/// Sends a delivery again, with the same delivery id: a new try at once, with
/// a fresh budget of tries. Only a delivery that has settled can be sent again.
pub fn redeliver(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    delivery_id: i64,
) -> Result<Delivery, StoreError> {
    require_manager(tx, actor)?;
    load(tx, project_key, id)?;
    let current = load_delivery(tx, id, delivery_id)?;
    if current.state == "pending" {
        return Err(conflict(
            "this delivery is still waiting to be sent; it will be tried again by itself",
        ));
    }
    tx.execute(
        "UPDATE webhook_delivery SET state = 'pending', round_attempts = 0, round_started = ?1,
                next_attempt = ?1, finished = NULL WHERE id = ?2",
        params![now, delivery_id],
    )?;
    load_delivery(tx, id, delivery_id)
}

/// Writes a `webhook.ping` event and a delivery for it, sent even when the
/// webhook is switched off, so a URL can be tried before turning it on.
pub fn ping(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
) -> Result<Delivery, StoreError> {
    require_manager(tx, actor)?;
    let project = project_of(tx, project_key)?;
    let hook = load(tx, project_key, id)?;
    emit_hook(
        tx,
        now,
        Some(actor.user_id),
        project.id,
        id,
        PING_KIND,
        &json!({ "name": hook.name, "message": "a test delivery asked for by a person" }),
    )?;
    let event_id = events::latest_event_id(tx)?;
    tx.execute(
        "INSERT INTO webhook_delivery (webhook_id, event_id, kind, state, round_started, next_attempt, created)
         VALUES (?1, ?2, ?3, 'pending', ?4, ?4, ?4)",
        params![id, event_id, PING_KIND, now],
    )?;
    load_delivery(tx, id, tx.last_insert_rowid())
}

// ---- workflows ----

/// What a workflow's block sends; the card and the trigger are added here.
pub(crate) struct FromWorkflow<'a> {
    pub project_id: i64,
    pub workflow_id: i64,
    pub workflow: &'a str,
    pub link: &'a str,
    /// The name of the webhook of the project.
    pub webhook: &'a str,
    pub issue_id: i64,
    pub trigger: &'a events::Event,
}

/// Writes a [`WORKFLOW_KIND`] event and its delivery in the caller's
/// transaction, so both exist exactly when what set them off is committed.
/// `Err` says why nothing was written.
pub(crate) fn send_for_workflow(
    tx: &Transaction<'_>,
    now: i64,
    actor: i64,
    send: &FromWorkflow<'_>,
) -> Result<Result<(), String>, StoreError> {
    let hook: Option<(i64, bool, String)> = tx
        .query_row(
            "SELECT id, enabled, name FROM webhook
             WHERE project_id = ?1 AND name = ?2 COLLATE NOCASE",
            params![send.project_id, send.webhook],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((id, enabled, name)) = hook else {
        return Ok(Err(format!("there is no webhook named {:?}", send.webhook)));
    };
    if !enabled {
        return Ok(Err(format!("the webhook {name:?} is switched off")));
    }
    let issue = tx.query_row(
        "SELECT p.key, i.number, i.title, c.state_type
         FROM issue i JOIN project p ON p.id = i.project_id
         JOIN \"column\" c ON c.id = i.column_id WHERE i.id = ?1",
        [send.issue_id],
        |r| {
            let key: String = r.get(0)?;
            let number: i64 = r.get(1)?;
            Ok(json!({
                "id": send.issue_id,
                "key": format!("{key}-{number}"),
                "title": r.get::<_, String>(2)?,
                "state_type": r.get::<_, String>(3)?,
            }))
        },
    )?;
    emit_as(
        tx,
        now,
        Some(actor),
        Some(send.project_id),
        "workflow",
        send.workflow_id,
        WORKFLOW_KIND,
        &json!({
            "workflow": send.workflow,
            "link": send.link,
            "webhook": name,
            "issue": issue,
            "trigger": {
                "id": send.trigger.id,
                "kind": send.trigger.kind,
                "payload": send.trigger.payload,
            },
        }),
    )?;
    let event_id = events::latest_event_id(tx)?;
    tx.execute(
        "INSERT INTO webhook_delivery (webhook_id, event_id, kind, state, round_started, next_attempt, created)
         VALUES (?1, ?2, ?3, 'pending', ?4, ?4, ?4)",
        params![id, event_id, WORKFLOW_KIND, now],
    )?;
    Ok(Ok(()))
}

// ---- the consumer ----

fn matches(kinds: &[String], kind: &str) -> bool {
    extensions::kind_permission(kind).is_some()
        && kinds.iter().any(|entry| subscription_matches(entry, kind))
}

/// Looks at the next batch of events for the first webhook that is behind,
/// writes a delivery row for each event it subscribes to and moves its cursor,
/// in the caller's transaction. Returns whether anything was done; `false`
/// means every webhook is caught up. A switched-off webhook skips ahead
/// without creating deliveries.
pub fn step(tx: &Transaction<'_>, now: i64) -> Result<bool, StoreError> {
    let latest = events::latest_event_id(tx)?;
    let hooks: Vec<(i64, i64, bool, String)> = {
        let mut stmt =
            tx.prepare("SELECT id, project_id, enabled, kinds_json FROM webhook ORDER BY id")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for (id, project_id, enabled, kinds) in hooks {
        let name = cursor_name(id);
        let cursor = events::get_cursor(tx, &name)?;
        if cursor.last_event_id >= latest {
            continue;
        }
        if !enabled {
            events::ack_background(tx, now, &name, latest)?;
            return Ok(true);
        }
        let kinds: Vec<String> = serde_json::from_str(&kinds)?;
        let batch = events::read_events(
            tx,
            cursor.last_event_id,
            Some(STEP_BATCH),
            &EventFilter::default(),
        )?;
        let Some(last) = batch.last().map(|e| e.id) else {
            continue;
        };
        let mut created = 0;
        for event in &batch {
            // Imported history is not news; the one `import.finished` event is.
            let imported =
                event.kind != "import.finished" && crate::projects::is_imported(&event.payload);
            if !imported && event.project_id == Some(project_id) && matches(&kinds, &event.kind) {
                created += tx.execute(
                    "INSERT OR IGNORE INTO webhook_delivery
                        (webhook_id, event_id, kind, state, round_started, next_attempt, created)
                     VALUES (?1, ?2, ?3, 'pending', ?4, ?4, ?4)",
                    params![id, event.id, event.kind, now],
                )?;
            }
        }
        if created > 0 {
            crate::failpoints::hit(crate::failpoints::Point::WebhookMidStep);
        }
        events::ack_background(tx, now, &name, last)?;
        return Ok(true);
    }
    Ok(false)
}

// ---- the sender ----

/// A delivery that is due, with what the sender needs to make the request.
#[derive(Clone, PartialEq, Eq)]
pub struct Due {
    pub delivery_id: i64,
    pub webhook_id: i64,
    pub webhook_name: String,
    pub event_id: i64,
    pub kind: String,
    /// The number of the try about to be made (1 is the first).
    pub attempt: i64,
    pub url: String,
    pub secret: String,
}

impl std::fmt::Debug for Due {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Due")
            .field("delivery_id", &self.delivery_id)
            .field("webhook_id", &self.webhook_id)
            .field("attempt", &self.attempt)
            .field("secret", &"[redacted]")
            .finish_non_exhaustive()
    }
}

/// Gives up on deliveries that waited longer than `max_age_ms` (a webhook that
/// stayed off while they were due), logging why.
fn expire(tx: &Transaction<'_>, now: i64, max_age_ms: i64) -> Result<(), StoreError> {
    let stale: Vec<(i64, i64)> = {
        let mut stmt = tx.prepare(
            "SELECT id, attempts FROM webhook_delivery
             WHERE state = 'pending' AND round_started + ?1 < ?2",
        )?;
        let rows = stmt.query_map(params![max_age_ms, now], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for (id, attempts) in stale {
        tx.execute(
            "INSERT INTO webhook_attempt (delivery_id, attempt, time, outcome, status, duration_ms, error)
             VALUES (?1, ?2, ?3, 'failed', NULL, 0, 'gave up: the delivery could not be sent within its time limit')",
            params![id, attempts + 1, now],
        )?;
        tx.execute(
            "UPDATE webhook_delivery SET state = 'failed', attempts = attempts + 1, finished = ?1 WHERE id = ?2",
            params![now, id],
        )?;
    }
    Ok(())
}

/// The deliveries due at `now`, oldest first, at most `limit`. Each one is
/// leased for `lease_ms`: it is not handed out again until then, so a sender
/// that dies mid-request does not lose it and a slow one is not doubled.
pub fn claim_due(
    tx: &Transaction<'_>,
    now: i64,
    limit: i64,
    lease_ms: i64,
    max_age_ms: i64,
) -> Result<Vec<Due>, StoreError> {
    expire(tx, now, max_age_ms)?;
    let due: Vec<Due> = {
        let mut stmt = tx.prepare(
            "SELECT d.id, d.webhook_id, w.name, d.event_id, d.kind, d.attempts, w.url, s.secret
             FROM webhook_delivery d
             JOIN webhook w ON w.id = d.webhook_id
             JOIN webhook_secret s ON s.webhook_id = w.id
             WHERE d.state = 'pending' AND d.next_attempt <= ?1
               AND (w.enabled = 1 OR d.kind = ?2)
             ORDER BY d.next_attempt, d.id LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![now, PING_KIND, limit], |r| {
            let attempts: i64 = r.get(5)?;
            Ok(Due {
                delivery_id: r.get(0)?,
                webhook_id: r.get(1)?,
                webhook_name: r.get(2)?,
                event_id: r.get(3)?,
                kind: r.get(4)?,
                attempt: attempts + 1,
                url: r.get(6)?,
                secret: r.get(7)?,
            })
        })?;
        rows.collect::<Result<_, _>>()?
    };
    for item in &due {
        tx.execute(
            "UPDATE webhook_delivery SET next_attempt = ?1 WHERE id = ?2",
            params![now + lease_ms, item.delivery_id],
        )?;
    }
    Ok(due)
}

/// The JSON body of the delivery: the event in the extension envelope.
/// `None` when the event no longer exists.
pub fn body_for(conn: &Connection, event_id: i64) -> Result<Option<String>, StoreError> {
    let found = events::read_events(conn, event_id - 1, Some(1), &EventFilter::default())?;
    let Some(event) = found.into_iter().find(|e| e.id == event_id) else {
        return Ok(None);
    };
    let mut cache = HashMap::new();
    let envelope = extensions::envelope(conn, &mut cache, event);
    Ok(Some(serde_json::to_string(&envelope)?))
}

/// How one try ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tried {
    pub outcome: TryOutcome,
    pub status: Option<u16>,
    pub duration_ms: i64,
    pub response: String,
    pub error: String,
    /// Trying again cannot help (the event is gone); `410 Gone` counts too.
    pub permanent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TryOutcome {
    Ok,
    Failed,
    /// The address was not allowed; nothing was sent.
    Refused,
}

impl TryOutcome {
    fn as_str(self) -> &'static str {
        match self {
            TryOutcome::Ok => "ok",
            TryOutcome::Failed => "failed",
            TryOutcome::Refused => "refused",
        }
    }
}

/// What [`record_attempt`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settled {
    /// `delivered`, `failed` or `pending` (it will be tried again).
    pub state: String,
    /// When the next try is due, while `pending`.
    pub next_attempt: Option<i64>,
    /// This failure switched the webhook off.
    pub auto_disabled: bool,
}

fn truncate(text: &str, cap: usize) -> String {
    if text.len() <= cap {
        return text.to_string();
    }
    let mut end = cap;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Records one try and settles the delivery: delivered on success; on failure
/// either a new due time (backoff moved by `jitter`) or `failed` once the
/// tries or the time are used up, or at once for `410 Gone`. A webhook whose
/// failures reach `retry.disable_after` in a row is switched off with an event.
/// A delivery that is no longer pending (a redelivery raced it) is left alone.
pub fn record_attempt(
    tx: &Transaction<'_>,
    now: i64,
    delivery_id: i64,
    tried: &Tried,
    retry: &Retry,
    jitter: f64,
) -> Result<Settled, StoreError> {
    let row: Option<(i64, String, i64, i64, i64)> = tx
        .query_row(
            "SELECT webhook_id, state, attempts, round_attempts, round_started
             FROM webhook_delivery WHERE id = ?1",
            [delivery_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    let Some((webhook_id, state, attempts, round_attempts, round_started)) = row else {
        return Ok(Settled {
            state: "failed".into(),
            next_attempt: None,
            auto_disabled: false,
        });
    };
    if state != "pending" {
        return Ok(Settled {
            state,
            next_attempt: None,
            auto_disabled: false,
        });
    }
    let attempts = attempts + 1;
    let round_attempts = round_attempts + 1;
    tx.execute(
        "INSERT INTO webhook_attempt (delivery_id, attempt, time, outcome, status, duration_ms, response, error)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            delivery_id,
            attempts,
            now,
            tried.outcome.as_str(),
            tried.status.map(i64::from),
            tried.duration_ms,
            truncate(&tried.response, RESPONSE_CAP),
            truncate(&tried.error, ERROR_CAP),
        ],
    )?;
    if tried.outcome == TryOutcome::Ok {
        tx.execute(
            "UPDATE webhook_delivery SET state = 'delivered', attempts = ?1, round_attempts = ?2,
                    finished = ?3 WHERE id = ?4",
            params![attempts, round_attempts, now, delivery_id],
        )?;
        tx.execute(
            "UPDATE webhook SET consecutive_failures = 0 WHERE id = ?1",
            [webhook_id],
        )?;
        return Ok(Settled {
            state: "delivered".into(),
            next_attempt: None,
            auto_disabled: false,
        });
    }
    let gone = tried.permanent || tried.status == Some(410);
    let attempts_left = u32::try_from(round_attempts).unwrap_or(u32::MAX) < retry.max_attempts;
    let next = now + retry.delay_ms(u32::try_from(round_attempts).unwrap_or(u32::MAX), jitter);
    let again = !gone && attempts_left && next <= round_started + retry.max_age_ms;
    let settled = if again {
        tx.execute(
            "UPDATE webhook_delivery SET attempts = ?1, round_attempts = ?2, next_attempt = ?3 WHERE id = ?4",
            params![attempts, round_attempts, next, delivery_id],
        )?;
        Settled {
            state: "pending".into(),
            next_attempt: Some(next),
            auto_disabled: false,
        }
    } else {
        tx.execute(
            "UPDATE webhook_delivery SET state = 'failed', attempts = ?1, round_attempts = ?2,
                    finished = ?3 WHERE id = ?4",
            params![attempts, round_attempts, now, delivery_id],
        )?;
        Settled {
            state: "failed".into(),
            next_attempt: None,
            auto_disabled: false,
        }
    };
    tx.execute(
        "UPDATE webhook SET consecutive_failures = consecutive_failures + 1 WHERE id = ?1",
        [webhook_id],
    )?;
    let (enabled, failures, project_id, name): (bool, i64, i64, String) = tx.query_row(
        "SELECT enabled, consecutive_failures, project_id, name FROM webhook WHERE id = ?1",
        [webhook_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    if enabled && failures >= retry.disable_after {
        let reason = format!(
            "switched off after {failures} failed tries in a row; the last was: {}",
            truncate(&tried.error, 200)
        );
        tx.execute(
            "UPDATE webhook SET enabled = 0, disabled_reason = ?1, updated = ?2 WHERE id = ?3",
            params![reason, now, webhook_id],
        )?;
        emit_hook(
            tx,
            now,
            None,
            project_id,
            webhook_id,
            "webhook.auto_disabled",
            &json!({ "name": name, "consecutive_failures": failures, "reason": reason }),
        )?;
        return Ok(Settled {
            auto_disabled: true,
            ..settled
        });
    }
    Ok(settled)
}

// ---- retention ----

/// Removes finished deliveries (and their tries) that settled before
/// `older_than`, at most `batch` of them; pending ones are never removed.
/// Returns how many deliveries went.
pub fn prune_log(tx: &Transaction<'_>, older_than: i64, batch: usize) -> Result<usize, StoreError> {
    let removed = tx.execute(
        "DELETE FROM webhook_delivery WHERE id IN (
             SELECT id FROM webhook_delivery
             WHERE state <> 'pending' AND finished < ?1 ORDER BY id LIMIT ?2)",
        params![older_than, batch as i64],
    )?;
    Ok(removed)
}
