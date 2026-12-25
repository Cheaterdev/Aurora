//! Validation runs: one test definition executed against one change revision.
//! This module stores them; the server executes them.
//!
//! A run goes `queued` -> `running` -> `passed`, `failed` or `inconclusive`,
//! and never back. `passed` and `failed` are only what an exit code said;
//! everything else that ends a run (a time limit, a command or revision that is
//! not there, a server that stopped) is `inconclusive`. A run is finished once:
//! a second end is ignored.
//!
//! Starting a run makes the server execute a command on the revision's code, so
//! only the owner may do it, directly or through the policy the owner wrote
//! ([`crate::validation_triggers`]). A project's runs execute one at a time.
//!
//! Events (entity `validation_run`): `validation_run.queued`
//! `{definition, revision_id}`, `validation_run.started` `{}` and
//! `validation_run.finished` `{state}`. They never carry the command or output.

use std::collections::BTreeMap;

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::auth::Principal;
use crate::projects::{Rejection, emit, emit_as, get_project, invalid, not_found};
use crate::test_definitions::{self, TestDefinition};
use crate::validation_policy::Trigger;

/// The most output of one run that is kept: its last bytes.
pub const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// The most runs of a project that wait at once.
pub const MAX_QUEUED: i64 = 200;
/// The most runs one listing answers.
pub const MAX_LISTED: i64 = 100;

const ENTITY: &str = "validation_run";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Queued,
    Running,
    Passed,
    Failed,
    Inconclusive,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Queued => "queued",
            State::Running => "running",
            State::Passed => "passed",
            State::Failed => "failed",
            State::Inconclusive => "inconclusive",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ValidationRun {
    pub id: i64,
    /// The definition as it was when the run was queued.
    pub definition: TestDefinition,
    pub revision_id: i64,
    /// The provider's revision id that was tested.
    pub revision: String,
    /// The task whose change holds the revision.
    pub number: i64,
    /// The policy trigger that queued it; absent for a run started by hand.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<Trigger>,
    /// The tasks an initiative's completion run covers, by number. Their work
    /// is in the tested revision; none of them was proven by itself.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub covered: Vec<i64>,
    pub state: State,
    pub created: i64,
    pub started: Option<i64>,
    pub finished: Option<i64>,
    pub duration_ms: Option<i64>,
    pub exit_code: Option<i64>,
    /// Why a run is inconclusive.
    pub note: Option<String>,
    /// Only in the answer for one run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    pub output_cut: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewValidationRun {
    pub definition_id: i64,
    /// The id of a revision of a task's change.
    pub revision_id: i64,
}

/// What executing a claimed run needs.
#[derive(Debug, Clone)]
pub struct Job {
    pub id: i64,
    /// `None` when the project's repository was unset since the run was queued.
    pub repo_path: Option<String>,
    pub revision: String,
    pub definition: TestDefinition,
}

/// How a run ended.
#[derive(Debug, Clone)]
pub struct Finish {
    pub state: State,
    pub exit_code: Option<i64>,
    pub duration_ms: Option<i64>,
    pub note: Option<String>,
    pub output: String,
    pub output_cut: bool,
}

impl Finish {
    /// A run that gave no verdict.
    pub fn inconclusive(why: impl Into<String>) -> Finish {
        Finish {
            state: State::Inconclusive,
            exit_code: None,
            duration_ms: None,
            note: Some(why.into()),
            output: String::new(),
            output_cut: false,
        }
    }
}

/// A process a run left recorded: its id and creation time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stray {
    pub pid: u32,
    pub started_at: i64,
}

const SELECT: &str = "SELECT r.id, r.definition, r.revision_id,
        COALESCE(r.tested, v.revision), i.number, r.state,
        r.created, r.started, r.finished, r.duration_ms, r.exit_code, r.note, r.output_cut,
        r.output, r.trigger_kind,
        (SELECT json_group_array(t.number) FROM
            (SELECT ci.number FROM validation_run_covers vc JOIN issue ci ON ci.id = vc.issue_id
             WHERE vc.run_id = r.id ORDER BY ci.number) t)
    FROM validation_run r
    JOIN change_revision v ON v.id = r.revision_id
    JOIN change c ON c.id = v.change_id
    JOIN issue i ON i.id = c.issue_id";

fn json_column<T: serde::de::DeserializeOwned>(row: &Row<'_>, at: usize) -> rusqlite::Result<T> {
    serde_json::from_str(&row.get::<_, String>(at)?)
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(at, Type::Text, Box::new(err)))
}

