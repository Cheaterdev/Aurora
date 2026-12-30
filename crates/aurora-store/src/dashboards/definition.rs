//! The definition of a dashboard: what it may say and how it is checked.
//!
//! A definition is JSON data. It names a source (`issues` or `runs`), filters
//! over a fixed list of fields, a time window and what to show: a number, a
//! bar chart or a table. Nothing in it is code or SQL: every field, operator,
//! metric and column is looked up in the tables below, and anything not in
//! them is an error that names where it is (`widgets[2].where[0].field`).
//!
//! ```text
//! definition := { "name": slug, "title": text, "description"?: text,
//!                 "widgets": [widget, ...] }                     (1 to 24)
//! widget     := { "title": text, "type": "count" | "chart" | "table",
//!                 "width"?: "third" | "half" | "full",
//!                 "source": "issues" | "runs",
//!                 "where"?: [{ "field": F, "op": OP, "value": V }, ...],   (at most 8)
//!                 "window"?: { "field": TIME_FIELD, "last": "36h" | "14d" | "today" },
//!                 ...the keys of its type }
//! count      := { "metric"?: M }
//! chart      := { "metric"?: M, "group_by": G, "limit"?: 1..=25 }
//! table      := { "columns": [C, ...], "sort"?: { "by": S, "order"?: "asc" | "desc" },
//!                 "limit"?: 1..=50 }
//! ```
//!
//! `runs` always needs a `window`, so a query reads a bounded part of a table
//! that grows without end. A chart that groups by `hour` or `day` buckets the
//! window's time field and shows every bucket of the window, empty ones too.

use serde_json::{Map, Value};

use super::{MAX_NAME_CHARS, MAX_TITLE_CHARS};

pub const MAX_WIDGETS: usize = 24;
pub const MAX_FILTERS: usize = 8;
pub const MAX_IN_VALUES: usize = 20;
pub const MAX_CHART_LIMIT: i64 = 25;
pub const MAX_TABLE_LIMIT: i64 = 50;
pub const MAX_TABLE_COLUMNS: usize = 10;
const MAX_TEXT_VALUE: usize = 200;
const MAX_DESCRIPTION_CHARS: usize = 500;
/// How many problems one check reports.
const MAX_ERRORS: usize = 20;
pub const MAX_WINDOW_DAYS: i64 = 400;
pub const MAX_HOUR_BUCKETS: i64 = 168;
pub const MAX_DAY_BUCKETS: i64 = 90;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Issues,
    Runs,
}

impl Source {
    pub fn as_str(self) -> &'static str {
        match self {
            Source::Issues => "issues",
            Source::Runs => "runs",
        }
    }

    fn parse(text: &str) -> Option<Source> {
        match text {
            "issues" => Some(Source::Issues),
            "runs" => Some(Source::Runs),
            _ => None,
        }
    }
}

/// What a field holds, which decides the operators and values it accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Text,
    /// A fixed list of words, so a typo is an error and not an empty chart.
    Words(&'static [&'static str]),
    Number,
    Bool,
    /// Milliseconds since the epoch.
    Time,
}

pub struct Field {
    pub name: &'static str,
    pub kind: Kind,
    /// The SQL expression, over the aliases of [`super::eval`]'s `FROM`.
    pub sql: &'static str,
    /// May be used to group a chart.
    pub groupable: bool,
}

const STATE_TYPES: &[&str] = &[
    "idea",
    "proposal",
    "backlog",
    "unstarted",
    "started",
    "completed",
    "canceled",
];
const PRIORITIES: &[&str] = &["urgent", "high", "medium", "low"];
const RUN_STATUSES: &[&str] = &[
    "queued",
    "starting",
    "running",
    "succeeded",
    "failed",
    "interrupted",
    "canceled",
];
const OUTCOMES: &[&str] = &[
    "finished",
    "failed",
    "interrupted",
    "stopped_by_budget",
    "limit_hit",
    "canceled",
];
const REASONS: &[&str] = &["assigned", "mentioned", "manual"];

