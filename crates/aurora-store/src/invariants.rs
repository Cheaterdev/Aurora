//! The invariant checker: read-only checks that a database, live or offline,
//! is internally consistent. [`check`] runs every entry of [`INVARIANTS`] on
//! one connection inside one read snapshot; [`check_file`] opens a file for
//! that without migrating or writing anything. `aurora check` is a thin
//! wrapper, and the crash tests run it after every kill.
//!
//! # Adding a check
//!
//! Append an [`Invariant`] to [`INVARIANTS`]: a stable name, one line saying
//! what it proves, and a function that returns the violations it found (an
//! empty list passes). The name is part of the command's output, so never
//! rename one. Every check needs a test in `tests_invariants.rs` that corrupts
//! a copy of a database and proves the check notices.
//!
//! `runs.no_orphans` covers runs, the queue and start-up reconciliation.
//!
//! # What a clean report does not prove
//!
//! It is about structure and agreement, not about meaning. Not covered: the
//! text of descriptions and comments (the events do not carry them), the order
//! of columns and of issues within a column, timestamps, users, API keys and
//! sessions, and the contents of the backups folder. See `replay.rs` for the
//! exact model that events and tables are compared on.

use std::path::Path;

use rusqlite::{Connection, OpenFlags};
use serde::Serialize;

use crate::events::{self, EventFilter};
use crate::integrity::{self, IntegrityCheck};
use crate::{StoreError, migrations, replay, search};