fn run_row(row: &Row<'_>, with_output: bool) -> rusqlite::Result<ValidationRun> {
    let state: String = row.get(5)?;
    Ok(ValidationRun {
        id: row.get(0)?,
        definition: json_column(row, 1)?,
        revision_id: row.get(2)?,
        revision: row.get(3)?,
        number: row.get(4)?,
        trigger: row
            .get::<_, Option<String>>(14)?
            .map(|text| serde_json::from_value(json!(text)))
            .transpose()
            .map_err(|err| {
                rusqlite::Error::FromSqlConversionFailure(14, Type::Text, Box::new(err))
            })?,
        covered: json_column(row, 15)?,
        state: serde_json::from_value(json!(state)).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(5, Type::Text, Box::new(err))
        })?,
        created: row.get(6)?,
        started: row.get(7)?,
        finished: row.get(8)?,
        duration_ms: row.get(9)?,
        exit_code: row.get(10)?,
        note: row.get(11)?,
        output_cut: row.get(12)?,
        output: if with_output { row.get(13)? } else { None },
    })
}

fn find(conn: &Connection, project_id: i64, id: i64) -> Result<ValidationRun, StoreError> {
    conn.query_row(
        &format!("{SELECT} WHERE r.project_id = ?1 AND r.id = ?2"),
        params![project_id, id],
        |row| run_row(row, true),
    )
    .optional()?
    .ok_or_else(|| not_found("validation run"))
}

pub fn get(conn: &Connection, project_key: &str, id: i64) -> Result<ValidationRun, StoreError> {
    let project = get_project(conn, project_key)?;
    find(conn, project.id, id)
}

/// The newest runs of a project, without their output; of one task when
/// `number` is given.
pub fn list(
    conn: &Connection,
    project_key: &str,
    number: Option<i64>,
) -> Result<Vec<ValidationRun>, StoreError> {
    let project = get_project(conn, project_key)?;
    let mut stmt = conn.prepare(&format!(
        "{SELECT} WHERE r.project_id = ?1 AND (?2 IS NULL OR i.number = ?2
             OR EXISTS (SELECT 1 FROM validation_run_covers vc JOIN issue ci ON ci.id = vc.issue_id
                        WHERE vc.run_id = r.id AND ci.number = ?2))
         ORDER BY r.id DESC LIMIT ?3"
    ))?;
    let rows = stmt.query_map(params![project.id, number, MAX_LISTED], |row| {
        run_row(row, false)
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// How many results of one definition [`overview`] keeps.
pub const RECENT_RUNS: i64 = 10;

/// One run of a definition, as its history shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recent {
    pub state: State,
    pub created: i64,
    pub started: Option<i64>,
    pub finished: Option<i64>,
}

/// What a page says about a project's runs as a whole.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overview {
    /// The newest runs by definition id, newest first.
    pub recent: BTreeMap<i64, Vec<Recent>>,
    /// Runs queued since the time asked for, by how they stand.
    pub passed: i64,
    pub failed: i64,
    pub inconclusive: i64,
    pub unfinished: i64,
    /// The middle duration of those that passed or failed.
    pub typical_ms: Option<i64>,
    /// The longest of those, with its definition's name.
    pub longest: Option<(String, i64)>,
}

fn state_column(row: &Row<'_>, at: usize) -> rusqlite::Result<State> {
    serde_json::from_value(json!(row.get::<_, String>(at)?))
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(at, Type::Text, Box::new(err)))
}