/// How a run ended, in the words of the built-in dashboard; `NULL` while it
/// has not ended.
pub const OUTCOME_SQL: &str = "CASE WHEN r.finished IS NULL THEN NULL
      WHEN r.limit_hit = 1 THEN 'limit_hit'
      WHEN r.status = 'succeeded' THEN 'finished'
      WHEN r.status = 'failed' THEN 'failed'
      WHEN r.status = 'interrupted' THEN 'interrupted'
      WHEN r.budget_stop IS NOT NULL THEN 'stopped_by_budget'
      ELSE 'canceled' END";

const fn field(name: &'static str, kind: Kind, sql: &'static str, groupable: bool) -> Field {
    Field {
        name,
        kind,
        sql,
        groupable,
    }
}

pub const ISSUE_FIELDS: &[Field] = &[
    field("project", Kind::Text, "p.key", true),
    field("state_type", Kind::Words(STATE_TYPES), "c.state_type", true),
    field("column", Kind::Text, "c.name", true),
    field("type", Kind::Text, "t.name", true),
    field("priority", Kind::Words(PRIORITIES), "i.priority", true),
    field("assignee", Kind::Text, "u.name", true),
    field("archived", Kind::Bool, "i.archived", false),
    field("title", Kind::Text, "i.title", false),
    // Answered by a sub-query, see `eval`; the SQL is not used.
    field("label", Kind::Text, "", false),
    field("created", Kind::Time, "i.created", false),
    field("updated", Kind::Time, "i.updated", false),
];

pub const RUN_FIELDS: &[Field] = &[
    field("project", Kind::Text, "p.key", true),
    field("agent", Kind::Text, "au.name", true),
    field("status", Kind::Words(RUN_STATUSES), "r.status", true),
    field("outcome", Kind::Words(OUTCOMES), OUTCOME_SQL, true),
    field("reason", Kind::Words(REASONS), "r.reason", true),
    field("cost", Kind::Number, "r.cost_micros", false),
    field("duration", Kind::Number, "r.duration_ms", false),
    field("input_tokens", Kind::Number, "r.input_tokens", false),
    field("output_tokens", Kind::Number, "r.output_tokens", false),
    field("created", Kind::Time, "r.created", false),
    field("started", Kind::Time, "r.started", false),
    field("finished", Kind::Time, "r.finished", false),
];

pub fn fields(source: Source) -> &'static [Field] {
    match source {
        Source::Issues => ISSUE_FIELDS,
        Source::Runs => RUN_FIELDS,
    }
}

pub fn field_of(source: Source, name: &str) -> Option<&'static Field> {
    fields(source).iter().find(|f| f.name == name)
}

fn field_names(source: Source, keep: impl Fn(&Field) -> bool) -> String {
    fields(source)
        .iter()
        .filter(|f| keep(f))
        .map(|f| f.name)
        .collect::<Vec<_>>()
        .join(", ")
}

/// What a count or a chart adds up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    Count,
    /// Sum of the reported costs; "not reported" when no run reported one.
    Cost,
    Duration,
    AvgDuration,
    InputTokens,
    OutputTokens,
}

impl Metric {
    pub fn as_str(self) -> &'static str {
        match self {
            Metric::Count => "count",
            Metric::Cost => "cost",
            Metric::Duration => "duration",
            Metric::AvgDuration => "avg_duration",
            Metric::InputTokens => "input_tokens",
            Metric::OutputTokens => "output_tokens",
        }
    }

    /// The unit of the value, as the data says it.
    pub fn unit(self) -> &'static str {
        match self {
            Metric::Count => "count",
            Metric::Cost => "usd_micros",
            Metric::Duration | Metric::AvgDuration => "ms",
            Metric::InputTokens | Metric::OutputTokens => "tokens",
        }
    }
}

const ISSUE_METRICS: &[Metric] = &[Metric::Count];
const RUN_METRICS: &[Metric] = &[
    Metric::Count,
    Metric::Cost,
    Metric::Duration,
    Metric::AvgDuration,
    Metric::InputTokens,
    Metric::OutputTokens,
];

fn metrics(source: Source) -> &'static [Metric] {
    match source {
        Source::Issues => ISSUE_METRICS,
        Source::Runs => RUN_METRICS,
    }
}