const MAX_LINES: usize = 10;
const PAGE: i64 = 500;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckResult {
    pub name: &'static str,
    pub ok: bool,
    /// A short summary when `ok`; the violations, a few lines, when not.
    pub details: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Report {
    /// The schema version recorded in the database, 0 when there is none.
    pub schema_version: i64,
    pub checks: Vec<CheckResult>,
}

impl Report {
    pub fn ok(&self) -> bool {
        self.checks.iter().all(|check| check.ok)
    }

    pub fn failed(&self) -> Vec<&CheckResult> {
        self.checks.iter().filter(|check| !check.ok).collect()
    }

    pub fn get(&self, name: &str) -> Option<&CheckResult> {
        self.checks.iter().find(|check| check.name == name)
    }
}

/// What one check found.
pub struct Finding {
    pub summary: String,
    pub violations: Vec<String>,
}

impl Finding {
    fn of(summary: impl Into<String>, violations: Vec<String>) -> Result<Finding, StoreError> {
        Ok(Finding {
            summary: summary.into(),
            violations,
        })
    }
}

pub struct Invariant {
    /// Stable; shown by `aurora check` and relied on by tests.
    pub name: &'static str,
    /// One line: what a pass proves.
    pub proves: &'static str,
    /// Needs the tables of the current schema; not run against an older one.
    pub needs_current_schema: bool,
    pub run: fn(&Connection) -> Result<Finding, StoreError>,
}

/// Every check, in the order they are reported. New checks are added here.
pub const INVARIANTS: &[Invariant] = &[
    Invariant {
        name: "sqlite.integrity_check",
        proves: "SQLite's own full integrity check passes: pages, indexes and rows are well formed",
        needs_current_schema: false,
        run: sqlite_integrity,
    },
    Invariant {
        name: "sqlite.foreign_key_check",
        proves: "no row refers to a row that does not exist",
        needs_current_schema: false,
        run: sqlite_foreign_keys,
    },
    Invariant {
        name: "schema.version",
        proves: "the recorded migrations are 1..n without holes and n is the schema this build expects",
        needs_current_schema: false,
        run: schema_version,
    },
    Invariant {
        name: "events.ids",
        proves: "event ids have no gaps except the events retention recorded as pruned, and the AUTOINCREMENT counter is not behind them, so no event was lost or an id reused",
        needs_current_schema: true,
        run: event_ids,
    },
    Invariant {
        name: "events.immutable_triggers",
        proves: "the triggers that make the event log append-only are still installed",
        needs_current_schema: true,
        run: event_triggers,
    },
    Invariant {
        name: "events.state_agreement",
        proves: "replaying the event log reproduces the tables: no change without its event, no event without its change",
        needs_current_schema: true,
        run: state_agreement,
    },
    Invariant {
        name: "projects.issue_numbering",
        proves: "each project's next issue number is above every issue number, and numbers are unique",
        needs_current_schema: true,
        run: issue_numbering,
    },
    Invariant {
        name: "documents.revision_chain",
        proves: "each document's revisions are numbered 1..current and the newest one is the document's text",
        needs_current_schema: true,
        run: revision_chain,
    },
    Invariant {
        name: "references.same_project",
        proves: "parents, types, columns, initiatives, links and document links never cross projects",
        needs_current_schema: true,
        run: same_project,
    },
    Invariant {
        name: "comments.threads",
        proves: "every reply hangs off a top-level comment of the same issue",
        needs_current_schema: true,
        run: comment_threads,
    },
    Invariant {
        name: "consumers.cursors",
        proves: "no consumer cursor is beyond the newest event",
        needs_current_schema: true,
        run: consumer_cursors,
    },
    Invariant {
        name: "request_log.rows",
        proves: "every remembered request id belongs to an existing user and a successful response or a recorded refusal",
        needs_current_schema: true,
        run: request_log_rows,
    },
    Invariant {
        name: "search.index",
        proves: "the full-text index holds exactly the issues, comments and documents that should be in it",
        needs_current_schema: true,
        run: search_index,
    },
    Invariant {
        name: "prompt_templates.valid",
        proves: "every stored prompt template parses and uses only known variables, and its issue type belongs to its project",
        needs_current_schema: true,
        run: prompt_templates_valid,
    },
    Invariant {
        name: "runs.no_orphans",
        proves: "every active run has a live key and a pid once running, every finished run has no live key; with a boot id, every active run belongs to it",
        needs_current_schema: true,
        run: runs_no_orphans,
    },
    Invariant {
        name: "runs.worktrees",
        proves: "a finished run's working copy is settled (kept or removed), a kept or removed one names its folder and branch, and one with changes was never recorded as removed; folders that are missing (or still there after removal) are only noted, because people may delete them",
        needs_current_schema: true,
        run: runs_worktrees,
    },
    Invariant {
        name: "runs.transcripts",
        proves: "a run's recorded transcript size and truncation flag make sense (nothing recorded while it is active, truncation only with a size), and a recorded size equals the size of the transcript file; a missing file is only noted, because backups and people may move the data folder",
        needs_current_schema: true,
        run: runs_transcripts,
    },
    Invariant {
        name: "runs.queue",
        proves: "a queued run has a queue time, no start or finish time, no process, no key, no working copy and no transcript; every run has a run.created event; a queued run is not both queued and started in the log (more than one active run per issue is made impossible by a unique index)",
        needs_current_schema: true,
        run: runs_queue,
    },
    Invariant {
        name: "runs.outcomes",
        proves: "a finished run has an outcome that agrees with its status, its limit hit and its budget stop; a queued or active run has none; a notification belongs to a run whose outcome calls for it",
        needs_current_schema: true,
        run: runs_outcomes,
    },
    Invariant {
        name: "runs.reconciled",
        proves: "a run that start-up reconciliation interrupted (\"server restarted\") and whose process identity was recorded says what became of the process; only an interrupted run has such a note; an active run has no leftover-process note",
        needs_current_schema: true,
        run: runs_reconciled,
    },
    Invariant {
        name: "runs.remote",
        proves: "a run a remote worker claimed has its lease id and lease end, and a run no worker holds has neither; a queued run has no worker; a cancel request belongs to a claimed run and names who asked only with a time; the server's own stop reason comes with a stop request nobody else made; streamed output belongs to a claimed run and its offsets are not negative; an active run is never held by a revoked worker",
        needs_current_schema: true,
        run: runs_remote,
    },
];

/// Runs every invariant on `conn`, which is not changed. The checks see one
/// snapshot, so the report is consistent even while a server is writing.
pub fn check(conn: &Connection) -> Report {
    let snapshot = conn.execute_batch("SAVEPOINT aurora_check").is_ok();
    let schema = recorded_schema(conn);
    let current = schema == Ok(migrations::latest_version());
    let checks = INVARIANTS
        .iter()
        .map(|invariant| {
            if invariant.needs_current_schema && !current {
                return CheckResult {
                    name: invariant.name,
                    ok: false,
                    details: format!(
                        "not run: the database schema is {}, this build expects {}",
                        schema
                            .as_ref()
                            .map_or_else(|why| why.clone(), |v| v.to_string()),
                        migrations::latest_version()
                    ),
                };
            }
            match (invariant.run)(conn) {
                Ok(finding) if finding.violations.is_empty() => CheckResult {
                    name: invariant.name,
                    ok: true,
                    details: finding.summary,
                },
                Ok(finding) => CheckResult {
                    name: invariant.name,
                    ok: false,
                    details: cap(&finding.violations),
                },
                Err(err) => CheckResult {
                    name: invariant.name,
                    ok: false,
                    details: format!("the check could not run: {err}"),
                },
            }
        })
        .collect();
    if snapshot {
        let _ = conn.execute_batch("RELEASE aurora_check");
    }
    Report {
        schema_version: schema.unwrap_or(0),
        checks,
    }
}

/// Opens `path` read-only (no migration, no marker, no write) and runs
/// [`check`]. Works on an offline file, on a copy, and on the database of a
/// running server (a WAL database can be read while it is written). An error
/// means the file could not be opened or is not an SQLite database at all.
pub fn check_file(path: &Path) -> Result<Report, StoreError> {
    if !path.is_file() {
        return Err(StoreError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
            Some(format!("{} is not a file", path.display())),
        )));
    }
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    conn.query_row("SELECT COUNT(*) FROM sqlite_master", [], |r| {
        r.get::<_, i64>(0)
    })?;
    Ok(check(&conn))
}

