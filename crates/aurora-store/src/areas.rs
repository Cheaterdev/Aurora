//! Areas: the code an issue says it touches, so runs that would collide are not
//! started together.
//!
//! An area is text, stored normalised ([`normalize`]):
//!
//! * a **path** in the repository: a folder (`crates/aurora-store`) or a file
//!   (`docs/api.md`), with `/` as separator, no leading `./` or `/`, no trailing
//!   `/`, no `..`. `.` is the whole repository;
//! * a **named area** (`@store`, `@docs`): the project context of that name
//!   (compared without case). The paths of the context are what the name stands
//!   for ([`get_map`]); before two area sets are compared every name is replaced
//!   by them ([`resolve`]). A name with no such context, or whose context has no
//!   paths, is *unknown* and counts as touching everything, the safe default.
//!
//! Two paths overlap when they are equal or one is a folder that contains the
//! other (compared by whole components, so `crates/a` does not contain
//! `crates/ab`). An issue without areas overlaps nothing: Aurora cannot tell what
//! it touches, so it is never held and never holds another (the coordinator is
//! told such tasks are *undeclared*).
//!
//! # Context paths
//!
//! A project context may own paths. A task's *effective* areas
//! ([`effective_of_issue`]) are those of its context (none when it is archived)
//! followed by the task's own, and every comparison uses them. A run created
//! while its context has paths keeps that list (`run.areas`).
//!
//! # The hold
//!
//! A run is **held** (it waits in the queue, whatever the limits say) while an
//! active run of another issue in the same repository (the same `repo_path`) has
//! an overlapping area. For a queued run only the runs that are older than it
//! count, so two held runs never wait for each other. A person may release a
//! hold ([`override_hold`]); the run is then never held again and starts as soon
//! as the limits allow. The hold reduces conflicts, it does not remove them: two
//! working copies can still collide when merged.
//!
//! The hold is the execution gate [`AreaHold`]; the run queue asks it through
//! [`crate::gates`] and records its decisions as `gate.decided` events.
//!
//! # Declared versus actual
//!
//! A finished run that kept changes records the files it changed
//! (`run.changed_paths`). [`check_issue`] compares them with the issue's
//! areas *when read*: files outside every path area are a mismatch. An issue
//! with a named area cannot be checked that way and is `unchecked`.
//!
//! # Events
//!
//! Entity kind `issue`: `issue.areas_changed` `{areas: [...]}` (the new list).
//! Entity kind `run`: `run.hold_overridden` `{issue}`. Neither changes anything
//! the replay models.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::json;

use crate::StoreError;
use crate::auth::Principal;
use crate::gates::{self, Block, Gate, Lasting, Lift, Operation, Owner, Subject, Verdict};
use crate::projects::{Rejection, conflict, emit, emit_as, get_project, invalid, not_found};
use crate::runs::{self, RunStatus};

/// An issue declares at most this many areas.
pub const MAX_AREAS: usize = 50;
/// One area is at most this many characters once normalised.
pub const MAX_AREA_CHARS: usize = 300;
/// A run records at most this many changed files.
pub const MAX_CHANGED_PATHS: usize = 500;
/// The prompt lists at most this many tasks per list.
pub const MAX_PLAN_ITEMS: usize = 100;

/// The text of a hold, as the queue and the run show it.
pub fn hold_reason(identifiers: &[String]) -> String {
    format!("touches the same code as {}", identifiers.join(", "))
}

/// A hold's text, with a warning when the held issue names an area that is not
/// in its project's map (it then counts as touching everything).
pub fn hold_text(
    conn: &Connection,
    issue_id: i64,
    holders: &[String],
) -> Result<String, StoreError> {
    let unknown = resolved_of_issue(conn, issue_id)?.unknown;
    Ok(hold_reason(holders) + &unknown_warning(&unknown))
}

/// The paths the issue's context gives it; none without one or once archived.
pub fn context_paths_of_issue(conn: &Connection, issue_id: i64) -> Result<Vec<String>, StoreError> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT c.paths FROM issue i JOIN project_context c ON c.id = i.context_id
             WHERE i.id = ?1 AND c.archived = 0",
            [issue_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default())
}