/// A column of a table widget: its name, what it holds (for formatting) and
/// the SQL of its value.
pub struct Column {
    pub name: &'static str,
    pub kind: ColumnKind,
    pub sql: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnKind {
    Text,
    Number,
    Time,
    Duration,
    Cost,
    /// `KEY-n`, which the page links.
    Issue,
    /// `{ "id": n, "project": KEY }`, which the page links.
    Run,
}

impl ColumnKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ColumnKind::Text => "text",
            ColumnKind::Number => "number",
            ColumnKind::Time => "time",
            ColumnKind::Duration => "duration",
            ColumnKind::Cost => "cost",
            ColumnKind::Issue => "issue",
            ColumnKind::Run => "run",
        }
    }
}

const fn column(name: &'static str, kind: ColumnKind, sql: &'static str) -> Column {
    Column { name, kind, sql }
}

pub const ISSUE_COLUMNS: &[Column] = &[
    column("issue", ColumnKind::Issue, "p.key || '-' || i.number"),
    column("title", ColumnKind::Text, "i.title"),
    column("project", ColumnKind::Text, "p.key"),
    column("state", ColumnKind::Text, "c.name"),
    column("state_type", ColumnKind::Text, "c.state_type"),
    column("type", ColumnKind::Text, "t.name"),
    column("priority", ColumnKind::Text, "i.priority"),
    column("assignee", ColumnKind::Text, "u.name"),
    column("created", ColumnKind::Time, "i.created"),
    column("updated", ColumnKind::Time, "i.updated"),
];

pub const RUN_COLUMNS: &[Column] = &[
    // Both cells of a run need the project; `eval` builds the object.
    column("run", ColumnKind::Run, "r.id"),
    column("issue", ColumnKind::Issue, "p.key || '-' || i.number"),
    column("title", ColumnKind::Text, "i.title"),
    column("project", ColumnKind::Text, "p.key"),
    column("agent", ColumnKind::Text, "au.name"),
    column("status", ColumnKind::Text, "r.status"),
    column("outcome", ColumnKind::Text, OUTCOME_SQL),
    column("created", ColumnKind::Time, "r.created"),
    column("started", ColumnKind::Time, "r.started"),
    column("finished", ColumnKind::Time, "r.finished"),
    column("duration", ColumnKind::Duration, "r.duration_ms"),
    column("cost", ColumnKind::Cost, "r.cost_micros"),
    column("input_tokens", ColumnKind::Number, "r.input_tokens"),
    column("output_tokens", ColumnKind::Number, "r.output_tokens"),
];

pub fn columns(source: Source) -> &'static [Column] {
    match source {
        Source::Issues => ISSUE_COLUMNS,
        Source::Runs => RUN_COLUMNS,
    }
}

pub fn column_of(source: Source, name: &str) -> Option<&'static Column> {
    columns(source).iter().find(|c| c.name == name)
}

/// What a table may be sorted by, and the SQL of it.
pub const ISSUE_SORTS: &[(&str, &str)] = &[
    ("created", "i.created"),
    ("updated", "i.updated"),
    ("title", "i.title COLLATE NOCASE"),
    ("project", "p.key"),
];

pub const RUN_SORTS: &[(&str, &str)] = &[
    ("created", "r.created"),
    ("started", "r.started"),
    ("finished", "r.finished"),
    ("duration", "r.duration_ms"),
    ("cost", "r.cost_micros"),
    ("agent", "au.name COLLATE NOCASE"),
];