fn cap(lines: &[String]) -> String {
    let mut text = lines
        .iter()
        .take(MAX_LINES)
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    if lines.len() > MAX_LINES {
        text.push_str(&format!("\n... and {} more", lines.len() - MAX_LINES));
    }
    text
}

/// The recorded schema version, or why it could not be read.
fn recorded_schema(conn: &Connection) -> Result<i64, String> {
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_version')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    if !has_table {
        return Ok(0);
    }
    conn.query_row(
        "SELECT COALESCE(MAX(version), 0) FROM schema_version",
        [],
        |row| row.get(0),
    )
    .map_err(|e| e.to_string())
}

fn lines(
    conn: &Connection,
    sql: &str,
    describe: fn(&rusqlite::Row<'_>) -> rusqlite::Result<String>,
) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([], describe)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn count(conn: &Connection, sql: &str) -> Result<i64, StoreError> {
    Ok(conn.query_row(sql, [], |row| row.get(0))?)
}

// ---- SQLite ----

fn sqlite_integrity(conn: &Connection) -> Result<Finding, StoreError> {
    let violations = match integrity::run(conn, IntegrityCheck::Full) {
        Ok(()) => Vec::new(),
        Err(details) => details.lines().map(String::from).collect(),
    };
    Finding::of("integrity_check: ok", violations)
}

fn sqlite_foreign_keys(conn: &Connection) -> Result<Finding, StoreError> {
    let violations = lines(conn, "PRAGMA foreign_key_check", |r| {
        Ok(format!(
            "{} row {} refers to a missing row in {}",
            r.get::<_, String>(0)?,
            r.get::<_, Option<i64>>(1)?
                .map_or("?".into(), |id| id.to_string()),
            r.get::<_, String>(2)?
        ))
    })?;
    Finding::of("foreign_key_check: no violations", violations)
}

fn schema_version(conn: &Connection) -> Result<Finding, StoreError> {
    let latest = migrations::latest_version();
    let mut violations = Vec::new();
    let mut stmt = conn.prepare("SELECT version FROM schema_version ORDER BY version")?;
    let versions = stmt
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for (index, version) in versions.iter().enumerate() {
        let expected = i64::try_from(index + 1).unwrap_or(i64::MAX);
        if *version != expected {
            violations.push(format!("migration {expected} is missing (found {version})"));
            break;
        }
    }
    let newest = versions.last().copied().unwrap_or(0);
    if newest < latest {
        violations.push(format!(
            "the database is at schema {newest}, this build expects {latest}: start aurora to migrate it"
        ));
    } else if newest > latest {
        violations.push(format!(
            "the database is at schema {newest}, newer than this build ({latest})"
        ));
    }
    Finding::of(format!("schema version {newest}"), violations)
}

// ---- events ----

fn event_ids(conn: &Connection) -> Result<Finding, StoreError> {
    let mut violations = Vec::new();
    let total = count(conn, "SELECT COUNT(*) FROM event")?;
    let newest = count(conn, "SELECT COALESCE(MAX(id), 0) FROM event")?;
    let oldest = count(conn, "SELECT COALESCE(MIN(id), 0) FROM event")?;
    // AUTOINCREMENT updates its counter inside the writing transaction, so a
    // rollback gives the ids back and a committed log has no holes. A hole
    // therefore means an event was lost; ids only ever grow, so "strictly
    // increasing" is the id order itself and cannot be broken without
    // breaking this.
    // Retention records every event it removed, so that many ids are allowed
    // to be missing, and the log may then start after 1.
    let pruned = count(conn, "SELECT COALESCE(SUM(count), 0) FROM event_pruned")?;
    let counter: i64 = conn
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'event'",
            [],
            |r| r.get(0),
        )
        .unwrap_or(newest);
    let issued = counter.max(newest);
    if issued - total != pruned {
        let missing = lines(
            conn,
            "SELECT 'event ' || (e.id + 1) || ' is missing between events ' || e.id || ' and ' ||
                    (SELECT MIN(n.id) FROM event n WHERE n.id > e.id)
             FROM event e
             WHERE e.id < (SELECT MAX(id) FROM event)
               AND NOT EXISTS (SELECT 1 FROM event n WHERE n.id = e.id + 1)
             ORDER BY e.id LIMIT 5",
            |r| r.get(0),
        )?;
        violations.extend(missing);
        if oldest > 1 && pruned == 0 {
            violations.push(format!("the log starts at event {oldest}, not at 1"));
        }
        violations.push(format!(
            "{total} events, {pruned} recorded as pruned, but {issued} ids were issued"
        ));
    }
    let sequence: Option<i64> = conn
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'event'",
            [],
            |r| r.get(0),
        )
        .ok();
    match sequence {
        Some(seq) if seq < newest => violations.push(format!(
            "the event id counter is {seq}, behind the newest event {newest}"
        )),
        None if total > 0 => violations.push("the event id counter is missing".to_string()),
        _ => {}
    }
    Finding::of(
        format!("{total} events, ids up to {issued}, {pruned} pruned"),
        violations,
    )
}