/// The areas an issue touches now: its context's paths, then its own.
pub fn effective_of_issue(conn: &Connection, issue_id: i64) -> Result<Vec<String>, StoreError> {
    let mut areas = context_paths_of_issue(conn, issue_id)?;
    for area in areas_of_issue(conn, issue_id)? {
        if !areas.contains(&area) {
            areas.push(area);
        }
    }
    Ok(areas)
}

/// Fixes a new run's list when the card's context or the run's area (which
/// may be the team's own instead) has paths.
pub(crate) fn keep_for_run(
    tx: &Transaction<'_>,
    run_id: i64,
    issue_id: i64,
    area: Option<i64>,
) -> Result<(), StoreError> {
    let raw: Option<String> = tx
        .query_row(
            "SELECT paths FROM project_context WHERE id = ?1 AND archived = 0",
            [area],
            |row| row.get(0),
        )
        .optional()?;
    let mut areas: Vec<String> = raw
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default();
    if areas.is_empty() && context_paths_of_issue(tx, issue_id)?.is_empty() {
        return Ok(());
    }
    for own in areas_of_issue(tx, issue_id)? {
        if !areas.contains(&own) {
            areas.push(own);
        }
    }
    tx.execute(
        "UPDATE run SET areas = ?1 WHERE id = ?2",
        params![
            serde_json::to_string(&areas).unwrap_or_else(|_| "[]".into()),
            run_id
        ],
    )?;
    Ok(())
}

/// What an existing run occupies. A run without a list of its own follows the
/// task's own areas: paths a context gains later do not reach it.
fn areas_of_run(conn: &Connection, run_id: i64, issue_id: i64) -> Result<Vec<String>, StoreError> {
    let kept: Option<String> =
        conn.query_row("SELECT areas FROM run WHERE id = ?1", [run_id], |row| {
            row.get(0)
        })?;
    match kept.and_then(|raw| serde_json::from_str(&raw).ok()) {
        Some(areas) => Ok(areas),
        None => areas_of_issue(conn, issue_id),
    }
}

/// The warning a hold shows for names the map does not know; empty for none.
fn unknown_warning(unknown: &[String]) -> String {
    if unknown.is_empty() {
        return String::new();
    }
    format!(
        " (warning: {} names no context with paths, so it counts as touching everything)",
        unknown.join(", ")
    )
}

/// One named area of a project: the path prefixes the name stands for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NamedArea {
    pub name: String,
    pub prefixes: Vec<String>,
}

/// Declared areas with every name replaced by its prefixes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Resolved {
    /// Path prefixes only. An unknown name contributes `.` (everything).
    pub prefixes: Vec<String>,
    /// Names that are not in the map.
    pub unknown: Vec<String>,
    /// The known names among the declared areas, with their prefixes.
    pub names: Vec<NamedArea>,
}

/// Replaces the names in `areas` by their prefixes from `map`. Pure.
pub fn resolve(map: &[NamedArea], areas: &[String]) -> Resolved {
    let mut out = Resolved::default();
    for area in areas {
        if !is_named(area) {
            if !out.prefixes.contains(area) {
                out.prefixes.push(area.clone());
            }
            continue;
        }
        let found = map.iter().find(|entry| entry.name == *area);
        let list: &[String] = match found {
            Some(entry) => {
                out.names.push(entry.clone());
                &entry.prefixes
            }
            None => {
                out.unknown.push(area.clone());
                &[]
            }
        };
        let everything = [".".to_string()];
        for prefix in if found.is_some() { list } else { &everything } {
            if !out.prefixes.contains(prefix) {
                out.prefixes.push(prefix.clone());
            }
        }
    }
    out
}

/// What the names of a project stand for: its contexts that have paths and a
/// name that can be written after `@`. Archived contexts keep their name's
/// meaning, so archiving does not turn `@name` into "everything".
pub fn get_map(conn: &Connection, project_id: i64) -> Result<Vec<NamedArea>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT name, paths FROM project_context
         WHERE project_id = ?1 AND paths <> '[]' ORDER BY name, id",
    )?;
    let rows = stmt
        .query_map([project_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(name, raw)| {
            Some(NamedArea {
                name: normalize(&format!("@{name}")).ok()?,
                prefixes: serde_json::from_str(&raw).unwrap_or_default(),
            })
        })
        .collect())
}