pub fn sorts(source: Source) -> &'static [(&'static str, &'static str)] {
    match source {
        Source::Issues => ISSUE_SORTS,
        Source::Runs => RUN_SORTS,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Op {
    Eq,
    Ne,
    In,
    Contains,
    Gt,
    Ge,
    Lt,
    Le,
}

impl Op {
    fn parse(text: &str) -> Option<Op> {
        Some(match text {
            "eq" => Op::Eq,
            "ne" => Op::Ne,
            "in" => Op::In,
            "contains" => Op::Contains,
            "gt" => Op::Gt,
            "ge" => Op::Ge,
            "lt" => Op::Lt,
            "le" => Op::Le,
            _ => return None,
        })
    }

    /// The operators a kind of field takes.
    fn allowed(kind: Kind) -> &'static [&'static str] {
        match kind {
            Kind::Text => &["eq", "ne", "in", "contains"],
            Kind::Words(_) => &["eq", "ne", "in"],
            Kind::Bool => &["eq"],
            Kind::Number | Kind::Time => &["eq", "ne", "gt", "ge", "lt", "le"],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scalar {
    Null,
    Text(String),
    Number(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Filter {
    pub field: &'static str,
    pub op: Op,
    /// One value, except for `in`.
    pub values: Vec<Scalar>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Last {
    Hours(i64),
    Days(i64),
    Today,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Window {
    pub field: &'static str,
    pub last: Last,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub source: Source,
    pub filters: Vec<Filter>,
    pub window: Option<Window>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Field(&'static str),
    Hour,
    Day,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Body {
    Count {
        metric: Metric,
    },
    Chart {
        metric: Metric,
        group: Group,
        limit: i64,
    },
    Table {
        columns: Vec<&'static str>,
        sort_by: &'static str,
        descending: bool,
        limit: i64,
    },
}

impl Body {
    pub fn type_name(&self) -> &'static str {
        match self {
            Body::Count { .. } => "count",
            Body::Chart { .. } => "chart",
            Body::Table { .. } => "table",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Width {
    Third,
    Half,
    Full,
}

impl Width {
    pub fn as_str(self) -> &'static str {
        match self {
            Width::Third => "third",
            Width::Half => "half",
            Width::Full => "full",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Widget {
    pub title: String,
    pub width: Width,
    pub query: Query,
    pub body: Body,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    pub name: String,
    pub title: String,
    pub description: String,
    pub widgets: Vec<Widget>,
}

// ---- parsing ----

struct Problems(Vec<String>);

impl Problems {
    fn add(&mut self, path: &str, message: impl std::fmt::Display) {
        if self.0.len() < MAX_ERRORS {
            self.0.push(format!("{path}: {message}"));
        } else if self.0.len() == MAX_ERRORS {
            self.0
                .push("more problems follow once these are fixed".into());
        }
    }
}

/// The object at `path`, with a problem for any key not in `known`.
fn object<'a>(
    value: &'a Value,
    path: &str,
    known: &[&str],
    problems: &mut Problems,
) -> Option<&'a Map<String, Value>> {
    let Some(map) = value.as_object() else {
        problems.add(path, "must be an object");
        return None;
    };
    for key in map.keys() {
        if !known.contains(&key.as_str()) {
            problems.add(
                &format!("{path}.{key}"),
                format!("unknown key (known: {})", known.join(", ")),
            );
        }
    }
    Some(map)
}

fn text<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    path: &str,
    max: usize,
    problems: &mut Problems,
) -> Option<&'a str> {
    let here = format!("{path}.{key}");
    let Some(value) = map.get(key) else {
        problems.add(&here, "is required");
        return None;
    };
    let Some(text) = value.as_str() else {
        problems.add(&here, "must be text");
        return None;
    };
    let chars = text.trim().chars().count();
    if chars == 0 || chars > max {
        problems.add(&here, format!("must be 1 to {max} characters"));
        return None;
    }
    Some(text.trim())
}

fn word<'a>(
    map: &'a Map<String, Value>,
    key: &str,
    path: &str,
    problems: &mut Problems,
) -> Option<&'a str> {
    let here = format!("{path}.{key}");
    match map.get(key) {
        None => {
            problems.add(&here, "is required");
            None
        }
        Some(Value::String(word)) => Some(word),
        Some(_) => {
            problems.add(&here, "must be text");
            None
        }
    }
}

/// A dashboard or widget name: lowercase words joined by single dashes.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= MAX_NAME_CHARS
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Checks a definition and reads it. On failure: every problem found (at most
/// 20), each starting with where it is.
pub fn parse(value: &Value) -> Result<Definition, Vec<String>> {
    let mut problems = Problems(Vec::new());
    let parsed = parse_definition(value, &mut problems);
    match parsed {
        Some(definition) if problems.0.is_empty() => Ok(definition),
        _ => {
            if problems.0.is_empty() {
                problems.0.push("the definition is not valid".into());
            }
            Err(problems.0)
        }
    }
}

fn parse_definition(value: &Value, problems: &mut Problems) -> Option<Definition> {
    let map = object(
        value,
        "definition",
        &["name", "title", "description", "widgets"],
        problems,
    )?;
    let name = text(map, "name", "definition", MAX_NAME_CHARS, problems);
    if let Some(name) = name
        && !valid_name(name)
    {
        problems.add(
            "definition.name",
            "must be lowercase letters, digits and single dashes, for example `agent-load`",
        );
    } else if name == Some("validate") {
        // `POST /dashboards/validate` is the dry run, so that path is taken.
        problems.add("definition.name", "`validate` is reserved");
    }
    let title = text(map, "title", "definition", MAX_TITLE_CHARS, problems);
    let description = match map.get("description") {
        None => Some(""),
        Some(Value::String(d)) if d.chars().count() <= MAX_DESCRIPTION_CHARS => Some(d.trim()),
        Some(_) => {
            problems.add(
                "definition.description",
                format!("must be text of at most {MAX_DESCRIPTION_CHARS} characters"),
            );
            None
        }
    };
    let mut widgets = Vec::new();
    match map.get("widgets") {
        None => problems.add("definition.widgets", "is required"),
        Some(Value::Array(list)) => {
            if list.is_empty() || list.len() > MAX_WIDGETS {
                problems.add(
                    "definition.widgets",
                    format!("must list 1 to {MAX_WIDGETS} widgets"),
                );
            }
            for (index, item) in list.iter().take(MAX_WIDGETS).enumerate() {
                if let Some(widget) = parse_widget(item, &format!("widgets[{index}]"), problems) {
                    widgets.push(widget);
                }
            }
        }
        Some(_) => problems.add("definition.widgets", "must be a list"),
    }
    Some(Definition {
        name: name?.to_string(),
        title: title?.to_string(),
        description: description?.to_string(),
        widgets,
    })
}

const COMMON_KEYS: &[&str] = &["title", "type", "width", "source", "where", "window"];

fn keys_of(extra: &[&'static str]) -> Vec<&'static str> {
    COMMON_KEYS.iter().chain(extra).copied().collect()
}

fn parse_widget(value: &Value, path: &str, problems: &mut Problems) -> Option<Widget> {
    let kind = value.get("type").and_then(Value::as_str);
    let extra: &[&'static str] = match kind {
        Some("count") => &["metric"],
        Some("chart") => &["metric", "group_by", "limit"],
        Some("table") => &["columns", "sort", "limit"],
        _ => &[],
    };
    let map = object(value, path, &keys_of(extra), problems)?;
    let title = text(map, "title", path, MAX_TITLE_CHARS, problems);
    let width = match map.get("width").map(Value::as_str) {
        None => None,
        Some(Some("third")) => Some(Width::Third),
        Some(Some("half")) => Some(Width::Half),
        Some(Some("full")) => Some(Width::Full),
        Some(_) => {
            problems.add(
                &format!("{path}.width"),
                "must be \"third\", \"half\" or \"full\"",
            );
            None
        }
    };
    let source = match word(map, "source", path, problems) {
        Some(name) => {
            let source = Source::parse(name);
            if source.is_none() {
                problems.add(
                    &format!("{path}.source"),
                    format!("unknown source `{name}` (known: issues, runs)"),
                );
            }
            source
        }
        None => None,
    };
    if kind.is_none() {
        problems.add(
            &format!("{path}.type"),
            "must be \"count\", \"chart\" or \"table\"",
        );
    } else if extra.is_empty() {
        problems.add(
            &format!("{path}.type"),
            format!(
                "unknown type `{}` (known: count, chart, table)",
                kind.unwrap_or_default()
            ),
        );
    }
    let source = source?;
    let filters = parse_filters(map, source, path, problems);
    let window = parse_window(map, source, path, problems);
    if source == Source::Runs && map.get("window").is_none() {
        problems.add(
            &format!("{path}.window"),
            "is required for runs, so the query reads a bounded part of the table, \
             for example {\"field\": \"finished\", \"last\": \"7d\"}",
        );
    }
    let body = match kind? {
        "count" => Some(Body::Count {
            metric: parse_metric(map, source, path, problems)?,
        }),
        "chart" => parse_chart(map, source, window, path, problems),
        "table" => parse_table(map, source, path, problems),
        _ => None,
    }?;
    Some(Widget {
        title: title?.to_string(),
        width: width.unwrap_or(match body {
            Body::Count { .. } => Width::Third,
            Body::Chart { .. } => Width::Half,
            Body::Table { .. } => Width::Full,
        }),
        query: Query {
            source,
            filters: filters?,
            window,
        },
        body,
    })
}

fn parse_metric(
    map: &Map<String, Value>,
    source: Source,
    path: &str,
    problems: &mut Problems,
) -> Option<Metric> {
    let allowed = metrics(source);
    let here = format!("{path}.metric");
    let name = match map.get("metric") {
        None => return Some(Metric::Count),
        Some(Value::String(name)) => name.as_str(),
        Some(_) => {
            problems.add(&here, "must be text");
            return None;
        }
    };
    match allowed.iter().find(|m| m.as_str() == name) {
        Some(metric) => Some(*metric),
        None => {
            let known: Vec<&str> = allowed.iter().map(|m| m.as_str()).collect();
            problems.add(
                &here,
                format!(
                    "unknown metric `{name}` for {} (known: {})",
                    source.as_str(),
                    known.join(", ")
                ),
            );
            None
        }
    }
}

fn parse_filters(
    map: &Map<String, Value>,
    source: Source,
    path: &str,
    problems: &mut Problems,
) -> Option<Vec<Filter>> {
    let here = format!("{path}.where");
    let list = match map.get("where") {
        None => return Some(Vec::new()),
        Some(Value::Array(list)) => list,
        Some(_) => {
            problems.add(&here, "must be a list");
            return None;
        }
    };
    if list.len() > MAX_FILTERS {
        problems.add(&here, format!("may have at most {MAX_FILTERS} conditions"));
        return None;
    }
    let mut filters = Vec::new();
    let mut whole = true;
    for (index, item) in list.iter().enumerate() {
        match parse_filter(item, source, &format!("{here}[{index}]"), problems) {
            Some(filter) => filters.push(filter),
            None => whole = false,
        }
    }
    whole.then_some(filters)
}

fn parse_filter(
    value: &Value,
    source: Source,
    path: &str,
    problems: &mut Problems,
) -> Option<Filter> {
    let map = object(value, path, &["field", "op", "value"], problems)?;
    let name = word(map, "field", path, problems)?;
    let Some(spec) = field_of(source, name) else {
        problems.add(
            &format!("{path}.field"),
            format!(
                "unknown field `{name}` for {} (known: {})",
                source.as_str(),
                field_names(source, |_| true)
            ),
        );
        return None;
    };
    let op_name = word(map, "op", path, problems)?;
    let op = Op::parse(op_name).filter(|_| Op::allowed(spec.kind).contains(&op_name));
    let Some(op) = op else {
        problems.add(
            &format!("{path}.op"),
            format!(
                "`{op_name}` does not apply to `{name}` (use: {})",
                Op::allowed(spec.kind).join(", ")
            ),
        );
        return None;
    };
    let given = match map.get("value") {
        Some(value) => value,
        None => {
            problems.add(&format!("{path}.value"), "is required");
            return None;
        }
    };
    let here = format!("{path}.value");
    let values = if op == Op::In {
        let Some(list) = given.as_array() else {
            problems.add(&here, "must be a list for `in`");
            return None;
        };
        if list.is_empty() || list.len() > MAX_IN_VALUES {
            problems.add(&here, format!("must list 1 to {MAX_IN_VALUES} values"));
            return None;
        }
        let mut values = Vec::new();
        for item in list {
            values.push(scalar(item, spec, false, &here, problems)?);
        }
        values
    } else {
        // `null` means "none": an unassigned issue, a run that reported no cost.
        let nullable = matches!(op, Op::Eq | Op::Ne);
        vec![scalar(given, spec, nullable, &here, problems)?]
    };
    Some(Filter {
        field: spec.name,
        op,
        values,
    })
}

fn scalar(
    value: &Value,
    spec: &Field,
    nullable: bool,
    path: &str,
    problems: &mut Problems,
) -> Option<Scalar> {
    if value.is_null() {
        if nullable && spec.kind != Kind::Bool {
            return Some(Scalar::Null);
        }
        problems.add(path, "must not be null here");
        return None;
    }
    match spec.kind {
        Kind::Text => match value.as_str() {
            Some(text) if text.chars().count() <= MAX_TEXT_VALUE => {
                Some(Scalar::Text(text.to_string()))
            }
            _ => {
                problems.add(
                    path,
                    format!("must be text of at most {MAX_TEXT_VALUE} characters"),
                );
                None
            }
        },
        Kind::Words(words) => match value.as_str() {
            Some(text) if words.contains(&text) => Some(Scalar::Text(text.to_string())),
            _ => {
                problems.add(
                    path,
                    format!("`{}` takes one of: {}", spec.name, words.join(", ")),
                );
                None
            }
        },
        Kind::Number | Kind::Time => match value.as_i64() {
            Some(number) if number >= 0 => Some(Scalar::Number(number)),
            _ => {
                problems.add(path, "must be a whole number, 0 or more");
                None
            }
        },
        Kind::Bool => match value.as_bool() {
            Some(flag) => Some(Scalar::Number(i64::from(flag))),
            None => {
                problems.add(path, "must be true or false");
                None
            }
        },
    }
}

fn parse_window(
    map: &Map<String, Value>,
    source: Source,
    path: &str,
    problems: &mut Problems,
) -> Option<Window> {
    let here = format!("{path}.window");
    let value = map.get("window")?;
    let window = object(value, &here, &["field", "last"], problems)?;
    let name = word(window, "field", &here, problems)?;
    let spec = field_of(source, name).filter(|f| f.kind == Kind::Time);
    let Some(spec) = spec else {
        problems.add(
            &format!("{here}.field"),
            format!(
                "`{name}` is not a time field of {} (use: {})",
                source.as_str(),
                field_names(source, |f| f.kind == Kind::Time)
            ),
        );
        return None;
    };
    let last_text = word(window, "last", &here, problems)?;
    let bad = |problems: &mut Problems| {
        problems.add(
            &format!("{here}.last"),
            format!(
                "must be \"today\" or a number of hours or days such as \"36h\" or \"14d\" \
                 (at most {MAX_WINDOW_DAYS} days)"
            ),
        );
        None
    };
    let last = if last_text == "today" {
        Last::Today
    } else {
        let (digits, unit) = last_text.split_at(last_text.len().saturating_sub(1));
        let Some(count) = digits.parse::<i64>().ok().filter(|n| *n >= 1) else {
            return bad(problems);
        };
        match unit {
            "h" if count <= MAX_WINDOW_DAYS * 24 => Last::Hours(count),
            "d" if count <= MAX_WINDOW_DAYS => Last::Days(count),
            _ => return bad(problems),
        }
    };
    Some(Window {
        field: spec.name,
        last,
    })
}

fn parse_chart(
    map: &Map<String, Value>,
    source: Source,
    window: Option<Window>,
    path: &str,
    problems: &mut Problems,
) -> Option<Body> {
    let metric = parse_metric(map, source, path, problems);
    let here = format!("{path}.group_by");
    let group = match word(map, "group_by", path, problems) {
        Some("hour") | Some("day") if window.is_none() => {
            problems.add(&here, "grouping by time needs a `window`");
            None
        }
        Some("hour") => window.and_then(|w| bucket_group(w, Group::Hour, &here, problems)),
        Some("day") => window.and_then(|w| bucket_group(w, Group::Day, &here, problems)),
        Some(name) => match field_of(source, name).filter(|f| f.groupable) {
            Some(spec) => Some(Group::Field(spec.name)),
            None => {
                problems.add(
                    &here,
                    format!(
                        "cannot group {} by `{name}` (use: hour, day, {})",
                        source.as_str(),
                        field_names(source, |f| f.groupable)
                    ),
                );
                None
            }
        },
        None => None,
    };
    let limit = match map.get("limit") {
        None => Some(10),
        Some(value) => match value.as_i64().filter(|n| (1..=MAX_CHART_LIMIT).contains(n)) {
            Some(limit) => Some(limit),
            None => {
                problems.add(
                    &format!("{path}.limit"),
                    format!("must be 1 to {MAX_CHART_LIMIT}"),
                );
                None
            }
        },
    };
    Some(Body::Chart {
        metric: metric?,
        group: group?,
        limit: limit?,
    })
}

/// How many buckets the window holds, for a chart over time.
pub fn bucket_count(last: Last, size_ms: i64, now: i64) -> i64 {
    let span = match last {
        Last::Hours(n) => n * 3_600_000,
        Last::Days(n) => n * 86_400_000,
        Last::Today => now.rem_euclid(86_400_000) + 1,
    };
    (span + size_ms - 1) / size_ms
}

fn bucket_group(
    window: Window,
    group: Group,
    path: &str,
    problems: &mut Problems,
) -> Option<Group> {
    let (size, limit, unit) = match group {
        Group::Hour => (3_600_000, MAX_HOUR_BUCKETS, "hour"),
        _ => (86_400_000, MAX_DAY_BUCKETS, "day"),
    };
    // `today` is the longest at the end of the day: 24 hourly buckets.
    let most = match window.last {
        Last::Today => bucket_count(Last::Hours(24), size, 0),
        last => bucket_count(last, size, 0),
    };
    if most > limit {
        problems.add(
            path,
            format!("a chart by {unit} shows at most {limit} {unit}s; shorten the window"),
        );
        return None;
    }
    Some(group)
}

fn parse_table(
    map: &Map<String, Value>,
    source: Source,
    path: &str,
    problems: &mut Problems,
) -> Option<Body> {
    let here = format!("{path}.columns");
    let chosen = match map.get("columns") {
        None => {
            problems.add(&here, "is required");
            None
        }
        Some(Value::Array(list)) if !list.is_empty() && list.len() <= MAX_TABLE_COLUMNS => {
            let mut names: Vec<&'static str> = Vec::new();
            let mut whole = true;
            for (index, item) in list.iter().enumerate() {
                let spot = format!("{here}[{index}]");
                match item.as_str().and_then(|name| column_of(source, name)) {
                    Some(column) if names.contains(&column.name) => {
                        problems.add(&spot, format!("`{}` is listed twice", column.name));
                        whole = false;
                    }
                    Some(column) => names.push(column.name),
                    None => {
                        let known: Vec<&str> = columns(source).iter().map(|c| c.name).collect();
                        problems.add(
                            &spot,
                            format!(
                                "unknown column {item} for {} (known: {})",
                                source.as_str(),
                                known.join(", ")
                            ),
                        );
                        whole = false;
                    }
                }
            }
            whole.then_some(names)
        }
        Some(_) => {
            problems.add(
                &here,
                format!("must list 1 to {MAX_TABLE_COLUMNS} column names"),
            );
            None
        }
    };
    let (sort_by, descending) = parse_sort(map, source, path, problems);
    let limit = match map.get("limit") {
        None => Some(10),
        Some(value) => match value.as_i64().filter(|n| (1..=MAX_TABLE_LIMIT).contains(n)) {
            Some(limit) => Some(limit),
            None => {
                problems.add(
                    &format!("{path}.limit"),
                    format!("must be 1 to {MAX_TABLE_LIMIT}"),
                );
                None
            }
        },
    };
    Some(Body::Table {
        columns: chosen?,
        sort_by: sort_by?,
        descending,
        limit: limit?,
    })
}

fn parse_sort(
    map: &Map<String, Value>,
    source: Source,
    path: &str,
    problems: &mut Problems,
) -> (Option<&'static str>, bool) {
    let default = match source {
        Source::Issues => "updated",
        Source::Runs => "created",
    };
    let here = format!("{path}.sort");
    let Some(value) = map.get("sort") else {
        return (Some(default), true);
    };
    let Some(sort) = object(value, &here, &["by", "order"], problems) else {
        return (None, true);
    };
    let known = sorts(source);
    let by = match word(sort, "by", &here, problems) {
        Some(name) => match known.iter().find(|(known, _)| *known == name) {
            Some((name, _)) => Some(*name),
            None => {
                let names: Vec<&str> = known.iter().map(|(n, _)| *n).collect();
                problems.add(
                    &format!("{here}.by"),
                    format!("cannot sort by `{name}` (use: {})", names.join(", ")),
                );
                None
            }
        },
        None => None,
    };
    let descending = match sort.get("order").map(Value::as_str) {
        None | Some(Some("desc")) => true,
        Some(Some("asc")) => false,
        Some(_) => {
            problems.add(&format!("{here}.order"), "must be \"asc\" or \"desc\"");
            true
        }
    };
    (by, descending)
}