fn event_triggers(conn: &Connection) -> Result<Finding, StoreError> {
    let mut violations = Vec::new();
    for name in ["event_no_update", "event_no_delete", "event_no_replace"] {
        let sql: Option<String> = conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'trigger' AND name = ?1 AND tbl_name = 'event'",
                [name],
                |r| r.get(0),
            )
            .ok();
        match sql {
            None => violations.push(format!("trigger {name} is missing")),
            Some(sql) if !sql.contains("RAISE(ABORT") => {
                violations.push(format!("trigger {name} no longer aborts"));
            }
            Some(_) => {}
        }
    }
    Finding::of("3 triggers installed", violations)
}

fn state_agreement(conn: &Connection) -> Result<Finding, StoreError> {
    let mut replayer = replay::Replayer::default();
    let mut after = 0;
    let mut total = 0_i64;
    loop {
        let page = events::read_events(conn, after, Some(PAGE), &EventFilter::default())?;
        let Some(last) = page.last() else {
            break;
        };
        after = last.id;
        for event in &page {
            total += 1;
            if let Err(why) = replayer.push(event) {
                return Finding::of("", vec![why]);
            }
        }
    }
    let from_log = replayer.finish();
    let from_tables = replay::table_snapshot(conn)?;
    Finding::of(
        format!(
            "{total} events reproduce {} projects, {} issues, {} comments, {} documents",
            from_tables.projects.len(),
            from_tables.issues.len(),
            from_tables.comments.len(),
            from_tables.docs.len()
        ),
        replay::diff(&from_log, &from_tables),
    )
}

// ---- tables ----

fn issue_numbering(conn: &Connection) -> Result<Finding, StoreError> {
    // Top cards made by an import sit above the numbers handed out in turn.
    let imported = crate::import::top_cards::FIRST_NUMBER;
    let violations = lines(
        conn,
        &format!(
            "SELECT 'project ' || p.key || ': next number ' || p.next_issue_number || ' is not above the highest issue number ' || m.max_number
         FROM project p JOIN (SELECT project_id, MAX(number) AS max_number FROM issue
                              WHERE number < {imported} GROUP BY project_id) m
              ON m.project_id = p.id
         WHERE p.next_issue_number <= m.max_number
         UNION ALL
         SELECT 'project ' || p.key || ': issue number ' || i.number || ' is used ' || COUNT(*) || ' times'
         FROM issue i JOIN project p ON p.id = i.project_id
         GROUP BY i.project_id, i.number HAVING COUNT(*) > 1
         UNION ALL
         SELECT 'issue ' || id || ' has the number ' || number FROM issue WHERE number < 1"
        ),
        |r| r.get(0),
    )?;
    let projects = count(conn, "SELECT COUNT(*) FROM project")?;
    Finding::of(format!("{projects} projects"), violations)
}

fn revision_chain(conn: &Connection) -> Result<Finding, StoreError> {
    let violations = lines(
        conn,
        "SELECT 'document ' || d.id || ' is at revision ' || d.revision || ' but has ' || COUNT(r.id) ||
                ' revisions numbered ' || COALESCE(MIN(r.number), 0) || '..' || COALESCE(MAX(r.number), 0)
         FROM document d LEFT JOIN document_revision r ON r.document_id = d.id
         GROUP BY d.id
         HAVING NOT (COUNT(r.id) = d.revision AND MIN(r.number) = 1 AND MAX(r.number) = d.revision)
         UNION ALL
         SELECT 'document ' || d.id || ' differs from its revision ' || d.revision
         FROM document d JOIN document_revision r ON r.document_id = d.id AND r.number = d.revision
         WHERE r.title IS NOT d.title OR r.body IS NOT d.body",
        |r| r.get(0),
    )?;
    let documents = count(conn, "SELECT COUNT(*) FROM document")?;
    Finding::of(format!("{documents} documents"), violations)
}

fn same_project(conn: &Connection) -> Result<Finding, StoreError> {
    let violations = lines(
        conn,
        "SELECT 'issue ' || i.id || ' has a parent in another project' FROM issue i JOIN issue p ON p.id = i.parent_id WHERE p.project_id != i.project_id
         UNION ALL
         SELECT 'issue ' || i.id || ' has a type of another project' FROM issue i JOIN issue_type t ON t.id = i.type_id WHERE t.project_id != i.project_id
         UNION ALL
         SELECT 'issue ' || i.id || ' is in a column of another project' FROM issue i JOIN \"column\" c ON c.id = i.column_id WHERE c.project_id != i.project_id
         UNION ALL
         SELECT 'issue ' || i.id || ' belongs to an initiative of another project' FROM issue i JOIN initiative n ON n.id = i.initiative_id WHERE n.project_id != i.project_id
         UNION ALL
         SELECT 'link ' || l.id || ' joins issues of different projects' FROM issue_link l JOIN issue f ON f.id = l.from_issue_id JOIN issue t ON t.id = l.to_issue_id WHERE f.project_id != t.project_id
         UNION ALL
         SELECT 'document ' || d.id || ' has a parent in another project' FROM document d JOIN document p ON p.id = d.parent_id WHERE p.project_id != d.project_id
         UNION ALL
         SELECT 'document link ' || l.id || ' leaves the project of its document' FROM document_link l JOIN document d ON d.id = l.document_id
           LEFT JOIN issue i ON i.id = l.issue_id LEFT JOIN initiative n ON n.id = l.initiative_id
           WHERE COALESCE(i.project_id, n.project_id) != d.project_id",
        |r| r.get(0),
    )?;
    Finding::of("no reference crosses a project", violations)
}