/// The area map of the project with this key.
pub fn map_of_project(conn: &Connection, key: &str) -> Result<Vec<NamedArea>, StoreError> {
    get_map(conn, get_project(conn, key)?.id)
}

fn resolved_of_issue(conn: &Connection, issue_id: i64) -> Result<Resolved, StoreError> {
    let project_id: i64 = conn.query_row(
        "SELECT project_id FROM issue WHERE id = ?1",
        [issue_id],
        |row| row.get(0),
    )?;
    let areas = effective_of_issue(conn, issue_id)?;
    Ok(resolve(&get_map(conn, project_id)?, &areas))
}

/// The paths of a context are what its name stands for, so none of them may be
/// a name itself.
pub(crate) fn check_context_paths(paths: &[String]) -> Result<(), StoreError> {
    match paths.iter().find(|path| is_named(path)) {
        Some(name) => Err(invalid(format!(
            "{name} is a name: a context lists folders or files"
        ))),
        None => Ok(()),
    }
}

/// An issue's names are checked on save once any name stands for paths. Until
/// then any name is accepted (and unknown).
pub(crate) fn check_names_known(
    conn: &Connection,
    project_id: i64,
    areas: &[String],
) -> Result<(), StoreError> {
    let map = get_map(conn, project_id)?;
    if map.is_empty() {
        return Ok(());
    }
    for area in areas.iter().filter(|area| is_named(area)) {
        if !map.iter().any(|entry| entry.name == *area) {
            return Err(invalid(format!(
                "{area} names no context with paths in this project"
            )));
        }
    }
    Ok(())
}

/// Whether a queue reason is an area hold.
pub fn is_hold_reason(reason: &str) -> bool {
    reason.starts_with("touches the same code as ")
}

fn is_named(area: &str) -> bool {
    area.starts_with('@')
}

/// The canonical form of one area, or why it is not one.
pub fn normalize(text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() {
        return Err("an area must not be empty".to_string());
    }
    if text.contains('\0') || text.chars().any(char::is_control) {
        return Err("an area must not contain control characters".to_string());
    }
    if let Some(name) = text.strip_prefix('@') {
        let name = name.trim().to_lowercase();
        let valid = !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'));
        if !valid {
            return Err(format!(
                "a named area is @ and letters, digits, - _ . or :, not {text:?}"
            ));
        }
        return finish(format!("@{name}"));
    }
    let unified = text.replace('\\', "/");
    let mut parts: Vec<&str> = Vec::new();
    for part in unified.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err("an area must not contain ..".to_string()),
            other => parts.push(other.trim_end()),
        }
    }
    if parts.iter().any(|part| part.is_empty()) {
        return Err("an area has an empty folder name".to_string());
    }
    if parts.first().is_some_and(|first| first.ends_with(':')) {
        return Err("an area is relative to the repository, not a drive path".to_string());
    }
    finish(if parts.is_empty() {
        ".".to_string()
    } else {
        parts.join("/")
    })
}

fn finish(area: String) -> Result<String, String> {
    if area.chars().count() > MAX_AREA_CHARS {
        return Err(format!(
            "an area must be at most {MAX_AREA_CHARS} characters"
        ));
    }
    Ok(area)
}

/// Whether two normalised areas touch the same code. Names are compared only
/// with themselves here; [`resolve`] them first to compare through the map.
pub fn overlaps(a: &str, b: &str) -> bool {
    match (is_named(a), is_named(b)) {
        (true, true) => a == b,
        (false, false) => contains(a, b) || contains(b, a),
        _ => false,
    }
}