pub fn overview(conn: &Connection, project_key: &str, since: i64) -> Result<Overview, StoreError> {
    let project = get_project(conn, project_key)?;
    let mut found = Overview::default();
    let mut stmt = conn.prepare(
        "SELECT definition_id, state, created, started, finished FROM
            (SELECT id, definition_id, state, created, started, finished,
                    ROW_NUMBER() OVER (PARTITION BY definition_id ORDER BY id DESC) AS place
             FROM validation_run WHERE project_id = ?1)
         WHERE place <= ?2 ORDER BY id DESC",
    )?;
    let rows = stmt.query_map(params![project.id, RECENT_RUNS], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            Recent {
                state: state_column(row, 1)?,
                created: row.get(2)?,
                started: row.get(3)?,
                finished: row.get(4)?,
            },
        ))
    })?;
    for row in rows {
        let (definition, recent) = row?;
        found.recent.entry(definition).or_default().push(recent);
    }
    let mut stmt = conn.prepare(
        "SELECT state, duration_ms, definition ->> '$.name' FROM validation_run
         WHERE project_id = ?1 AND created >= ?2",
    )?;
    let rows = stmt.query_map(params![project.id, since], |row| {
        Ok((
            state_column(row, 0)?,
            row.get::<_, Option<i64>>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut durations = Vec::new();
    for row in rows {
        let (state, duration, name) = row?;
        match state {
            State::Passed => found.passed += 1,
            State::Failed => found.failed += 1,
            State::Inconclusive => found.inconclusive += 1,
            State::Queued | State::Running => found.unfinished += 1,
        }
        if let (State::Passed | State::Failed, Some(ms)) = (state, duration) {
            durations.push(ms);
            if found.longest.as_ref().is_none_or(|(_, most)| ms > *most) {
                found.longest = Some((name, ms));
            }
        }
    }
    durations.sort_unstable();
    found.typical_ms = durations.get(durations.len() / 2).copied();
    Ok(found)
}

/// The titles of the tasks the given runs are about, by number.
pub fn task_titles(
    conn: &Connection,
    project_key: &str,
    runs: &[ValidationRun],
) -> Result<BTreeMap<i64, String>, StoreError> {
    let project = get_project(conn, project_key)?;
    let mut stmt = conn.prepare("SELECT title FROM issue WHERE project_id = ?1 AND number = ?2")?;
    let mut titles = BTreeMap::new();
    for run in runs {
        if titles.contains_key(&run.number) {
            continue;
        }
        let title: Option<String> = stmt
            .query_row(params![project.id, run.number], |row| row.get(0))
            .optional()?;
        titles.insert(run.number, title.unwrap_or_default());
    }
    Ok(titles)
}

/// Queues a run of a definition against a revision of one of the project's
/// changes.
pub fn create(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    new: NewValidationRun,
) -> Result<ValidationRun, StoreError> {
    if !actor.is_owner() {
        return Err(
            Rejection::Forbidden("only the owner can start a validation run".into()).into(),
        );
    }
    let project = get_project(tx, project_key)?;
    let definition = test_definitions::get(tx, project_key, new.definition_id)?;
    let held: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM change_revision v JOIN change c ON c.id = v.change_id
                        WHERE v.id = ?1 AND c.project_id = ?2)",
        params![new.revision_id, project.id],
        |row| row.get(0),
    )?;
    if !held {
        return Err(not_found("revision"));
    }
    if project.repo_path.is_none() {
        return Err(invalid(
            "the project has no repository to take the revision from",
        ));
    }
    if full(tx, project.id)? {
        return Err(queue_full());
    }
    let queued = Queued {
        project_id: project.id,
        definition: &definition,
        revision_id: new.revision_id,
        trigger: None,
        tested: None,
    };
    let id = insert(tx, now, actor, &queued)?;
    find(tx, project.id, id)
}

pub(crate) fn full(conn: &Connection, project_id: i64) -> Result<bool, StoreError> {
    let waiting: i64 = conn.query_row(
        "SELECT COUNT(*) FROM validation_run WHERE project_id = ?1 AND state = 'queued'",
        [project_id],
        |row| row.get(0),
    )?;
    Ok(waiting >= MAX_QUEUED)
}

pub(crate) fn queue_full() -> StoreError {
    invalid(format!("{MAX_QUEUED} validation runs are waiting already"))
}

/// A run about to be queued, already checked.
pub(crate) struct Queued<'a> {
    pub project_id: i64,
    pub definition: &'a TestDefinition,
    pub revision_id: i64,
    pub trigger: Option<Trigger>,
    pub tested: Option<&'a str>,
}

/// The run a trigger queued before for the same work.
pub(crate) fn queued_before(
    conn: &Connection,
    run: &Queued<'_>,
) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT id FROM validation_run
             WHERE definition_id = ?1 AND revision_id = ?2 AND trigger_kind = ?3
               AND COALESCE(tested, '') = COALESCE(?4, '')",
            params![
                run.definition.id,
                run.revision_id,
                run.trigger.map(Trigger::as_str),
                run.tested
            ],
            |row| row.get(0),
        )
        .optional()?)
}

pub(crate) fn insert(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    run: &Queued<'_>,
) -> Result<i64, StoreError> {
    tx.execute(
        "INSERT INTO validation_run
             (project_id, definition_id, definition, revision_id, state, requested_by, created,
              trigger_kind, tested)
         VALUES (?1, ?2, ?3, ?4, 'queued', ?5, ?6, ?7, ?8)",
        params![
            run.project_id,
            run.definition.id,
            serde_json::to_string(run.definition)?,
            run.revision_id,
            actor.user_id,
            now,
            run.trigger.map(Trigger::as_str),
            run.tested,
        ],
    )?;
    let id = tx.last_insert_rowid();
    emit(
        tx,
        now,
        actor,
        run.project_id,
        ENTITY,
        id,
        "validation_run.queued",
        &json!({ "definition": run.definition.name, "revision_id": run.revision_id }),
    )?;
    Ok(id)
}