fn comment_threads(conn: &Connection) -> Result<Finding, StoreError> {
    let violations = lines(
        conn,
        "SELECT 'comment ' || c.id || ' replies to comment ' || p.id || ', which is on another issue or is itself a reply'
         FROM comment c JOIN comment p ON p.id = c.parent_id
         WHERE p.issue_id != c.issue_id OR p.parent_id IS NOT NULL",
        |r| r.get(0),
    )?;
    let comments = count(conn, "SELECT COUNT(*) FROM comment")?;
    Finding::of(format!("{comments} comments"), violations)
}

fn consumer_cursors(conn: &Connection) -> Result<Finding, StoreError> {
    let violations = lines(
        conn,
        "SELECT 'consumer ' || name || ' is at event ' || last_event_id || ', beyond the newest event ' ||
                (SELECT COALESCE(MAX(id), 0) FROM event)
         FROM consumer_cursor WHERE last_event_id > (SELECT COALESCE(MAX(id), 0) FROM event)",
        |r| r.get(0),
    )?;
    let consumers = count(conn, "SELECT COUNT(*) FROM consumer_cursor")?;
    Finding::of(format!("{consumers} consumers"), violations)
}

fn prompt_templates_valid(conn: &Connection) -> Result<Finding, StoreError> {
    let mut violations = lines(
        conn,
        "SELECT 'template ' || t.id || ' of agent ' || t.agent_id || ' uses issue type ' || t.issue_type_id ||
                ', which belongs to another project'
         FROM prompt_template t JOIN issue_type ty ON ty.id = t.issue_type_id
         WHERE ty.project_id <> t.project_id",
        |r| r.get(0),
    )?;
    let mut stmt = conn.prepare("SELECT id, body FROM prompt_template ORDER BY id")?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    for (id, body) in &rows {
        match crate::prompt::parse(body) {
            Err(err) => violations.push(format!("template {id} does not parse: {err}")),
            Ok(template) => {
                for name in template.variables_used() {
                    if crate::prompt::catalogue::find(&name).is_none() {
                        violations.push(format!("template {id} uses the unknown variable {name}"));
                    }
                }
            }
        }
    }
    Finding::of(format!("{} templates", rows.len()), violations)
}

fn request_log_rows(conn: &Connection) -> Result<Finding, StoreError> {
    let violations = lines(
        conn,
        "SELECT 'request id ' || request_id || ' belongs to the missing user ' || principal_user_id
         FROM request_log WHERE principal_user_id NOT IN (SELECT id FROM user)
         UNION ALL
         SELECT 'request id ' || request_id || ' recorded the status ' || status
         FROM request_log WHERE status NOT BETWEEN 200 AND 299 AND status <> 409",
        |r| r.get(0),
    )?;
    let rows = count(conn, "SELECT COUNT(*) FROM request_log")?;
    Finding::of(format!("{rows} remembered request ids"), violations)
}

fn search_index(conn: &Connection) -> Result<Finding, StoreError> {
    let found = search::search_check(conn)?;
    let violations = if found.is_consistent() {
        Vec::new()
    } else {
        vec![format!(
            "indexable {:?} but indexed {:?}",
            found.indexable, found.indexed
        )]
    };
    Finding::of(
        format!(
            "{} issues, {} comments, {} documents indexed",
            found.indexed.issues, found.indexed.comments, found.indexed.documents
        ),
        violations,
    )
}

