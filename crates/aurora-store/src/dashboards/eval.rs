//! Evaluating a dashboard: each widget becomes one read-only SQL statement
//! built from the tables of [`super::definition`]. Names come from those
//! tables and every value is a bound parameter, so a definition cannot change
//! what the SQL says, only which of the known pieces it uses.
//!
//! A widget that cannot be evaluated (a project that no longer exists, say)
//! yields an error for that widget only; the others still show. A database
//! failure is not a widget's error and fails the whole evaluation.

use rusqlite::types::Value as Sql;
use rusqlite::{Connection, params_from_iter};
use serde::Serialize;
use serde_json::{Value, json};

use super::definition::{
    Body, ColumnKind, Definition, Filter, Group, Kind, Last, Metric, Op, Query, Scalar, Source,
    Widget, bucket_count, column_of, field_of, sorts,
};
use crate::StoreError;

const HOUR_MS: i64 = 3_600_000;
const DAY_MS: i64 = 86_400_000;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WidgetResult {
    pub title: String,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub width: &'static str,
    pub source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Data>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Data {
    Count(CountData),
    Chart(ChartData),
    Table(TableData),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CountData {
    pub metric: &'static str,
    pub unit: &'static str,
    /// `None` is "not reported": no run in the query reported it. Never 0.
    pub value: Option<i64>,
    /// Rows the query found.
    pub rows: i64,
    /// Of those, the rows that reported the number.
    pub reported: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Point {
    pub label: String,
    /// Start of the hour or day, for a chart over time.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start: Option<i64>,
    pub value: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ChartData {
    pub metric: &'static str,
    pub unit: &'static str,
    /// `field`, `hour` or `day`.
    pub group_by: &'static str,
    pub points: Vec<Point>,
    /// More groups exist than the chart's `limit` shows.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ColumnInfo {
    pub name: &'static str,
    pub kind: &'static str,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TableData {
    pub columns: Vec<ColumnInfo>,
    pub rows: Vec<Vec<Value>>,
}

enum Failure {
    /// The widget cannot be evaluated; the text says why.
    Widget(String),
    Store(StoreError),
}

impl From<rusqlite::Error> for Failure {
    fn from(err: rusqlite::Error) -> Self {
        Failure::Store(err.into())
    }
}

fn refuse<T>(text: impl Into<String>) -> Result<T, Failure> {
    Err(Failure::Widget(text.into()))
}

fn from_clause(source: Source) -> &'static str {
    match source {
        Source::Issues => {
            "issue i JOIN project p ON p.id = i.project_id
             JOIN \"column\" c ON c.id = i.column_id
             JOIN issue_type t ON t.id = i.type_id
             LEFT JOIN user u ON u.id = COALESCE(
                 (SELECT h.personal_of FROM human_team h WHERE h.user_id = i.assignee_id),
                 i.assignee_id)"
        }
        Source::Runs => {
            "run r JOIN project p ON p.id = r.project_id
             JOIN agent a ON a.id = r.agent_id
             JOIN user au ON au.id = a.user_id
             JOIN issue i ON i.id = r.issue_id"
        }
    }
}

fn id_sql(source: Source) -> &'static str {
    match source {
        Source::Issues => "i.id",
        Source::Runs => "r.id",
    }
}

/// `SUM(...)` of a metric, and the count of rows that have something to sum.
fn metric_sql(metric: Metric) -> (&'static str, &'static str) {
    match metric {
        Metric::Count => ("COUNT(*)", "COUNT(*)"),
        Metric::Cost => ("SUM(r.cost_micros)", "COUNT(r.cost_micros)"),
        Metric::Duration => ("SUM(r.duration_ms)", "COUNT(r.duration_ms)"),
        Metric::AvgDuration => (
            "CAST(ROUND(AVG(r.duration_ms)) AS INTEGER)",
            "COUNT(r.duration_ms)",
        ),
        Metric::InputTokens => ("SUM(r.input_tokens)", "COUNT(r.input_tokens)"),
        Metric::OutputTokens => ("SUM(r.output_tokens)", "COUNT(r.output_tokens)"),
    }
}

struct Built {
    /// `FROM ... WHERE ...`
    tail: String,
    params: Vec<Sql>,
}

fn text(value: &Scalar) -> Sql {
    match value {
        Scalar::Null => Sql::Null,
        Scalar::Text(text) => Sql::Text(text.clone()),
        Scalar::Number(number) => Sql::Integer(*number),
    }
}

fn marks(count: usize) -> String {
    vec!["?"; count].join(", ")
}

fn like_pattern(raw: &str) -> String {
    let mut pattern = String::from("%");
    for c in raw.chars() {
        if matches!(c, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

/// The condition of one filter, with its parameters pushed.
fn condition(filter: &Filter, source: Source, params: &mut Vec<Sql>) -> Result<String, Failure> {
    let Some(spec) = field_of(source, filter.field) else {
        return refuse(format!("unknown field `{}`", filter.field));
    };
    let first = filter.values.first();
    if spec.name == "label" && source == Source::Issues {
        return Ok(label_condition(filter, first, params));
    }
    let expr = spec.sql;
    let text_kind = spec.kind == Kind::Text;
    let nocase = if text_kind { " COLLATE NOCASE" } else { "" };
    Ok(match (filter.op, first) {
        (Op::Eq, Some(Scalar::Null)) => format!("{expr} IS NULL"),
        (Op::Ne, Some(Scalar::Null)) => format!("{expr} IS NOT NULL"),
        (Op::Eq, Some(value)) => {
            params.push(text(value));
            format!("{expr} = ?{nocase}")
        }
        // A run that reported no cost is "not equal to 5"; so is an unassigned issue.
        (Op::Ne, Some(value)) => {
            params.push(text(value));
            format!("{expr} IS NOT ?{nocase}")
        }
        (Op::In, _) => {
            params.extend(filter.values.iter().map(text));
            format!("{expr}{nocase} IN ({})", marks(filter.values.len()))
        }
        (Op::Contains, Some(Scalar::Text(raw))) => {
            params.push(Sql::Text(like_pattern(raw)));
            format!("{expr} LIKE ? ESCAPE '\\'")
        }
        (Op::Gt | Op::Ge | Op::Lt | Op::Le, Some(value)) => {
            params.push(text(value));
            let op = match filter.op {
                Op::Gt => ">",
                Op::Ge => ">=",
                Op::Lt => "<",
                _ => "<=",
            };
            format!("{expr} {op} ?")
        }
        _ => return refuse(format!("the condition on `{}` has no value", filter.field)),
    })
}

fn label_condition(filter: &Filter, first: Option<&Scalar>, params: &mut Vec<Sql>) -> String {
    const ANY: &str = "SELECT 1 FROM issue_label il JOIN label l ON l.id = il.label_id
                       WHERE il.issue_id = i.id";
    match (filter.op, first) {
        (Op::Eq, Some(Scalar::Null)) => format!("NOT EXISTS ({ANY})"),
        (Op::Ne, Some(Scalar::Null)) => format!("EXISTS ({ANY})"),
        (Op::Eq, Some(value)) => {
            params.push(text(value));
            format!("EXISTS ({ANY} AND l.name = ? COLLATE NOCASE)")
        }
        (Op::Ne, Some(value)) => {
            params.push(text(value));
            format!("NOT EXISTS ({ANY} AND l.name = ? COLLATE NOCASE)")
        }
        (Op::Contains, Some(Scalar::Text(raw))) => {
            params.push(Sql::Text(like_pattern(raw)));
            format!("EXISTS ({ANY} AND l.name LIKE ? ESCAPE '\\')")
        }
        _ => {
            params.extend(filter.values.iter().map(text));
            format!(
                "EXISTS ({ANY} AND l.name COLLATE NOCASE IN ({}))",
                marks(filter.values.len())
            )
        }
    }
}

/// A project named in a filter must exist: a typo is an error, not an empty
/// widget that looks like "nothing happened".
fn check_projects(conn: &Connection, filter: &Filter) -> Result<(), Failure> {
    if filter.field != "project" {
        return Ok(());
    }
    for value in &filter.values {
        if let Scalar::Text(key) = value {
            let known: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM project WHERE key = ?1 COLLATE NOCASE)",
                [key],
                |row| row.get(0),
            )?;
            if !known {
                return refuse(format!("there is no project `{key}`"));
            }
        }
    }
    Ok(())
}

/// Where the window starts, snapped to a bucket for a chart over time.
fn window_start(query: &Query, group: Option<Group>, now: i64) -> Option<i64> {
    let window = query.window?;
    let size = match group {
        Some(Group::Hour) => Some(HOUR_MS),
        Some(Group::Day) => Some(DAY_MS),
        _ => None,
    };
    if let Some(size) = size {
        let last = now.div_euclid(size);
        return Some((last - (bucket_count(window.last, size, now) - 1)) * size);
    }
    Some(match window.last {
        Last::Hours(n) => now - n * HOUR_MS,
        Last::Days(n) => now - n * DAY_MS,
        Last::Today => now - now.rem_euclid(DAY_MS),
    })
}

fn build(
    conn: &Connection,
    query: &Query,
    group: Option<Group>,
    now: i64,
    allowed: Option<&[String]>,
) -> Result<Built, Failure> {
    let source = query.source;
    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<Sql> = Vec::new();
    if let Some(keys) = allowed {
        if keys.is_empty() {
            clauses.push("0".into());
        } else {
            clauses.push(format!("p.key IN ({})", marks(keys.len())));
            params.extend(keys.iter().map(|key| Sql::Text(key.clone())));
        }
    }
    for filter in &query.filters {
        check_projects(conn, filter)?;
        clauses.push(condition(filter, source, &mut params)?);
    }
    if source == Source::Issues && !query.filters.iter().any(|f| f.field == "archived") {
        clauses.push("i.archived = 0".into());
    }
    if let (Some(window), Some(start)) = (query.window, window_start(query, group, now)) {
        let Some(spec) = field_of(source, window.field) else {
            return refuse(format!("unknown time field `{}`", window.field));
        };
        clauses.push(format!("{} >= ?", spec.sql));
        params.push(Sql::Integer(start));
    }
    let wher = if clauses.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", clauses.join(" AND "))
    };
    Ok(Built {
        tail: format!("FROM {}{wher}", from_clause(source)),
        params,
    })
}

fn count_widget(
    conn: &Connection,
    query: &Query,
    metric: Metric,
    now: i64,
    allowed: Option<&[String]>,
) -> Result<Data, Failure> {
    let built = build(conn, query, None, now, allowed)?;
    let (value, present) = metric_sql(metric);
    let (value, rows, reported): (Option<i64>, i64, i64) = conn.query_row(
        &format!("SELECT {value}, COUNT(*), {present} {}", built.tail),
        params_from_iter(built.params.iter()),
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    Ok(Data::Count(CountData {
        metric: metric.as_str(),
        unit: metric.unit(),
        // "Not reported" when nothing in the query reported the number.
        value: if metric == Metric::Count || reported > 0 {
            value
        } else {
            None
        },
        rows,
        reported,
    }))
}

fn day_label(start: i64) -> String {
    let days = start.div_euclid(DAY_MS);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

fn hour_label(start: i64) -> String {
    format!(
        "{}T{:02}:00:00Z",
        day_label(start),
        start.rem_euclid(DAY_MS) / HOUR_MS
    )
}

fn chart_widget(
    conn: &Connection,
    query: &Query,
    (metric, group, limit): (Metric, Group, i64),
    now: i64,
    allowed: Option<&[String]>,
) -> Result<Data, Failure> {
    let built = build(conn, query, Some(group), now, allowed)?;
    let (value, _) = metric_sql(metric);
    match group {
        Group::Field(name) => {
            let Some(spec) = field_of(query.source, name) else {
                return refuse(format!("unknown field `{name}`"));
            };
            let mut params = built.params;
            params.push(Sql::Integer(limit + 1));
            let mut stmt = conn.prepare(&format!(
                "SELECT {expr}, {value} {tail} GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT ?",
                expr = spec.sql,
                tail = built.tail
            ))?;
            let rows: Vec<(Option<String>, Option<i64>)> = stmt
                .query_map(params_from_iter(params.iter()), |row| {
                    let label: Option<Sql> = row.get(0)?;
                    let label = match label {
                        Some(Sql::Text(text)) => Some(text),
                        Some(Sql::Integer(number)) => Some(number.to_string()),
                        _ => None,
                    };
                    Ok((label, row.get(1)?))
                })?
                .collect::<Result<_, _>>()?;
            let cap = usize::try_from(limit).unwrap_or(usize::MAX);
            let truncated = rows.len() > cap;
            let points = rows
                .into_iter()
                .take(cap)
                .map(|(label, value)| Point {
                    label: label.unwrap_or_else(|| "(none)".into()),
                    start: None,
                    value,
                })
                .collect();
            Ok(Data::Chart(ChartData {
                metric: metric.as_str(),
                unit: metric.unit(),
                group_by: "field",
                points,
                truncated,
            }))
        }
        Group::Hour | Group::Day => {
            let Some(window) = query.window else {
                return refuse("a chart over time needs a window");
            };
            let Some(spec) = field_of(query.source, window.field) else {
                return refuse(format!("unknown time field `{}`", window.field));
            };
            let (size, label): (i64, fn(i64) -> String) = match group {
                Group::Hour => (HOUR_MS, hour_label),
                _ => (DAY_MS, day_label),
            };
            let mut stmt = conn.prepare(&format!(
                "SELECT {time} / {size}, {value} {tail} GROUP BY 1",
                time = spec.sql,
                tail = built.tail
            ))?;
            let found: std::collections::HashMap<i64, Option<i64>> = stmt
                .query_map(params_from_iter(built.params.iter()), |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<Result<_, _>>()?;
            let last = now.div_euclid(size);
            let first = last - (bucket_count(window.last, size, now) - 1);
            let empty = if metric == Metric::Count {
                Some(0)
            } else {
                None
            };
            let points = (first..=last)
                .map(|index| Point {
                    label: label(index * size),
                    start: Some(index * size),
                    value: found.get(&index).copied().unwrap_or(empty),
                })
                .collect();
            Ok(Data::Chart(ChartData {
                metric: metric.as_str(),
                unit: metric.unit(),
                group_by: if group == Group::Hour { "hour" } else { "day" },
                points,
                truncated: false,
            }))
        }
    }
}

fn cell(value: Sql, kind: ColumnKind, project: Option<&str>) -> Value {
    let plain = match value {
        Sql::Null => Value::Null,
        Sql::Integer(number) => json!(number),
        Sql::Real(number) => json!(number),
        Sql::Text(text) => json!(text),
        Sql::Blob(_) => Value::Null,
    };
    match (kind, plain) {
        (ColumnKind::Run, Value::Number(id)) => json!({ "id": id, "project": project }),
        (_, plain) => plain,
    }
}

fn table_widget(
    conn: &Connection,
    query: &Query,
    (names, sort_by, descending, limit): (&[&'static str], &'static str, bool, i64),
    now: i64,
    allowed: Option<&[String]>,
) -> Result<Data, Failure> {
    let built = build(conn, query, None, now, allowed)?;
    let source = query.source;
    let mut selected = Vec::new();
    for name in names {
        match column_of(source, name) {
            Some(column) => selected.push(column),
            None => return refuse(format!("unknown column `{name}`")),
        }
    }
    let Some((_, order)) = sorts(source).iter().find(|(name, _)| *name == sort_by) else {
        return refuse(format!("cannot sort by `{sort_by}`"));
    };
    let mut exprs: Vec<&str> = selected.iter().map(|c| c.sql).collect();
    // A run's link needs its project, which is the last value of the row.
    exprs.push("p.key");
    let direction = if descending { "DESC" } else { "ASC" };
    let mut params = built.params;
    params.push(Sql::Integer(limit));
    let mut stmt = conn.prepare(&format!(
        "SELECT {exprs} {tail} ORDER BY {order} {direction}, {id} DESC LIMIT ?",
        exprs = exprs.join(", "),
        tail = built.tail,
        id = id_sql(source)
    ))?;
    let width = selected.len();
    let rows = stmt
        .query_map(params_from_iter(params.iter()), |row| {
            let project: Option<String> = row.get(width)?;
            let mut cells = Vec::with_capacity(width);
            for (at, column) in selected.iter().enumerate() {
                cells.push(cell(row.get(at)?, column.kind, project.as_deref()));
            }
            Ok(cells)
        })?
        .collect::<Result<_, _>>()?;
    Ok(Data::Table(TableData {
        columns: selected
            .iter()
            .map(|c| ColumnInfo {
                name: c.name,
                kind: c.kind.as_str(),
            })
            .collect(),
        rows,
    }))
}

fn widget(
    conn: &Connection,
    widget: &Widget,
    now: i64,
    allowed: Option<&[String]>,
) -> Result<Data, Failure> {
    let query = &widget.query;
    match &widget.body {
        Body::Count { metric } => count_widget(conn, query, *metric, now, allowed),
        Body::Chart {
            metric,
            group,
            limit,
        } => chart_widget(conn, query, (*metric, *group, *limit), now, allowed),
        Body::Table {
            columns,
            sort_by,
            descending,
            limit,
        } => table_widget(
            conn,
            query,
            (columns, sort_by, *descending, *limit),
            now,
            allowed,
        ),
    }
}

/// Evaluates every widget as of `now`. `allowed` limits what the widgets see
/// to those projects (`None`: all, an empty list: none).
pub fn evaluate(
    conn: &Connection,
    definition: &Definition,
    now: i64,
    allowed: Option<&[String]>,
) -> Result<Vec<WidgetResult>, StoreError> {
    let mut results = Vec::with_capacity(definition.widgets.len());
    for w in &definition.widgets {
        let (data, error) = match widget(conn, w, now, allowed) {
            Ok(data) => (Some(data), None),
            Err(Failure::Widget(message)) => (None, Some(message)),
            Err(Failure::Store(err)) => return Err(err),
        };
        results.push(WidgetResult {
            title: w.title.clone(),
            kind: w.body.type_name(),
            width: w.width.as_str(),
            source: w.query.source.as_str(),
            data,
            error,
        });
    }
    Ok(results)
}
