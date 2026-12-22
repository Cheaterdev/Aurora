//! The list of all runs: newest first, filtered and paged. Reads only.
//!
//! `allowed` limits everything returned (rows, filter choices and whether any
//! run exists at all) to those projects (`None`: every project, an empty list:
//! none).

use rusqlite::{Connection, params_from_iter, types::Value};

use crate::StoreError;
use crate::runs::{BudgetLimit, Progress, RunStatus, files_in};

pub const PAGE_SIZE: i64 = 50;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filter {
    pub status: Option<RunStatus>,
    pub agent_id: Option<i64>,
    /// A project key.
    pub project: Option<String>,
}

impl Filter {
    pub fn is_empty(&self) -> bool {
        *self == Filter::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub run_id: i64,
    pub agent: String,
    pub project: String,
    pub issue_number: i64,
    pub title: String,
    pub status: RunStatus,
    pub budget_stop: Option<BudgetLimit>,
    pub limit_hit: bool,
    pub queued_at: Option<i64>,
    pub created: i64,
    /// `None` while queued, and for a run that never started.
    pub started: Option<i64>,
    pub duration_ms: Option<i64>,
    /// `None` is "not reported", never 0.
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    pub cost_micros: Option<i64>,
    pub progress: Progress,
    /// Files changed in the working copy, committed ones included, as found
    /// when the run ended.
    pub files_changed: i64,
    /// Commits beyond the base, found at the same time.
    pub ahead: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// At most [`PAGE_SIZE`], newest first.
    pub rows: Vec<Row>,
    /// Whether an older page follows.
    pub more: bool,
    /// Whether there is any run at all, whatever the filter says.
    pub any: bool,
    /// Agents that have a run, as id and name, by name.
    pub agents: Vec<(i64, String)>,
    /// Project keys and names, by key.
    pub projects: Vec<(String, String)>,
}

fn within(allowed: Option<&[String]>) -> (String, Vec<Value>) {
    match allowed {
        None => (String::new(), Vec::new()),
        Some(keys) => (
            format!(" AND p.key IN ({})", vec!["?"; keys.len()].join(", ")),
            keys.iter().map(|key| key.clone().into()).collect(),
        ),
    }
}

/// `page` counts from 1.
pub fn list(
    conn: &Connection,
    filter: &Filter,
    page: i64,
    allowed: Option<&[String]>,
) -> Result<Listing, StoreError> {
    let (limit_to, allowed_values) = within(allowed);

    let mut conditions = limit_to.clone();
    let mut values = allowed_values.clone();
    if let Some(status) = filter.status {
        conditions.push_str(" AND r.status = ?");
        values.push(status.as_str().to_string().into());
    }
    if let Some(agent) = filter.agent_id {
        conditions.push_str(" AND r.agent_id = ?");
        values.push(agent.into());
    }
    if let Some(project) = &filter.project {
        conditions.push_str(" AND p.key = ?");
        values.push(project.clone().into());
    }
    // One more than a page, to know whether another follows without counting.
    values.push((PAGE_SIZE + 1).into());
    values.push(
        page.max(1)
            .saturating_sub(1)
            .saturating_mul(PAGE_SIZE)
            .into(),
    );
    let mut stmt = conn.prepare(&format!(
        "SELECT r.id, u.name, p.key, i.number, i.title, r.status, r.budget_stop, r.limit_hit,
                r.queued_at, r.started, r.duration_ms, r.input_tokens, r.output_tokens,
                r.cost_micros, r.plan_json, r.lines_added, r.lines_removed, r.files_edited,
                r.activity, r.created, r.changed_paths, r.changed_files, r.ahead
         FROM run r
         JOIN agent a ON a.id = r.agent_id
         JOIN user u ON u.id = a.user_id
         JOIN issue i ON i.id = r.issue_id
         JOIN project p ON p.id = r.project_id
         WHERE 1 = 1{conditions}
         ORDER BY r.id DESC LIMIT ? OFFSET ?"
    ))?;
    let mut rows = stmt
        .query_map(params_from_iter(values.iter()), |row| {
            Ok(Row {
                run_id: row.get(0)?,
                agent: row.get(1)?,
                project: row.get(2)?,
                issue_number: row.get(3)?,
                title: row.get(4)?,
                status: row.get(5)?,
                budget_stop: row.get(6)?,
                limit_hit: row.get(7)?,
                queued_at: row.get(8)?,
                created: row.get(19)?,
                started: row.get(9)?,
                duration_ms: row.get(10)?,
                input_tokens: row.get(11)?,
                output_tokens: row.get(12)?,
                cost_micros: row.get(13)?,
                progress: Progress {
                    plan: row
                        .get::<_, Option<String>>(14)?
                        .and_then(|raw| serde_json::from_str(&raw).ok()),
                    lines_added: row.get(15)?,
                    lines_removed: row.get(16)?,
                    files_edited: row.get(17)?,
                    activity: row.get(18)?,
                },
                files_changed: files_in(
                    row.get::<_, Option<String>>(20)?
                        .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
                        .map_or(0, |paths| paths.len()),
                    row.get(21)?,
                ),
                ahead: row.get(22)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let size = PAGE_SIZE as usize;
    let more = rows.len() > size;
    rows.truncate(size);

    let any = conn.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM run r JOIN project p ON p.id = r.project_id
                           WHERE 1 = 1{limit_to})"
        ),
        params_from_iter(allowed_values.iter()),
        |row| row.get(0),
    )?;
    let agents = conn
        .prepare(&format!(
            "SELECT a.id, u.name FROM agent a JOIN user u ON u.id = a.user_id
             WHERE EXISTS(SELECT 1 FROM run r JOIN project p ON p.id = r.project_id
                          WHERE r.agent_id = a.id{limit_to})
             ORDER BY u.name, a.id"
        ))?
        .query_map(params_from_iter(allowed_values.iter()), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<Result<_, _>>()?;
    let projects = conn
        .prepare(&format!(
            "SELECT p.key, p.name FROM project p WHERE 1 = 1{limit_to} ORDER BY p.key"
        ))?
        .query_map(params_from_iter(allowed_values.iter()), |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?
        .collect::<Result<_, _>>()?;

    Ok(Listing {
        rows,
        more,
        any,
        agents,
        projects,
    })
}