/// Offline rule (no live server needed): an active run has a live key of its
/// agent's user, no finish time, and a pid once it is `running`; a finished run
/// has a finish time and no live key. The rule that every active run belongs
/// to the current boot needs a live server: see [`check_with_boot`].
fn runs_no_orphans(conn: &Connection) -> Result<Finding, StoreError> {
    let violations = lines(
        conn,
        "SELECT 'run ' || r.id || ' is ' || r.status || ' but has no live key'
         FROM run r LEFT JOIN api_key k ON k.id = r.key_id
         WHERE r.status IN ('starting', 'running') AND (k.id IS NULL OR k.revoked IS NOT NULL)
         UNION ALL
         SELECT 'run ' || r.id || ' is running without a pid' FROM run r
         WHERE r.status = 'running' AND r.pid IS NULL
         UNION ALL
         SELECT 'run ' || r.id || ' is ' || r.status || ' but has a finish time' FROM run r
         WHERE r.status IN ('starting', 'running') AND r.finished IS NOT NULL
         UNION ALL
         SELECT 'run ' || r.id || ' is ' || r.status || ' without a finish time' FROM run r
         WHERE r.status NOT IN ('queued', 'starting', 'running') AND r.finished IS NULL
         UNION ALL
         SELECT 'run ' || r.id || ' is ' || r.status || ' but its key is still live' FROM run r
         JOIN api_key k ON k.id = r.key_id
         WHERE r.status NOT IN ('starting', 'running') AND k.revoked IS NULL
         UNION ALL
         SELECT 'run ' || r.id || ' has a key of another user' FROM run r
         JOIN api_key k ON k.id = r.key_id JOIN agent a ON a.id = r.agent_id
         WHERE k.user_id <> a.user_id",
        |r| r.get(0),
    )?;
    let runs = count(conn, "SELECT COUNT(*) FROM run")?;
    let active = count(
        conn,
        "SELECT COUNT(*) FROM run WHERE status IN ('starting', 'running')",
    )?;
    let queued = count(conn, "SELECT COUNT(*) FROM run WHERE status = 'queued'")?;
    Finding::of(
        format!("{runs} runs, {active} active, {queued} queued"),
        violations,
    )
}

/// A queued run is only an intent: it holds nothing that belongs to a
/// started run. The number of running runs is deliberately not checked against
/// any limit: limits can be lowered at run time, and runs already going finish.
fn runs_queue(conn: &Connection) -> Result<Finding, StoreError> {
    let violations = lines(
        conn,
        "SELECT 'run ' || id || ' is queued without a queue time' FROM run
         WHERE status = 'queued' AND queued_at IS NULL
         UNION ALL
         SELECT 'run ' || id || ' is queued but has started or finished' FROM run
         WHERE status = 'queued' AND (started IS NOT NULL OR finished IS NOT NULL)
         UNION ALL
         SELECT 'run ' || id || ' is queued but has a process' FROM run
         WHERE status = 'queued' AND pid IS NOT NULL
         UNION ALL
         SELECT 'run ' || id || ' is queued but has a key' FROM run
         WHERE status = 'queued' AND key_id IS NOT NULL
         UNION ALL
         SELECT 'run ' || id || ' is queued but has a working copy' FROM run
         WHERE status = 'queued' AND (worktree_state <> 'none' OR worktree_path IS NOT NULL
                                      OR branch IS NOT NULL)
         UNION ALL
         SELECT 'run ' || id || ' is queued but has a transcript' FROM run
         WHERE status = 'queued' AND (transcript_bytes > 0 OR output_tail <> '')
         UNION ALL
         SELECT 'run ' || r.id || ' has no run.created event' FROM run r
         WHERE NOT EXISTS (SELECT 1 FROM event e
                           WHERE e.entity_kind = 'run' AND e.entity_id = r.id
                             AND e.kind = 'run.created')
         UNION ALL
         SELECT 'run ' || r.id || ' is queued but the log says it was started' FROM run r
         WHERE r.status = 'queued'
           AND EXISTS (SELECT 1 FROM event e
                       WHERE e.entity_kind = 'run' AND e.entity_id = r.id
                         AND e.kind IN ('run.promoted', 'run.started', 'run.finished')
                         -- A claimed run that never started goes back to the queue.
                         AND NOT EXISTS (SELECT 1 FROM event b
                                         WHERE b.entity_kind = 'run' AND b.entity_id = r.id
                                           AND b.kind = 'run.requeued' AND b.id > e.id))",
        |r| r.get(0),
    )?;
    let queued = count(conn, "SELECT COUNT(*) FROM run WHERE status = 'queued'")?;
    Finding::of(format!("{queued} queued"), violations)
}

