//! What the dashboard shows: the runs that are going, the queue, the last runs
//! that ended, what today's runs cost and how many runs ended per hour and per
//! day. Reads only, each query bounded by a window or a row cap and served by
//! the `run_by_status` and `run_by_finished` indexes, so it stays cheap on a
//! large `run` table.
//!
//! Time is passed in (`now`, milliseconds) so the UTC day and hour boundaries
//! can be tested. A day is a UTC calendar day; the hour and day buckets are
//! aligned to the Unix epoch, which is UTC midnight.

use rusqlite::{Connection, Row, params_from_iter};
use serde::Serialize;

use crate::StoreError;
use crate::runs::{self, BudgetLimit, RunStatus, UsageGroup, UsageTotals};

pub const HOUR_MS: i64 = 3_600_000;
pub const DAY_MS: i64 = 86_400_000;
/// How many finished runs the dashboard lists.
pub const RECENT_RUNS: i64 = 20;
/// Hourly buckets, the current (partial) hour included.
pub const HOURS: i64 = 24;
/// Daily buckets, today (partial) included.
pub const DAYS: i64 = 14;
/// Most rows of the active and queued lists. The runner's limits keep both far
/// below this; it is a bound for the query, not a limit users reach.
const LIST_CAP: i64 = 200;

/// A run that is `starting` or `running`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ActiveRun {
    pub run_id: i64,
    pub agent_id: i64,
    pub agent: String,
    pub project: String,
    /// `KEY-n`.
    pub issue: String,
    pub issue_number: i64,
    pub title: String,
    pub status: RunStatus,
    /// When the process started; `created` while it is still `starting`.
    pub since: i64,
}

/// A run waiting for a slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueuedRun {
    pub run_id: i64,
    pub agent_id: i64,
    pub agent: String,
    pub project: String,
    pub issue: String,
    pub issue_number: i64,
    pub title: String,
    pub queued_at: i64,
    /// 1-based among all queued runs, oldest first.
    pub position: i64,
    /// `agent` or `global`, as in the queue view.
    pub waiting_on: &'static str,
}

/// How a finished run ended, in the words the dashboard uses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Finished,
    Failed,
    Interrupted,
    /// Canceled by the runner because the agent's budget limit was reached.
    StoppedByBudget,
    Canceled,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Outcome::Finished => "finished",
            Outcome::Failed => "failed",
            Outcome::Interrupted => "interrupted",
            Outcome::StoppedByBudget => "stopped_by_budget",
            Outcome::Canceled => "canceled",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Outcome::Finished => "finished",
            Outcome::Failed => "failed",
            Outcome::Interrupted => "interrupted",
            Outcome::StoppedByBudget => "stopped by a budget",
            Outcome::Canceled => "canceled",
        }
    }

    fn of(status: RunStatus, budget_stop: Option<BudgetLimit>) -> Outcome {
        match (status, budget_stop) {
            (RunStatus::Succeeded, _) => Outcome::Finished,
            (RunStatus::Failed, _) => Outcome::Failed,
            (RunStatus::Interrupted, _) => Outcome::Interrupted,
            (_, Some(_)) => Outcome::StoppedByBudget,
            _ => Outcome::Canceled,
        }
    }
}

/// One of the last runs that ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RecentRun {
    pub run_id: i64,
    pub agent_id: i64,
    pub agent: String,
    pub project: String,
    pub issue: String,
    pub issue_number: i64,
    pub title: String,
    pub outcome: Outcome,
    pub finished: i64,
    /// Measured by the runner; `None` for a run that never started.
    pub duration_ms: Option<i64>,
    /// `None` is "not reported", never 0.
    pub cost_micros: Option<i64>,
}

/// Runs that ended in one hour or one UTC day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Bucket {
    /// Start of the hour or day, milliseconds since the epoch.
    pub start: i64,
    pub finished: i64,
    /// Of those, the ones that ended `succeeded`.
    pub succeeded: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Throughput {
    /// The last [`HOURS`] hours, oldest first, ending with the current hour.
    pub hourly: Vec<Bucket>,
    /// The last [`DAYS`] UTC days, oldest first, ending with today.
    pub daily: Vec<Bucket>,
}

/// Cost of the runs that ended on the current UTC day.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CostToday {
    /// `YYYY-MM-DD`.
    pub day: String,
    pub total: UsageTotals,
    /// Every agent with a run that ended today, by name.
    pub by_agent: Vec<UsageGroup>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Dashboard {
    /// The time the numbers are of, milliseconds.
    pub now: i64,
    pub active: Vec<ActiveRun>,
    pub queued: Vec<QueuedRun>,
    /// Queued runs in all, when more than the list holds.
    pub queued_total: i64,
    pub recent: Vec<RecentRun>,
    pub cost_today: CostToday,
    pub throughput: Throughput,
}