/// `outer` is the same path as `inner` or a folder above it.
pub(crate) fn contains(outer: &str, inner: &str) -> bool {
    outer == "."
        || outer == inner
        || inner
            .strip_prefix(outer)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether any area of `a` overlaps any area of `b`.
pub fn any_overlap(a: &[String], b: &[String]) -> bool {
    a.iter().any(|x| b.iter().any(|y| overlaps(x, y)))
}

/// What comparing declared areas with the files a run changed found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    /// Every changed file is inside a declared path area.
    Match,
    /// Some changed files are outside every declared area.
    Mismatch,
    /// It cannot be decided: no areas declared, or a named area is among them.
    Unchecked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AreaCheck {
    pub state: CheckState,
    /// The changed files no declared path area contains (all of them when the
    /// issue declared none and `state` is `unchecked`: nothing is listed then).
    pub outside: Vec<String>,
}

/// Declared areas against the files that were changed. Pure.
pub fn check(declared: &[String], files: &[String]) -> AreaCheck {
    if declared.is_empty() || declared.iter().any(|area| is_named(area)) {
        return AreaCheck {
            state: CheckState::Unchecked,
            outside: Vec::new(),
        };
    }
    let outside: Vec<String> = files
        .iter()
        .filter(|file| !declared.iter().any(|area| contains(area, file)))
        .cloned()
        .collect();
    AreaCheck {
        state: if outside.is_empty() {
            CheckState::Match
        } else {
            CheckState::Mismatch
        },
        outside,
    }
}

/// A message names at most this many folders of a list of paths.
pub const MAX_SHOWN_FOLDERS: usize = 10;

/// Paths as a message says them: folders only (a file stands for the folder it
/// is in), at most [`MAX_SHOWN_FOLDERS`], then one entry with the totals when
/// something was left out. A file is told from a folder by the extension of
/// its name; names (`@store`) stay as they are.
pub fn folder_summary(paths: &[String]) -> Vec<String> {
    const ROOT: &str = "files at the repository root";
    let is_file = |path: &str| {
        let name = path.rsplit('/').next().unwrap_or(path);
        !is_named(path) && name.rfind('.').is_some_and(|dot| dot > 0)
    };
    let folders: BTreeSet<&str> = paths
        .iter()
        .map(|path| match (is_file(path), path.rsplit_once('/')) {
            (false, _) if path == "." => "the whole repository",
            (false, _) => path.as_str(),
            (true, Some((folder, _))) => folder,
            (true, None) => ROOT,
        })
        .collect();
    // A folder inside another one listed says nothing more.
    let outer: Vec<&str> = folders
        .iter()
        .filter(|folder| {
            !folders
                .iter()
                .any(|other| other != *folder && contains(other, folder))
        })
        .copied()
        .collect();
    let mut shown: Vec<String> = outer
        .iter()
        .take(MAX_SHOWN_FOLDERS)
        .map(|folder| folder.to_string())
        .collect();
    let more = outer.len().saturating_sub(MAX_SHOWN_FOLDERS);
    if more > 0 || paths.len() > MAX_SHOWN_FOLDERS {
        let folders = match more {
            0 => String::new(),
            1 => "1 more folder, ".to_string(),
            n => format!("{n} more folders, "),
        };
        shown.push(format!("{folders}{} paths in all", paths.len()));
    }
    shown
}

/// Normalises a list the way a request gives it: duplicates collapse (order of
/// first appearance kept), the count is bounded.
pub fn normalize_all(list: &[String]) -> Result<Vec<String>, StoreError> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for text in list {
        let area = normalize(text).map_err(invalid)?;
        if seen.insert(area.clone()) {
            out.push(area);
        }
    }
    if out.len() > MAX_AREAS {
        return Err(invalid(format!("at most {MAX_AREAS} areas may be listed")));
    }
    Ok(out)
}

fn issue_ids(conn: &Connection, key: &str, number: i64) -> Result<(i64, i64), StoreError> {
    let project = get_project(conn, key)?;
    let id: Option<i64> = conn
        .query_row(
            "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
            params![project.id, number],
            |row| row.get(0),
        )
        .optional()?;
    Ok((project.id, id.ok_or_else(|| not_found("issue"))?))
}