pub(crate) fn by_id(
    conn: &Connection,
    project_id: i64,
    id: i64,
) -> Result<ValidationRun, StoreError> {
    find(conn, project_id, id)
}

/// Whether [`claim_next`] would find a run.
pub fn claimable(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM validation_run r WHERE r.state = 'queued'
             AND NOT EXISTS (SELECT 1 FROM validation_run x
                             WHERE x.state = 'running' AND x.project_id = r.project_id))",
        [],
        |row| row.get(0),
    )?)
}

/// Marks the oldest queued run of a project with nothing running `running` and
/// says what to execute.
pub fn claim_next(tx: &Transaction<'_>, now: i64) -> Result<Option<Job>, StoreError> {
    let found = tx
        .query_row(
            "SELECT r.id, r.project_id, p.repo_path, COALESCE(r.tested, v.revision), r.definition
             FROM validation_run r
             JOIN project p ON p.id = r.project_id
             JOIN change_revision v ON v.id = r.revision_id
             WHERE r.state = 'queued'
               AND NOT EXISTS (SELECT 1 FROM validation_run x
                               WHERE x.state = 'running' AND x.project_id = r.project_id)
             ORDER BY r.id LIMIT 1",
            [],
            |row| {
                let job = Job {
                    id: row.get(0)?,
                    repo_path: row.get(2)?,
                    revision: row.get(3)?,
                    definition: json_column(row, 4)?,
                };
                Ok((row.get::<_, i64>(1)?, job))
            },
        )
        .optional()?;
    let Some((project_id, job)) = found else {
        return Ok(None);
    };
    tx.execute(
        "UPDATE validation_run SET state = 'running', started = ?1 WHERE id = ?2",
        params![now, job.id],
    )?;
    emit_as(
        tx,
        now,
        None,
        Some(project_id),
        ENTITY,
        job.id,
        "validation_run.started",
        &json!({}),
    )?;
    Ok(Some(job))
}

pub fn set_process(tx: &Transaction<'_>, id: i64, process: Stray) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE validation_run SET pid = ?1, pid_started_at = ?2
         WHERE id = ?3 AND state = 'running'",
        params![process.pid, process.started_at, id],
    )?;
    Ok(())
}

/// Records how a running run ended. `false` when it is not running (any more).
pub fn finish(tx: &Transaction<'_>, now: i64, id: i64, end: &Finish) -> Result<bool, StoreError> {
    if matches!(end.state, State::Queued | State::Running) {
        return Err(invalid("a run ends passed, failed or inconclusive"));
    }
    let project_id: Option<i64> = tx
        .query_row(
            "SELECT project_id FROM validation_run WHERE id = ?1 AND state = 'running'",
            [id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(project_id) = project_id else {
        return Ok(false);
    };
    tx.execute(
        "UPDATE validation_run SET state = ?1, finished = ?2, exit_code = ?3, duration_ms = ?4,
             note = ?5, output = ?6, output_cut = ?7, pid = NULL, pid_started_at = NULL
         WHERE id = ?8",
        params![
            end.state.as_str(),
            now,
            end.exit_code,
            end.duration_ms,
            end.note,
            end.output,
            end.output_cut,
            id,
        ],
    )?;
    emit_as(
        tx,
        now,
        None,
        Some(project_id),
        ENTITY,
        id,
        "validation_run.finished",
        &json!({ "state": end.state }),
    )?;
    Ok(true)
}

/// For start-up, before anything is claimed: whatever is still `running` was
/// left by a server that is gone, so it becomes `inconclusive`. Answers the
/// processes those runs had recorded. Queued runs stay queued.
pub fn reconcile(tx: &Transaction<'_>, now: i64) -> Result<Vec<Stray>, StoreError> {
    let left: Vec<(i64, Option<u32>, Option<i64>)> = {
        let mut stmt = tx.prepare(
            "SELECT id, pid, pid_started_at FROM validation_run WHERE state = 'running'",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    let mut strays = Vec::new();
    for (id, pid, started_at) in left {
        if let (Some(pid), Some(started_at)) = (pid, started_at) {
            strays.push(Stray { pid, started_at });
        }
        let why = "the server stopped while the run was running";
        finish(tx, now, id, &Finish::inconclusive(why))?;
    }
    Ok(strays)
}

/// The repository a run's working copy was made from, for removing a copy that
/// was left behind.
pub fn repository_of(conn: &Connection, id: i64) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT p.repo_path FROM validation_run r JOIN project p ON p.id = r.project_id
             WHERE r.id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}