/// A restricted key sees the runs of its projects only (`None`: all).
fn project_filter(
    allowed: Option<&[String]>,
    column: &str,
) -> (String, Vec<rusqlite::types::Value>) {
    match allowed {
        None => (String::new(), Vec::new()),
        Some(keys) => (
            format!(" AND {column} IN ({})", vec!["?"; keys.len()].join(", ")),
            keys.iter().map(|key| key.clone().into()).collect(),
        ),
    }
}

fn active_row(row: &Row<'_>) -> rusqlite::Result<ActiveRun> {
    let project: String = row.get(3)?;
    let number: i64 = row.get(4)?;
    Ok(ActiveRun {
        run_id: row.get(0)?,
        agent_id: row.get(1)?,
        agent: row.get(2)?,
        issue: format!("{project}-{number}"),
        project,
        issue_number: number,
        title: row.get(5)?,
        status: row.get(6)?,
        since: row.get(7)?,
    })
}

fn active(conn: &Connection, allowed: Option<&[String]>) -> Result<Vec<ActiveRun>, StoreError> {
    let (filter, mut values) = project_filter(allowed, "p.key");
    values.push(LIST_CAP.into());
    let mut stmt = conn.prepare(&format!(
        "SELECT r.id, r.agent_id, u.name, p.key, i.number, i.title, r.status,
                COALESCE(r.started, r.created)
         FROM run r
         JOIN agent a ON a.id = r.agent_id
         JOIN user u ON u.id = a.user_id
         JOIN issue i ON i.id = r.issue_id
         JOIN project p ON p.id = r.project_id
         WHERE r.status IN ('starting', 'running'){filter}
         ORDER BY COALESCE(r.started, r.created), r.id LIMIT ?"
    ))?;
    let rows = stmt.query_map(params_from_iter(values.iter()), active_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The queue as [`runs::queue_view`] orders it, with the issue titles.
fn queued(
    conn: &Connection,
    allowed: Option<&[String]>,
) -> Result<(Vec<QueuedRun>, i64), StoreError> {
    let view = runs::queue_view(conn, allowed, None)?;
    let total = i64::try_from(view.queued.len()).unwrap_or(i64::MAX);
    let mut title = conn
        .prepare("SELECT i.title FROM run r JOIN issue i ON i.id = r.issue_id WHERE r.id = ?1")?;
    let mut list = Vec::new();
    for entry in view.queued.into_iter().take(LIST_CAP as usize) {
        let text: String = title.query_row([entry.run_id], |row| row.get(0))?;
        let number = entry
            .issue
            .rsplit_once('-')
            .and_then(|(_, n)| n.parse().ok())
            .unwrap_or(0);
        list.push(QueuedRun {
            run_id: entry.run_id,
            agent_id: entry.agent_id,
            agent: entry.agent,
            project: entry.project,
            issue: entry.issue,
            issue_number: number,
            title: text,
            queued_at: entry.queued_at,
            position: entry.position,
            waiting_on: entry.waiting_on,
        });
    }
    Ok((list, total))
}

fn recent(conn: &Connection, allowed: Option<&[String]>) -> Result<Vec<RecentRun>, StoreError> {
    let (filter, mut values) = project_filter(allowed, "p.key");
    values.push(RECENT_RUNS.into());
    let mut stmt = conn.prepare(&format!(
        "SELECT r.id, r.agent_id, u.name, p.key, i.number, i.title, r.status, r.budget_stop,
                r.finished, r.duration_ms, r.cost_micros
         FROM run r
         JOIN agent a ON a.id = r.agent_id
         JOIN user u ON u.id = a.user_id
         JOIN issue i ON i.id = r.issue_id
         JOIN project p ON p.id = r.project_id
         WHERE r.finished IS NOT NULL{filter}
         ORDER BY r.finished DESC, r.id DESC LIMIT ?"
    ))?;
    let rows = stmt.query_map(params_from_iter(values.iter()), |row| {
        let project: String = row.get(3)?;
        let number: i64 = row.get(4)?;
        let status: RunStatus = row.get(6)?;
        let budget: Option<BudgetLimit> = row.get(7)?;
        Ok(RecentRun {
            run_id: row.get(0)?,
            agent_id: row.get(1)?,
            agent: row.get(2)?,
            issue: format!("{project}-{number}"),
            project,
            issue_number: number,
            title: row.get(5)?,
            outcome: Outcome::of(status, budget),
            finished: row.get(8)?,
            duration_ms: row.get(9)?,
            cost_micros: row.get(10)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn cost_today(
    conn: &Connection,
    now: i64,
    allowed: Option<&[String]>,
) -> Result<CostToday, StoreError> {
    let start = now - now.rem_euclid(DAY_MS);
    let day: String = conn.query_row("SELECT date(?1 / 1000, 'unixepoch')", [now], |row| {
        row.get(0)
    })?;
    let (filter, mut values) = project_filter(allowed, "p.key");
    let mut all = vec![start.into(), (start + DAY_MS).into()];
    all.append(&mut values);
    let from_where = format!(
        "FROM run r JOIN project p ON p.id = r.project_id
         JOIN agent a ON a.id = r.agent_id JOIN user u ON u.id = a.user_id
         WHERE r.finished >= ? AND r.finished < ?{filter}"
    );
    let totals = "COUNT(*), COUNT(r.cost_micros),
        COUNT(CASE WHEN r.input_tokens IS NOT NULL OR r.output_tokens IS NOT NULL THEN 1 END),
        COALESCE(SUM(r.input_tokens), 0), COALESCE(SUM(r.output_tokens), 0),
        COALESCE(SUM(r.cost_micros), 0), COALESCE(SUM(r.duration_ms), 0)";
    let totals_at = |row: &Row<'_>, at: usize| -> rusqlite::Result<UsageTotals> {
        Ok(UsageTotals {
            runs: row.get(at)?,
            runs_with_cost: row.get(at + 1)?,
            runs_with_tokens: row.get(at + 2)?,
            input_tokens: row.get(at + 3)?,
            output_tokens: row.get(at + 4)?,
            cost_micros: row.get(at + 5)?,
            duration_ms: row.get(at + 6)?,
        })
    };
    let total = conn.query_row(
        &format!("SELECT {totals} {from_where}"),
        params_from_iter(all.iter()),
        |row| totals_at(row, 0),
    )?;
    let mut stmt = conn.prepare(&format!(
        "SELECT u.name, a.id, {totals} {from_where} GROUP BY a.id ORDER BY u.name, a.id"
    ))?;
    let rows = stmt.query_map(params_from_iter(all.iter()), |row| {
        Ok(UsageGroup {
            name: row.get(0)?,
            agent_id: row.get(1)?,
            totals: totals_at(row, 2)?,
        })
    })?;
    Ok(CostToday {
        day,
        total,
        by_agent: rows.collect::<Result<_, _>>()?,
    })
}

/// `count` buckets of `size` ms ending with the one that holds `now`, filled
/// with what the grouped query found (a bucket with no run is zero).
fn buckets(
    conn: &Connection,
    now: i64,
    size: i64,
    count: i64,
    allowed: Option<&[String]>,
) -> Result<Vec<Bucket>, StoreError> {
    let last = now.div_euclid(size);
    let first = last - (count - 1);
    let (filter, mut values) = project_filter(allowed, "p.key");
    let mut all = vec![(first * size).into(), ((last + 1) * size).into()];
    all.append(&mut values);
    let mut stmt = conn.prepare(&format!(
        "SELECT r.finished / {size}, COUNT(*), COUNT(CASE WHEN r.status = 'succeeded' THEN 1 END)
         FROM run r JOIN project p ON p.id = r.project_id
         WHERE r.finished >= ? AND r.finished < ?{filter}
         GROUP BY 1"
    ))?;
    let rows = stmt.query_map(params_from_iter(all.iter()), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
        ))
    })?;
    let mut found = std::collections::HashMap::new();
    for row in rows {
        let (index, finished, succeeded) = row?;
        found.insert(index, (finished, succeeded));
    }
    Ok((first..=last)
        .map(|index| {
            let (finished, succeeded) = found.get(&index).copied().unwrap_or((0, 0));
            Bucket {
                start: index * size,
                finished,
                succeeded,
            }
        })
        .collect())
}

/// Runs that ended per hour and per UTC day, zero where none did.
pub fn throughput(
    conn: &Connection,
    now: i64,
    allowed: Option<&[String]>,
) -> Result<Throughput, StoreError> {
    Ok(Throughput {
        hourly: buckets(conn, now, HOUR_MS, HOURS, allowed)?,
        daily: buckets(conn, now, DAY_MS, DAYS, allowed)?,
    })
}

/// Everything the dashboard shows, as of `now`. `allowed` limits it to those
/// projects (`None`: every project, an empty list: none).
pub fn dashboard(
    conn: &Connection,
    now: i64,
    allowed: Option<&[String]>,
) -> Result<Dashboard, StoreError> {
    let (queued, queued_total) = queued(conn, allowed)?;
    Ok(Dashboard {
        now,
        active: active(conn, allowed)?,
        queued,
        queued_total,
        recent: recent(conn, allowed)?,
        cost_today: cost_today(conn, now, allowed)?,
        throughput: throughput(conn, now, allowed)?,
    })
}