/// Remote runs (see `remote_runs.rs`). The lease columns stay on a finished
/// run, so the history says where it ran.
fn runs_remote(conn: &Connection) -> Result<Finding, StoreError> {
    let violations = lines(
        conn,
        "SELECT 'run ' || id || ' has a worker but no lease' FROM run
         WHERE worker_id IS NOT NULL AND (lease_id IS NULL OR lease_until IS NULL)
         UNION ALL
         SELECT 'run ' || id || ' has a lease but no worker' FROM run
         WHERE worker_id IS NULL AND (lease_id IS NOT NULL OR lease_until IS NOT NULL)
         UNION ALL
         SELECT 'run ' || id || ' is queued but held by worker ' || worker_id FROM run
         WHERE status = 'queued' AND worker_id IS NOT NULL
         UNION ALL
         SELECT 'run ' || id || ' has a cancel request but no worker' FROM run
         WHERE cancel_requested IS NOT NULL AND worker_id IS NULL
         UNION ALL
         SELECT 'run ' || id || ' names who asked to stop it without a time' FROM run
         WHERE cancel_requested_by IS NOT NULL AND cancel_requested IS NULL
         UNION ALL
         SELECT 'run ' || id || ' has a stop reason but no stop request' FROM run
         WHERE stop_limit IS NOT NULL AND cancel_requested IS NULL
         UNION ALL
         SELECT 'run ' || id || ' was stopped by the server and by a person' FROM run
         WHERE stop_limit IS NOT NULL AND cancel_requested_by IS NOT NULL
         UNION ALL
         SELECT 'run ' || id || ' has streamed output but no worker' FROM run
         WHERE (output_offset IS NOT NULL OR output_file_bytes IS NOT NULL) AND worker_id IS NULL
         UNION ALL
         SELECT 'run ' || id || ' has a negative output offset' FROM run
         WHERE output_offset < 0 OR output_file_bytes < 0
         UNION ALL
         SELECT 'run ' || r.id || ' is ' || r.status || ' on revoked worker ' || w.id
         FROM run r JOIN workers w ON w.id = r.worker_id
         WHERE r.status IN ('starting', 'running') AND w.revoked IS NOT NULL",
        |r| r.get(0),
    )?;
    let remote = count(
        conn,
        "SELECT COUNT(*) FROM run WHERE worker_id IS NOT NULL AND status IN ('starting', 'running')",
    )?;
    Finding::of(format!("{remote} remote runs active"), violations)
}

fn runs_outcomes(conn: &Connection) -> Result<Finding, StoreError> {
    let violations = lines(
        conn,
        "SELECT 'run ' || id || ' is ' || status || ' but has outcome ' || COALESCE(outcome, 'none')
         FROM run WHERE NOT CASE
             WHEN status IN ('queued', 'starting', 'running') THEN outcome IS NULL
             WHEN status = 'succeeded' THEN COALESCE(outcome IN ('success', 'needs_person'), 0)
             WHEN status IN ('failed', 'interrupted') THEN outcome IS status
             WHEN limit_hit = 1 THEN outcome IS 'limit_reached'
             WHEN budget_stop IS NOT NULL THEN outcome IS 'stopped_by_budget'
             ELSE outcome IS 'canceled'
         END
         UNION ALL
         SELECT 'notification ' || n.id || ' is about a run that does not call for it'
         FROM notification n JOIN run r ON r.id = n.run_id
         WHERE r.outcome IS NOT n.kind",
        |r| r.get(0),
    )?;
    let finished = count(conn, "SELECT COUNT(*) FROM run WHERE outcome IS NOT NULL")?;
    Finding::of(format!("{finished} runs with an outcome"), violations)
}

/// Start-up reconciliation. A row from before migration 0018 has no
/// `pid_started_at` and no note, and is never flagged; a run reconciled by
/// this build that had a recorded process identity always has its `reaped` note
/// (the same transaction wrote both).
fn runs_reconciled(conn: &Connection) -> Result<Finding, StoreError> {
    let violations = lines(
        conn,
        "SELECT 'run ' || id || ' was interrupted by a restart with a recorded process but says nothing of it'
         FROM run WHERE status = 'interrupted' AND error = 'server restarted'
           AND pid_started_at IS NOT NULL AND reaped IS NULL
         UNION ALL
         SELECT 'run ' || id || ' is ' || status || ' but has a leftover-process note'
         FROM run WHERE reaped IS NOT NULL AND status <> 'interrupted'
         UNION ALL
         SELECT 'run ' || id || ' has a recorded process start without a pid'
         FROM run WHERE pid_started_at IS NOT NULL AND pid IS NULL",
        |r| r.get(0),
    )?;
    let noted = count(conn, "SELECT COUNT(*) FROM run WHERE reaped IS NOT NULL")?;
    Finding::of(
        format!("{noted} runs with a leftover-process note"),
        violations,
    )
}