/// The declared areas of an issue, in the order they were given.
pub fn areas_of_issue(conn: &Connection, issue_id: i64) -> Result<Vec<String>, StoreError> {
    let mut stmt =
        conn.prepare("SELECT area FROM issue_area WHERE issue_id = ?1 ORDER BY position, area")?;
    let rows = stmt.query_map([issue_id], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

pub fn list_areas(conn: &Connection, key: &str, number: i64) -> Result<Vec<String>, StoreError> {
    let (_, id) = issue_ids(conn, key, number)?;
    areas_of_issue(conn, id)
}

/// Replaces the areas of an issue. An unchanged list writes nothing.
pub fn set_areas(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    number: i64,
    areas: &[String],
) -> Result<Vec<String>, StoreError> {
    let areas = normalize_all(areas)?;
    let (project_id, issue_id) = issue_ids(tx, key, number)?;
    if areas_of_issue(tx, issue_id)? == areas {
        return Ok(areas);
    }
    check_names_known(tx, project_id, &areas)?;
    tx.execute("DELETE FROM issue_area WHERE issue_id = ?1", [issue_id])?;
    for (position, area) in areas.iter().enumerate() {
        tx.execute(
            "INSERT INTO issue_area (issue_id, area, position) VALUES (?1, ?2, ?3)",
            params![issue_id, area, i64::try_from(position).unwrap_or(i64::MAX)],
        )?;
    }
    emit(
        tx,
        now,
        actor,
        project_id,
        "issue",
        issue_id,
        "issue.areas_changed",
        &json!({ "areas": areas }),
    )?;
    Ok(areas)
}

/// A run that occupies code: active, with the areas of its issue.
struct Claim {
    identifier: String,
    /// Path prefixes, names already expanded through the claim's project.
    areas: Vec<String>,
}

/// The active runs in the repository of `project_id` other than `issue_id`'s.
/// With `before` (a queued run's `queued_at` and id) only runs that go ahead of
/// it count: every running run and the queued runs queued earlier.
fn claims(
    conn: &Connection,
    project_id: i64,
    issue_id: i64,
    before: Option<(i64, i64)>,
) -> Result<Vec<Claim>, StoreError> {
    // A run waiting for its blockers or for a cycle occupies no code: counted,
    // it could hold back its own blocker, or a card of the open cycle.
    let mut stmt = conn.prepare(&format!(
        "SELECT q.issue_id, p.key, i.number, q.status, q.queued_at, q.id, q.project_id
         FROM run q
         JOIN project p ON p.id = q.project_id
         JOIN issue i ON i.id = q.issue_id
         WHERE q.status IN ('queued', 'starting', 'running') AND q.issue_id <> ?1
           AND q.question_id IS NULL AND NOT {} AND NOT {cycle_waits}
           AND p.repo_path IS NOT NULL
           AND p.repo_path = (SELECT repo_path FROM project WHERE id = ?2)
         ORDER BY q.id",
        crate::blocker_hold::WAITS,
        cycle_waits = crate::cycles::waits()
    ))?;
    let rows = stmt
        .query_map(params![issue_id, project_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, RunStatus>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Vec::new();
    for (other_issue, key, number, status, queued_at, run_id, other_project) in rows {
        if status == RunStatus::Queued
            && let Some(mine) = before
            && (queued_at.unwrap_or(i64::MAX), run_id) >= mine
        {
            continue;
        }
        let declared = areas_of_run(conn, run_id, other_issue)?;
        if !declared.is_empty() {
            let areas = resolve(&get_map(conn, other_project)?, &declared).prefixes;
            out.push(Claim {
                identifier: format!("{key}-{number}"),
                areas,
            });
        }
    }
    Ok(out)
}

/// The issues whose runs hold `issue_id` back, empty when nothing does (or the
/// issue declares no area, or its project has no repository). `queued` is the
/// run's `(queued_at, id)` when it is already in the queue.
pub fn hold_for(
    conn: &Connection,
    project_id: i64,
    issue_id: i64,
    queued: Option<(i64, i64)>,
) -> Result<Vec<String>, StoreError> {
    let areas = match queued {
        Some((_, run_id)) => areas_of_run(conn, run_id, issue_id)?,
        None => effective_of_issue(conn, issue_id)?,
    };
    if areas.is_empty() {
        return Ok(Vec::new());
    }
    let mine = resolve(&get_map(conn, project_id)?, &areas).prefixes;
    let mut found: Vec<String> = Vec::new();
    for claim in claims(conn, project_id, issue_id, queued)? {
        if any_overlap(&mine, &claim.areas) && !found.contains(&claim.identifier) {
            found.push(claim.identifier);
        }
    }
    Ok(found)
}

/// Whether the queued run is held now: not overridden and overlapping an
/// active run that goes ahead of it. The reason is the text for people.
pub fn queued_hold(conn: &Connection, run_id: i64) -> Result<Option<String>, StoreError> {
    let row: Option<(i64, i64, i64, bool)> = conn
        .query_row(
            "SELECT project_id, issue_id, COALESCE(queued_at, created), area_override <> 0
             FROM run WHERE id = ?1 AND status = 'queued'",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let Some((project_id, issue_id, queued_at, overridden)) = row else {
        return Ok(None);
    };
    if overridden {
        return Ok(None);
    }
    let holders = hold_for(conn, project_id, issue_id, Some((queued_at, run_id)))?;
    if holders.is_empty() {
        return Ok(None);
    }
    let areas = areas_of_run(conn, run_id, issue_id)?;
    let unknown = resolve(&get_map(conn, project_id)?, &areas).unknown;
    Ok(Some(hold_reason(&holders) + &unknown_warning(&unknown)))
}

/// The hold as an execution gate, guarding the start of a run. For a card
/// (a run about to be created) every active run of another card counts; for a
/// queued run only the runs that go ahead of it count, and an overridden run is
/// never held. A person lifts it with "Run anyway" ([`override_hold`]).
pub struct AreaHold;

/// The name of [`AreaHold`] in decision events.
pub const AREA_HOLD_GATE: &str = "areas";

/// The reason a release records: the name of the act.
const RUN_ANYWAY: &str = "Run anyway";

impl Gate for AreaHold {
    fn name(&self) -> &'static str {
        AREA_HOLD_GATE
    }

    fn guards(&self, operation: Operation) -> bool {
        operation == Operation::StartRun
    }

    /// The other run ends, or the areas change.
    fn rechecked_on(&self) -> &'static [&'static str] {
        &[
            "run.finished",
            "issue.areas_changed",
            "project_context.created",
            "project_context.updated",
        ]
    }

    fn check(
        &self,
        conn: &Connection,
        _: Operation,
        subject: &Subject,
    ) -> Result<Verdict, StoreError> {
        let reason = match *subject {
            Subject::Issue {
                project_id,
                issue_id,
            } => {
                let holders = hold_for(conn, project_id, issue_id, None)?;
                if holders.is_empty() {
                    None
                } else {
                    Some(hold_text(conn, issue_id, &holders)?)
                }
            }
            Subject::Run { run_id, .. } => queued_hold(conn, run_id)?,
            Subject::Firing { .. } | Subject::Move { .. } | Subject::Change { .. } => None,
        };
        Ok(match reason {
            None => Verdict::Allow,
            Some(reason) => Verdict::Block(Block {
                reason,
                owner: Owner::Areas,
                lasting: Lasting::Temporary,
                lift: Lift::Person,
            }),
        })
    }
}

/// A person releases a held run: it is never held again. Only a queued run
/// can be released; releasing one that is not held changes nothing but is not
/// an error (the person's intent is satisfied). Errors: unknown run (not
/// found), a run that is not queued (conflict), an agent (forbidden). A
/// release that changes something records the override on the card and the
/// run's new gate decision, both caused by the release.
pub fn override_hold(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    run_id: i64,
) -> Result<runs::RunDetail, StoreError> {
    let row: Option<(RunStatus, i64, i64, bool, String, i64)> = tx
        .query_row(
            "SELECT r.status, r.project_id, r.issue_id, r.area_override <> 0, p.key, i.number
             FROM run r JOIN project p ON p.id = r.project_id JOIN issue i ON i.id = r.issue_id
             WHERE r.id = ?1",
            [run_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    let Some((status, project_id, _, already, key, number)) = row else {
        return Err(not_found("run"));
    };
    if status != RunStatus::Queued {
        return Err(conflict("only a queued run can be released from a hold"));
    }
    if !gates::may_lift(tx, actor, &Lift::Person)? {
        return Err(Rejection::Forbidden("agents cannot release a held run".into()).into());
    }
    if !already {
        // "Run anyway" lifts every hold a person may lift; each gets its own
        // override record.
        let blocking: Vec<&str> = runs::start_gates(tx, run_id)?
            .blocks
            .iter()
            .map(|b| b.gate)
            .collect();
        if blocking == [crate::cycles::CYCLE_HOLD_GATE] {
            return Err(conflict(
                "the run waits for the open cycle or its rules; \"Run anyway\" does not lift that",
            ));
        }
        let mut lifted = Vec::new();
        if blocking.contains(&crate::blocker_hold::BLOCKER_HOLD_GATE) {
            lifted.push(crate::blocker_hold::BLOCKER_HOLD_GATE);
        }
        if lifted.is_empty() || blocking.contains(&AREA_HOLD_GATE) {
            lifted.push(AREA_HOLD_GATE);
        }
        tx.execute("UPDATE run SET area_override = 1 WHERE id = ?1", [run_id])?;
        emit_as(
            tx,
            now,
            Some(actor.user_id),
            Some(project_id),
            "run",
            run_id,
            "run.hold_overridden",
            &json!({ "issue": format!("{key}-{number}") }),
        )?;
        let released = crate::events::latest_event_id(tx)?;
        let subject = Subject::Run { project_id, run_id };
        for gate in lifted {
            gates::record_override(
                tx,
                now,
                actor,
                &gates::Override {
                    operation: Operation::StartRun,
                    subject,
                    gate,
                    lift: Lift::Person,
                    reason: RUN_ANYWAY,
                    cause: Some(released),
                },
            )?;
        }
        let decision = gates::evaluate(tx, Operation::StartRun, subject)?;
        gates::record(tx, now, Some(actor.user_id), &decision, Some(released))?;
    }
    runs::get_run(tx, run_id)
}

/// The files the newest finished run with changes of an issue changed, against
/// the issue's areas now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IssueAreaCheck {
    /// The task's own areas, the list a person edits.
    pub areas: Vec<String>,
    /// What the task's context adds.
    pub context_paths: Vec<String>,
    /// Both together: what is compared, held on and named below.
    pub effective: Vec<String>,
    /// The run whose files were compared; `None` when no run has recorded any.
    pub run_id: Option<i64>,
    /// That run's branch and the branch it started from, for the merge hint.
    pub branch: Option<String>,
    pub base_ref: Option<String>,
    pub changed_files: Vec<String>,
    /// The recorded list was cut at [`MAX_CHANGED_PATHS`].
    pub changed_files_cut: bool,
    pub state: CheckState,
    pub outside: Vec<String>,
    /// The names among `areas` that the project's map knows, with their prefixes.
    pub names: Vec<NamedArea>,
    /// The names among `areas` that the map does not know: they count as
    /// touching everything and make the comparison `unchecked`.
    pub unknown: Vec<String>,
}

/// What [`runs::finish_run`] stores for a run's changed files.
pub fn encode_paths(files: &[String]) -> Option<String> {
    serde_json::to_string(&files[..files.len().min(MAX_CHANGED_PATHS)]).ok()
}

pub fn check_issue(
    conn: &Connection,
    key: &str,
    number: i64,
) -> Result<IssueAreaCheck, StoreError> {
    let (_, issue_id) = issue_ids(conn, key, number)?;
    let areas = areas_of_issue(conn, issue_id)?;
    let context_paths = context_paths_of_issue(conn, issue_id)?;
    let effective = effective_of_issue(conn, issue_id)?;
    let resolved = resolved_of_issue(conn, issue_id)?;
    type Latest = (i64, String, bool, Option<String>, Option<String>);
    let latest: Option<Latest> = conn
        .query_row(
            "SELECT id, changed_paths, changed_paths_cut <> 0, branch, base_ref FROM run
             WHERE issue_id = ?1 AND changed_paths IS NOT NULL AND status NOT IN
                   ('queued', 'starting', 'running')
             ORDER BY id DESC LIMIT 1",
            [issue_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((run_id, raw, cut, branch, base_ref)) = latest else {
        return Ok(IssueAreaCheck {
            areas,
            context_paths,
            effective,
            run_id: None,
            branch: None,
            base_ref: None,
            changed_files: Vec::new(),
            changed_files_cut: false,
            state: CheckState::Unchecked,
            outside: Vec::new(),
            names: resolved.names,
            unknown: resolved.unknown,
        });
    };
    let files: Vec<String> = serde_json::from_str(&raw).unwrap_or_default();
    // An unknown name stands for "everything", which would make any change match.
    let found = if resolved.unknown.is_empty() {
        check(&resolved.prefixes, &files)
    } else {
        check(&[], &files)
    };
    Ok(IssueAreaCheck {
        areas,
        context_paths,
        effective,
        run_id: Some(run_id),
        branch,
        base_ref,
        changed_files: files,
        changed_files_cut: cut,
        state: found.state,
        outside: found.outside,
        names: resolved.names,
        unknown: resolved.unknown,
    })
}

// ---- what the coordinator is told ----

/// One open task in the plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PlanTask {
    pub key: String,
    pub title: String,
    pub areas: Vec<String>,
    /// For a task that must wait: why. Empty otherwise.
    pub reason: String,
}

/// Which open tasks of a project could run side by side now.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ParallelPlan {
    /// Tasks that overlap nothing active or queued and nothing earlier in this
    /// list: start them together.
    pub can_run: Vec<PlanTask>,
    /// Tasks that overlap an active or queued run or an earlier task of
    /// `can_run`; `reason` names it.
    pub must_wait: Vec<PlanTask>,
    /// Tasks that declare no area: Aurora cannot tell what they touch.
    pub undeclared: Vec<PlanTask>,
}

/// The open tasks (not archived, in an unstarted or started column, no active
/// run of their own, no open blocker) of a project, sorted into those that
/// could start now together and those that must wait. Tasks are taken in board
/// order, so an earlier task wins an overlap.
pub fn parallel_plan(conn: &Connection, project_key: &str) -> Result<ParallelPlan, StoreError> {
    let project = get_project(conn, project_key)?;
    let blockers = crate::links::open_blockers(conn, project_key)?;
    let mut stmt = conn.prepare(
        "SELECT i.id, i.number, i.title,
                EXISTS (SELECT 1 FROM run r WHERE r.issue_id = i.id
                        AND r.status IN ('queued', 'starting', 'running')
                        AND r.question_id IS NULL)
         FROM issue i JOIN \"column\" c ON c.id = i.column_id
         WHERE i.project_id = ?1 AND i.archived = 0 AND c.state_type IN ('unstarted', 'started')
         ORDER BY c.position, i.position, i.id",
    )?;
    let tasks = stmt
        .query_map([project.id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    // Any issue id works to ask for "everything active in this repository".
    let busy = claims(conn, project.id, -1, None)?;
    let mut plan = ParallelPlan::default();
    let map = get_map(conn, project.id)?;
    // The expanded areas of the tasks in `can_run`, by key.
    let mut chosen: Vec<(String, Vec<String>)> = Vec::new();
    for (id, number, title, has_run) in tasks {
        if has_run {
            continue;
        }
        let key = format!("{}-{number}", project.key);
        let areas = effective_of_issue(conn, id)?;
        let mut task = PlanTask {
            key,
            title,
            areas: areas.clone(),
            reason: String::new(),
        };
        if let Some(open) = blockers.get(&id) {
            let names: Vec<&str> = open.iter().map(|b| b.identifier.as_str()).collect();
            task.reason = format!("blocked by {}", names.join(", "));
            plan.must_wait.push(task);
            continue;
        }
        if areas.is_empty() {
            plan.undeclared.push(task);
            continue;
        }
        let resolved = resolve(&map, &areas);
        let mut holders: Vec<String> = Vec::new();
        for claim in &busy {
            if any_overlap(&resolved.prefixes, &claim.areas) && !holders.contains(&claim.identifier)
            {
                holders.push(claim.identifier.clone());
            }
        }
        for (earlier, prefixes) in &chosen {
            if any_overlap(&resolved.prefixes, prefixes) && !holders.contains(earlier) {
                holders.push(earlier.clone());
            }
        }
        if holders.is_empty() {
            chosen.push((task.key.clone(), resolved.prefixes));
            plan.can_run.push(task);
        } else {
            task.reason = hold_reason(&holders);
            task.reason.push_str(&unknown_warning(&resolved.unknown));
            plan.must_wait.push(task);
        }
    }
    for list in [&mut plan.can_run, &mut plan.must_wait, &mut plan.undeclared] {
        list.truncate(MAX_PLAN_ITEMS);
    }
    Ok(plan)
}