/// Database rules about working copies, plus notes about the file
/// system, which only mean something on the machine that made them: a `kept`
/// or `created` working copy whose folder is missing, and a `removed` one whose
/// folder is still there. Those are notes in the summary, never failures: a
/// person may delete a kept working copy, and a copy of the database may be
/// checked elsewhere. A canceled run may still be `created` for the moment its
/// process is being stopped.
fn runs_worktrees(conn: &Connection) -> Result<Finding, StoreError> {
    let violations = lines(
        conn,
        "SELECT 'run ' || id || ' is ' || status || ' but its working copy was never settled'
         FROM run WHERE worktree_state = 'created' AND status NOT IN ('starting', 'running', 'canceled')
         UNION ALL
         SELECT 'run ' || id || ' is ' || status || ' but its working copy is already ' || worktree_state
         FROM run WHERE worktree_state IN ('removed', 'kept') AND status IN ('starting', 'running')
         UNION ALL
         SELECT 'run ' || id || ' has a ' || worktree_state || ' working copy without a folder or branch'
         FROM run WHERE worktree_state IN ('created', 'kept', 'removed')
           AND (worktree_path IS NULL OR branch IS NULL OR worktree_repo IS NULL)
         UNION ALL
         SELECT 'run ' || id || ' was recorded as removed although it had changes'
         FROM run WHERE worktree_state = 'removed' AND (has_changes = 1 OR changed_files > 0 OR ahead > 0)
           AND COALESCE(worktree_note, '') NOT LIKE 'removed later:%'
         UNION ALL
         SELECT 'run ' || id || ' reports changes but its working copy is ' || worktree_state
         FROM run WHERE worktree_state IN ('none', 'created') AND has_changes = 1",
        |r| r.get(0),
    )?;
    let mut stmt = conn.prepare(
        // A remote run's folder is on its worker's machine, not here.
        "SELECT id, worktree_state, worktree_path FROM run
         WHERE worktree_state IN ('created', 'kept', 'removed') AND worktree_path IS NOT NULL
           AND worker_id IS NULL
         ORDER BY id",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
        ))
    })?;
    let (mut total, mut kept) = (0_usize, 0_usize);
    let mut notes = Vec::new();
    for row in rows {
        let (id, state, path) = row?;
        total += 1;
        let exists = Path::new(&path).exists();
        match state.as_str() {
            "kept" => {
                kept += 1;
                if !exists {
                    notes.push(format!("run {id} is kept but {path} is missing"));
                }
            }
            "removed" if exists => notes.push(format!("run {id} is removed but {path} exists")),
            _ => {}
        }
    }
    let mut summary = format!("{total} working copies, {kept} kept");
    if !notes.is_empty() {
        summary.push_str(&format!(
            "; note: {}{}",
            notes.iter().take(3).cloned().collect::<Vec<_>>().join("; "),
            if notes.len() > 3 {
                format!("; and {} more", notes.len() - 3)
            } else {
                String::new()
            }
        ));
    }
    Finding::of(summary, violations)
}

/// The transcript of a run. Database rules fail the check. The file
/// is looked for next to the database (`<folder>/transcripts/<id>.log`): the
/// runner records the file's size once, after its last write and sync, so a
/// recorded size that differs from the file's means the file was edited,
/// truncated or replaced, and fails. A recorded size of 0 means "not recorded"
/// (a crash, a run that never had a process) and is never compared: the file of
/// a run the server crashed in may hold more than anyone recorded. A missing
/// file is a note only, like a missing working copy.
fn runs_transcripts(conn: &Connection) -> Result<Finding, StoreError> {
    let violations = lines(
        conn,
        "SELECT 'run ' || id || ' is ' || status || ' but has a recorded transcript of '
                || transcript_bytes || ' bytes'
         FROM run WHERE status IN ('starting', 'running') AND transcript_bytes > 0
         UNION ALL
         SELECT 'run ' || id || ' is marked truncated without a recorded transcript'
         FROM run WHERE transcript_truncated = 1 AND transcript_bytes = 0",
        |r| r.get(0),
    )?;
    let mut violations = violations;
    let mut notes = Vec::new();
    let mut with_size = 0_usize;
    let folder = conn
        .path()
        .and_then(|db| Path::new(db).parent().map(Path::to_path_buf))
        .map(|parent| {
            if parent.as_os_str().is_empty() {
                std::path::PathBuf::from(".")
            } else {
                parent
            }
        });
    let mut stmt = conn
        .prepare("SELECT id, transcript_bytes FROM run WHERE transcript_bytes > 0 ORDER BY id")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?;
    for row in rows {
        let (id, recorded) = row?;
        with_size += 1;
        let Some(folder) = &folder else {
            continue;
        };
        match std::fs::metadata(crate::runs::transcript_path(folder, id)) {
            Ok(meta) => {
                let size = i64::try_from(meta.len()).unwrap_or(i64::MAX);
                if size != recorded {
                    violations.push(format!(
                        "run {id} recorded a transcript of {recorded} bytes but the file has {size}"
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                notes.push(format!("run {id} has no transcript file"));
            }
            Err(err) => notes.push(format!(
                "run {id}: the transcript file is unreadable: {err}"
            )),
        }
    }
    let mut summary = format!("{with_size} recorded transcripts");
    if !notes.is_empty() {
        summary.push_str(&format!(
            "; note: {}{}",
            notes.iter().take(3).cloned().collect::<Vec<_>>().join("; "),
            if notes.len() > 3 {
                format!("; and {} more", notes.len() - 3)
            } else {
                String::new()
            }
        ));
    }
    Finding::of(summary, violations)
}

/// [`check`], plus the live-server rule: every active run belongs to
/// `boot_id`. Run by a server on itself after its start-up reconciliation.
pub fn check_with_boot(conn: &Connection, boot_id: &str) -> Report {
    let mut report = check(conn);
    let foreign = crate::runs::foreign_active_runs(conn, boot_id).unwrap_or_default();
    if !foreign.is_empty()
        && let Some(entry) = report
            .checks
            .iter_mut()
            .find(|c| c.name == "runs.no_orphans")
    {
        entry.ok = false;
        entry.details = cap(&foreign);
    }
    report
}
