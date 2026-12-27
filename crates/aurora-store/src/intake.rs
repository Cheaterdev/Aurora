//! The intake gate: only ready cards enter the working list, whoever or
//! whatever made the card.
//!
//! Off by default (no row means no gate). When a project turns it on:
//!
//! * new cards of the routed creators (people by default, agents optionally)
//!   land in the wanted column, whatever column was asked for;
//! * a card enters a column of the unstarted or started kind from outside
//!   those two kinds only when it passes the readiness checks of its issue type;
//! * only the triage agent moves a card out of the wanted column. A person may
//!   park it, but moving it into the working list is a skip of triage;
//! * a person may skip the gate by giving a reason, which is recorded.
//!
//! Passes, skips and refusals are events written with the move (or, for a
//! refusal, in the transaction that decided it).
//!
//! The rule is also the execution gate [`IntakeReadiness`], so asking all gates
//! about a move explains a readiness refusal.

use std::collections::{BTreeMap, HashMap};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::gates::{self, Block, Lasting, Lift, Mover, Operation, Owner, Subject, Verdict};
use crate::issues::{self, IssueDetail, present};
use crate::projects::{self, Project, StateType, emit, get_project, invalid, not_found};

pub const WANTED_COLUMN_NAME: &str = "Wanted";
pub const MAX_REASON_CHARS: usize = 1000;
pub const MAX_STUCK_MINUTES: i64 = 525_600;
const DEFAULT_STUCK_MINUTES: i64 = 1440;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Check {
    Goal,
    DoneWhen,
    Type,
    SizeLabel,
    LinksReviewed,
    NoOpenQuestion,
    NotDuplicate,
    PlanPlace,
    DecisionMarked,
}

impl Check {
    pub const ALL: [Check; 9] = [
        Check::Goal,
        Check::DoneWhen,
        Check::Type,
        Check::SizeLabel,
        Check::LinksReviewed,
        Check::NoOpenQuestion,
        Check::NotDuplicate,
        Check::PlanPlace,
        Check::DecisionMarked,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Check::Goal => "goal",
            Check::DoneWhen => "done_when",
            Check::Type => "type",
            Check::SizeLabel => "size_label",
            Check::LinksReviewed => "links_reviewed",
            Check::NoOpenQuestion => "no_open_question",
            Check::NotDuplicate => "not_duplicate",
            Check::PlanPlace => "plan_place",
            Check::DecisionMarked => "decision_marked",
        }
    }

    /// What the card needs in order to pass.
    pub fn requirement(self) -> &'static str {
        match self {
            Check::Goal => "a \"Goal:\" line or section in the description",
            Check::DoneWhen => "a \"Done when:\" line or section in the description",
            Check::Type => "an issue type",
            Check::SizeLabel => "a size label such as size-S",
            Check::LinksReviewed => "its blockers and links marked as reviewed since they changed",
            Check::NoOpenQuestion => "no open question",
            Check::NotDuplicate => "not linked as a duplicate of another card",
            Check::PlanPlace => "a blocking or related link, or a reason why it stands alone",
            Check::DecisionMarked => {
                "a card titled \"Decision: ...\" carries the decision label or type"
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Settings {
    pub enabled: bool,
    pub wanted_column_id: Option<i64>,
    pub route_people: bool,
    pub route_agents: bool,
    /// The user id of the agent that may move cards out of the wanted column.
    pub triage_agent_id: Option<i64>,
    /// The checks of an issue type without a list of its own.
    pub checks: Vec<Check>,
    /// Lists by issue type id.
    pub type_checks: BTreeMap<i64, Vec<Check>>,
    /// People are told of a card that waits longer than this; 0 tells nobody.
    pub stuck_after_minutes: i64,
    /// Canceling or archiving a card only records a request a person decides.
    /// Independent of `enabled`.
    pub review_removals: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            enabled: false,
            wanted_column_id: None,
            route_people: true,
            route_agents: false,
            triage_agent_id: None,
            checks: Check::ALL.to_vec(),
            type_checks: BTreeMap::new(),
            stuck_after_minutes: DEFAULT_STUCK_MINUTES,
            review_removals: false,
        }
    }
}

impl Settings {
    pub fn checks_for(&self, type_id: i64) -> &[Check] {
        self.type_checks.get(&type_id).unwrap_or(&self.checks)
    }

    fn routes(&self, actor: &Principal) -> bool {
        if actor.role == Role::Agent {
            self.route_agents
        } else {
            self.route_people
        }
    }
}

/// Only the fields that are present change. Owners only.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SettingsPatch {
    pub enabled: Option<bool>,
    /// A column of the backlog kind. Turning the gate on without one uses the
    /// column named "Wanted", creating it first on the board if needed.
    pub wanted_column_id: Option<i64>,
    pub route_people: Option<bool>,
    pub route_agents: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    pub triage_agent_id: Option<Option<i64>>,
    pub checks: Option<Vec<Check>>,
    /// By issue type id; `null` removes the type's own list.
    pub type_checks: Option<BTreeMap<i64, Option<Vec<Check>>>>,
    pub stuck_after_minutes: Option<i64>,
    pub review_removals: Option<bool>,
}

pub fn get_settings(conn: &Connection, project_key: &str) -> Result<Settings, StoreError> {
    let project = get_project(conn, project_key)?;
    settings_of(conn, project.id)
}

pub(crate) fn settings_of(conn: &Connection, project_id: i64) -> Result<Settings, StoreError> {
    let row = conn
        .query_row(
            "SELECT enabled, wanted_column_id, route_people, route_agents, triage_agent_id,
                    checks, type_checks, stuck_after_minutes, review_removals
             FROM intake_policy WHERE project_id = ?1",
            [project_id],
            |row| {
                Ok((
                    Settings {
                        enabled: row.get(0)?,
                        wanted_column_id: row.get(1)?,
                        route_people: row.get(2)?,
                        route_agents: row.get(3)?,
                        triage_agent_id: row.get(4)?,
                        checks: Vec::new(),
                        type_checks: BTreeMap::new(),
                        stuck_after_minutes: row.get(7)?,
                        review_removals: row.get(8)?,
                    },
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                ))
            },
        )
        .optional()?;
    let Some((mut settings, checks, type_checks)) = row else {
        return Ok(Settings::default());
    };
    settings.checks = serde_json::from_str(&checks)?;
    settings.type_checks = serde_json::from_str(&type_checks)?;
    Ok(settings)
}

fn unique(checks: &[Check]) -> Vec<Check> {
    Check::ALL
        .into_iter()
        .filter(|c| checks.contains(c))
        .collect()
}

fn wanted_column(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
) -> Result<i64, StoreError> {
    let columns = projects::list_columns(tx, &project.key)?;
    let made = projects::create_column(
        tx,
        now,
        actor,
        &project.key,
        WANTED_COLUMN_NAME,
        StateType::Backlog,
    )?;
    // First of the columns work moves through: ideas stay before it.
    let (ideas, rest): (Vec<_>, Vec<_>) = columns
        .iter()
        .partition(|c| c.state_type == StateType::Idea);
    let order: Vec<i64> = ideas
        .iter()
        .map(|c| c.id)
        .chain(std::iter::once(made.id))
        .chain(rest.iter().map(|c| c.id))
        .collect();
    projects::reorder_columns(tx, now, actor, &project.key, &order)?;
    Ok(made.id)
}

pub fn set_settings(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    patch: SettingsPatch,
) -> Result<Settings, StoreError> {
    if actor.role != Role::Owner {
        return Err(crate::Rejection::Forbidden(
            "only the owner can change the intake settings of a project".into(),
        )
        .into());
    }
    let project = get_project(tx, project_key)?;
    let current = settings_of(tx, project.id)?;
    let mut next = current.clone();
    if let Some(on) = patch.enabled {
        next.enabled = on;
    }
    if let Some(id) = patch.wanted_column_id {
        let backlog = projects::list_columns(tx, &project.key)?
            .iter()
            .any(|c| c.id == id && c.state_type == StateType::Backlog);
        if !backlog {
            return Err(invalid(format!(
                "wanted_column_id {id} is not a column of the backlog kind in project {}",
                project.key
            )));
        }
        next.wanted_column_id = Some(id);
    }
    if let Some(on) = patch.route_people {
        next.route_people = on;
    }
    if let Some(on) = patch.route_agents {
        next.route_agents = on;
    }
    if let Some(agent) = patch.triage_agent_id {
        if let Some(id) = agent {
            let found = tx
                .query_row(
                    "SELECT 1 FROM user WHERE id = ?1 AND role = 'agent'",
                    [id],
                    |_| Ok(()),
                )
                .optional()?;
            if found.is_none() {
                return Err(invalid(format!("triage_agent_id {id} is not an agent")));
            }
        }
        next.triage_agent_id = agent;
    }
    if let Some(checks) = &patch.checks {
        next.checks = unique(checks);
    }
    for (type_id, checks) in patch.type_checks.iter().flatten() {
        match checks {
            Some(checks) => {
                let found = projects::list_issue_types(tx, &project.key)?
                    .iter()
                    .any(|t| t.id == *type_id);
                if !found {
                    return Err(invalid(format!(
                        "type_checks: {type_id} is not an issue type of project {}",
                        project.key
                    )));
                }
                next.type_checks.insert(*type_id, unique(checks));
            }
            None => {
                next.type_checks.remove(type_id);
            }
        }
    }
    if let Some(minutes) = patch.stuck_after_minutes {
        if !(0..=MAX_STUCK_MINUTES).contains(&minutes) {
            return Err(invalid(format!(
                "stuck_after_minutes is 0 to {MAX_STUCK_MINUTES}"
            )));
        }
        next.stuck_after_minutes = minutes;
    }
    if let Some(on) = patch.review_removals {
        next.review_removals = on;
    }
    if next.enabled && next.wanted_column_id.is_none() {
        next.wanted_column_id = Some(wanted_column(tx, now, actor, &project)?);
    }
    if next == current {
        return Ok(current);
    }
    tx.execute(
        "INSERT INTO intake_policy
             (project_id, enabled, wanted_column_id, route_people, route_agents,
              triage_agent_id, checks, type_checks, stuck_after_minutes, review_removals)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (project_id) DO UPDATE SET
             enabled = excluded.enabled,
             wanted_column_id = excluded.wanted_column_id,
             route_people = excluded.route_people,
             route_agents = excluded.route_agents,
             triage_agent_id = excluded.triage_agent_id,
             checks = excluded.checks,
             type_checks = excluded.type_checks,
             stuck_after_minutes = excluded.stuck_after_minutes,
             review_removals = excluded.review_removals",
        params![
            project.id,
            next.enabled,
            next.wanted_column_id,
            next.route_people,
            next.route_agents,
            next.triage_agent_id,
            serde_json::to_string(&next.checks)?,
            serde_json::to_string(&next.type_checks)?,
            next.stuck_after_minutes,
            next.review_removals,
        ],
    )?;
    emit(
        tx,
        now,
        actor,
        project.id,
        "project",
        project.id,
        "intake.updated",
        &serde_json::to_value(&next)?,
    )?;
    Ok(next)
}

// ---- the checks ----

/// Whether the text has a `name:` line with something after it, or a heading
/// `name` with text under it. `name` is in lower case.
pub(crate) fn has_section(text: &str, name: &str) -> bool {
    let bare = |line: &str| {
        line.trim()
            .trim_start_matches(['#', '*', '_', '-', ' '])
            .to_lowercase()
    };
    let mut lines = text.lines();
    while let Some(line) = lines.next() {
        let start = bare(line);
        let Some(rest) = start.strip_prefix(name) else {
            continue;
        };
        let rest = rest.trim_start_matches(['*', '_', ' ']);
        let heading = line.trim_start().starts_with('#') && rest.is_empty();
        let Some(after) = rest.strip_prefix(':').or(heading.then_some("")) else {
            continue;
        };
        if !after.trim_matches(['*', '_', ' ']).is_empty() {
            return true;
        }
        let under = lines.clone().map(str::trim).find(|l| !l.is_empty());
        if under.is_some_and(|l| {
            let start = bare(l);
            !l.starts_with('#') && !start.starts_with("goal:") && !start.starts_with("done when:")
        }) {
            return true;
        }
    }
    false
}

fn is_size_label(name: &str) -> bool {
    let name = name.trim().to_lowercase();
    name.strip_prefix("size")
        .and_then(|rest| rest.strip_prefix(['-', ':', '/', ' ']))
        .is_some_and(|size| !size.trim().is_empty())
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Marks {
    reviewed_links: Option<String>,
    standalone_reason: Option<String>,
    open_question: Option<String>,
    triaging: bool,
}

fn save_marks(conn: &Connection, issue_id: i64, marks: &Marks) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO issue_readiness
             (issue_id, reviewed_links, standalone_reason, open_question, triaging)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (issue_id) DO UPDATE SET
             reviewed_links = excluded.reviewed_links,
             standalone_reason = excluded.standalone_reason,
             open_question = excluded.open_question,
             triaging = excluded.triaging",
        params![
            issue_id,
            marks.reviewed_links,
            marks.standalone_reason,
            marks.open_question,
            marks.triaging
        ],
    )?;
    Ok(())
}

fn emit_marks(
    conn: &Connection,
    now: i64,
    actor: &Principal,
    project_id: i64,
    issue_id: i64,
    marks: &Marks,
) -> Result<(), StoreError> {
    emit(
        conn,
        now,
        actor,
        project_id,
        "issue",
        issue_id,
        "issue.readiness_marked",
        &json!({
            "links_reviewed": marks.reviewed_links.is_some(),
            "standalone_reason": marks.standalone_reason,
            "open_question": marks.open_question,
            "triaging": marks.triaging,
        }),
    )
}

fn marks_of(conn: &Connection, issue_id: i64) -> Result<Marks, StoreError> {
    Ok(conn
        .query_row(
            "SELECT reviewed_links, standalone_reason, open_question, triaging
             FROM issue_readiness WHERE issue_id = ?1",
            [issue_id],
            |row| {
                Ok(Marks {
                    reviewed_links: row.get(0)?,
                    standalone_reason: row.get(1)?,
                    open_question: row.get(2)?,
                    triaging: row.get(3)?,
                })
            },
        )
        .optional()?
        .unwrap_or_default())
}

/// The card's links in one comparable text.
fn link_fingerprint(conn: &Connection, issue_id: i64) -> Result<String, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT kind, from_issue_id, to_issue_id FROM issue_link
         WHERE from_issue_id = ?1 OR to_issue_id = ?1
         ORDER BY kind, from_issue_id, to_issue_id",
    )?;
    let links = stmt
        .query_map([issue_id], |row| {
            Ok(format!(
                "{}:{}>{}",
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(links.join(","))
}

fn passes(conn: &Connection, issue_id: i64, check: Check) -> Result<bool, StoreError> {
    let (title, description, type_name): (String, String, Option<String>) = conn.query_row(
        "SELECT i.title, i.description, t.name FROM issue i
         LEFT JOIN issue_type t ON t.id = i.type_id WHERE i.id = ?1",
        [issue_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let labels = || -> Result<Vec<String>, StoreError> {
        let mut stmt = conn.prepare(
            "SELECT l.name FROM issue_label il JOIN label l ON l.id = il.label_id
             WHERE il.issue_id = ?1",
        )?;
        let rows = stmt.query_map([issue_id], |row| row.get(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    };
    let linked = |sql: &str| -> Result<bool, StoreError> {
        Ok(conn
            .query_row(sql, [issue_id], |_| Ok(()))
            .optional()?
            .is_some())
    };
    Ok(match check {
        Check::Goal => has_section(&description, "goal"),
        Check::DoneWhen => has_section(&description, "done when"),
        Check::Type => type_name.is_some(),
        Check::SizeLabel => labels()?.iter().any(|name| is_size_label(name)),
        Check::LinksReviewed => {
            marks_of(conn, issue_id)?.reviewed_links == Some(link_fingerprint(conn, issue_id)?)
        }
        Check::NoOpenQuestion => marks_of(conn, issue_id)?.open_question.is_none(),
        Check::NotDuplicate => {
            !linked("SELECT 1 FROM issue_link WHERE kind = 'duplicates' AND from_issue_id = ?1")?
        }
        Check::PlanPlace => {
            marks_of(conn, issue_id)?.standalone_reason.is_some()
                || linked(
                    "SELECT 1 FROM issue_link WHERE kind IN ('blocks', 'relates')
                     AND (from_issue_id = ?1 OR to_issue_id = ?1)",
                )?
        }
        Check::DecisionMarked => {
            let marked = |name: &str| name.eq_ignore_ascii_case("decision");
            !title.to_lowercase().starts_with("decision:")
                || type_name.as_deref().is_some_and(marked)
                || labels()?.iter().any(|name| marked(name))
        }
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CheckState {
    pub check: Check,
    pub passed: bool,
    pub requirement: &'static str,
}

/// How ready a card of a project with the gate on is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Readiness {
    pub ready: bool,
    pub in_wanted: bool,
    pub checks: Vec<CheckState>,
    pub standalone_reason: Option<String>,
    pub open_question: Option<String>,
    /// Absent for a card with nothing to say: finished, or past the wanted
    /// column without passing every check.
    pub status: Option<TriageStatus>,
}

/// Where a card stands with triage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TriageStatus {
    Waiting,
    Triaging,
    NeedsAnswer,
    Ready,
}

impl TriageStatus {
    pub fn name(self) -> &'static str {
        match self {
            TriageStatus::Waiting => "waiting",
            TriageStatus::Triaging => "triaging",
            TriageStatus::NeedsAnswer => "needs_answer",
            TriageStatus::Ready => "ready",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            TriageStatus::Waiting => "Waiting for triage",
            TriageStatus::Triaging => "Being triaged",
            TriageStatus::NeedsAnswer => "Needs your answer",
            TriageStatus::Ready => "Ready",
        }
    }
}

fn status(
    settings: &Settings,
    column_id: i64,
    column_state: StateType,
    ready: bool,
    marks: &Marks,
) -> Option<TriageStatus> {
    let in_wanted = settings.wanted_column_id == Some(column_id);
    if matches!(column_state, StateType::Completed | StateType::Canceled) {
        None
    } else if marks.open_question.is_some() {
        Some(TriageStatus::NeedsAnswer)
    } else if in_wanted && marks.triaging {
        Some(TriageStatus::Triaging)
    } else if in_wanted {
        Some(TriageStatus::Waiting)
    } else {
        ready.then_some(TriageStatus::Ready)
    }
}

/// The triage status of the cards of a board, by issue number; empty while the
/// gate is off.
pub fn board_statuses(
    conn: &Connection,
    project_key: &str,
) -> Result<HashMap<i64, TriageStatus>, StoreError> {
    let project = get_project(conn, project_key)?;
    let settings = settings_of(conn, project.id)?;
    let mut found = HashMap::new();
    if !settings.enabled {
        return Ok(found);
    }
    let mut stmt = conn.prepare(
        "SELECT i.id, i.number, i.column_id, c.state_type FROM issue i
         JOIN \"column\" c ON c.id = i.column_id
         WHERE i.project_id = ?1 AND i.archived = 0 AND c.state_type NOT IN (?2, ?3)",
    )?;
    let cards = stmt
        .query_map(
            params![project.id, StateType::Completed, StateType::Canceled],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, StateType>(3)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    for (id, number, column_id, state) in cards {
        let ready = states(conn, &settings, id)?.iter().all(|c| c.passed);
        let mut marks = marks_of(conn, id)?;
        marks.triaging |= crate::triage::working_on(conn, &settings, id)?;
        if let Some(status) = status(&settings, column_id, state, ready, &marks) {
            found.insert(number, status);
        }
    }
    Ok(found)
}

fn states(
    conn: &Connection,
    settings: &Settings,
    issue_id: i64,
) -> Result<Vec<CheckState>, StoreError> {
    let type_id: i64 = conn.query_row(
        "SELECT type_id FROM issue WHERE id = ?1",
        [issue_id],
        |row| row.get(0),
    )?;
    settings
        .checks_for(type_id)
        .iter()
        .map(|&check| {
            Ok(CheckState {
                check,
                passed: passes(conn, issue_id, check)?,
                requirement: check.requirement(),
            })
        })
        .collect()
}

/// The checks of an issue type as lines for a first message; empty while the
/// project's gate is off.
pub(crate) fn requirements(
    conn: &Connection,
    project_id: i64,
    type_id: i64,
) -> Result<String, StoreError> {
    let settings = settings_of(conn, project_id)?;
    if !settings.enabled {
        return Ok(String::new());
    }
    let lines: Vec<String> = settings
        .checks_for(type_id)
        .iter()
        .map(|c| format!("- {}: {}", c.name(), c.requirement()))
        .collect();
    Ok(lines.join("\n"))
}

/// `None` while the project's gate is off.
pub(crate) fn readiness_of(
    conn: &Connection,
    project_id: i64,
    issue_id: i64,
    column_id: i64,
) -> Result<Option<Readiness>, StoreError> {
    let settings = settings_of(conn, project_id)?;
    if !settings.enabled {
        return Ok(None);
    }
    let checks = states(conn, &settings, issue_id)?;
    let mut marks = marks_of(conn, issue_id)?;
    marks.triaging |= crate::triage::working_on(conn, &settings, issue_id)?;
    let ready = checks.iter().all(|c| c.passed);
    let (_, state) = column(conn, column_id)?;
    Ok(Some(Readiness {
        ready,
        in_wanted: settings.wanted_column_id == Some(column_id),
        checks,
        status: status(&settings, column_id, state, ready, &marks),
        standalone_reason: marks.standalone_reason,
        open_question: marks.open_question,
    }))
}

// ---- the original text ----

/// What a person first wrote on a card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Original {
    pub title: String,
    pub description: String,
    pub author_id: i64,
    pub created: i64,
}

/// Keeps the text of a new card a person wrote. Cards of agents have none, and
/// neither have imported ones, whose first text is not known.
pub(crate) fn keep_original(
    conn: &Connection,
    now: i64,
    actor: &Principal,
    issue_id: i64,
    title: &str,
    description: &str,
) -> Result<(), StoreError> {
    if actor.role == Role::Agent || projects::importing() {
        return Ok(());
    }
    conn.execute(
        "INSERT INTO issue_original (issue_id, title, description, author_id, created)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![issue_id, title, description, actor.user_id, now],
    )?;
    Ok(())
}

pub(crate) fn original_of(
    conn: &Connection,
    issue_id: i64,
) -> Result<Option<Original>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT title, description, author_id, created FROM issue_original
             WHERE issue_id = ?1",
            [issue_id],
            |row| {
                Ok(Original {
                    title: row.get(0)?,
                    description: row.get(1)?,
                    author_id: row.get(2)?,
                    created: row.get(3)?,
                })
            },
        )
        .optional()?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineChange {
    Same,
    Removed,
    Added,
}

/// Above this many pairs the changed middle is shown as replaced whole.
const MAX_COMPARED: usize = 1_000_000;

/// The lines of `before` and `after` in reading order, each marked.
pub fn line_changes<'a>(before: &'a str, after: &'a str) -> Vec<(LineChange, &'a str)> {
    let a: Vec<&str> = before.lines().collect();
    let b: Vec<&str> = after.lines().collect();
    changes(&a, &b)
}

/// The words of two lines in reading order, each with the space after it.
pub fn word_changes<'a>(before: &'a str, after: &'a str) -> Vec<(LineChange, &'a str)> {
    let a: Vec<&str> = before.split_inclusive(' ').collect();
    let b: Vec<&str> = after.split_inclusive(' ').collect();
    changes(&a, &b)
}

fn changes<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<(LineChange, &'a str)> {
    let (n, m) = (a.len(), b.len());
    // common[i][j]: the longest common run of a[i..] and b[j..].
    let width = m + 1;
    let compare = n.saturating_mul(m) <= MAX_COMPARED;
    let mut common = vec![0_u32; if compare { (n + 1) * width } else { 0 }];
    if compare {
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                common[i * width + j] = if a[i] == b[j] {
                    common[(i + 1) * width + j + 1] + 1
                } else {
                    common[(i + 1) * width + j].max(common[i * width + j + 1])
                };
            }
        }
    }
    let mut out = Vec::new();
    let (mut i, mut j) = (0, 0);
    while compare && i < n && j < m {
        if a[i] == b[j] {
            out.push((LineChange::Same, a[i]));
            i += 1;
            j += 1;
        } else if common[(i + 1) * width + j] >= common[i * width + j + 1] {
            out.push((LineChange::Removed, a[i]));
            i += 1;
        } else {
            out.push((LineChange::Added, b[j]));
            j += 1;
        }
    }
    out.extend(a[i..].iter().map(|l| (LineChange::Removed, *l)));
    out.extend(b[j..].iter().map(|l| (LineChange::Added, *l)));
    out
}

/// A person's edit of a waiting card puts it back to waiting for triage: the
/// open question and the mark of a triage under way no longer hold.
pub(crate) fn person_edited(
    conn: &Connection,
    now: i64,
    actor: &Principal,
    project_id: i64,
    issue_id: i64,
    column_id: i64,
) -> Result<(), StoreError> {
    let settings = settings_of(conn, project_id)?;
    if actor.role == Role::Agent
        || !settings.enabled
        || settings.wanted_column_id != Some(column_id)
    {
        return Ok(());
    }
    let current = marks_of(conn, issue_id)?;
    let next = Marks {
        open_question: None,
        triaging: false,
        ..current.clone()
    };
    if next == current {
        return Ok(());
    }
    save_marks(conn, issue_id, &next)?;
    emit_marks(conn, now, actor, project_id, issue_id, &next)
}

/// A card that enters or leaves the wanted column is not being triaged.
pub(crate) fn end_triaging(conn: &Connection, issue_id: i64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE issue_readiness SET triaging = 0 WHERE issue_id = ?1",
        [issue_id],
    )?;
    Ok(())
}

// ---- the gate ----

/// Why the gate held a card back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub identifier: String,
    pub column: String,
    /// Empty when only triage is missing.
    pub failing: Vec<Check>,
    /// The card is in the wanted column and the mover is not the triage agent.
    pub untriaged: bool,
    pub by_agent: bool,
}

impl Hold {
    pub fn message(&self) -> String {
        let mut why = Vec::new();
        if !self.failing.is_empty() {
            let list: Vec<String> = self
                .failing
                .iter()
                .map(|c| format!("{} ({})", c.name(), c.requirement()))
                .collect();
            why.push(format!("failing checks: {}", list.join(", ")));
        }
        if self.untriaged {
            why.push("it is waiting for triage, which only the triage agent may finish".into());
        }
        let way_out = if self.by_agent {
            "Only a person may skip the gate."
        } else {
            "A person may skip the gate by giving skip_reason."
        };
        format!(
            "readiness gate: {} cannot move to {}: {}. {way_out}",
            self.identifier,
            self.column,
            why.join("; ")
        )
    }

    pub fn to_json(&self) -> Value {
        json!({
            "refused": true,
            "rule": "readiness",
            "failing": self.failing,
            "untriaged": self.untriaged,
        })
    }
}

/// What the gate says about one move.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Gate {
    /// The gate does not look at this move.
    Open,
    Passed(Vec<Check>),
    Skipped {
        reason: String,
        failing: Vec<Check>,
        untriaged: bool,
    },
    Held(Hold),
}

/// `Some("entered")` or `Some("left")` when a move crosses the wanted column.
pub(crate) fn crossing(
    conn: &Connection,
    project_id: i64,
    from_column: i64,
    to_column: i64,
) -> Result<Option<&'static str>, StoreError> {
    let settings = settings_of(conn, project_id)?;
    let wanted = settings.wanted_column_id.filter(|_| settings.enabled);
    Ok(match wanted {
        Some(w) if from_column != w && to_column == w => Some("entered"),
        Some(w) if from_column == w && to_column != w => Some("left"),
        _ => None,
    })
}

fn column(conn: &Connection, id: i64) -> Result<(String, StateType), StoreError> {
    conn.query_row(
        "SELECT name, state_type FROM \"column\" WHERE id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()?
    .ok_or_else(|| not_found("column"))
}

fn working(state: StateType) -> bool {
    matches!(state, StateType::Unstarted | StateType::Started)
}

/// Judges a move. `from_column` is `None` for a card being created.
///
/// This is the readiness rule in full, with the pass and the skip that the
/// move's events record; [`IntakeReadiness`] is the same rule as an execution
/// gate, which only says whether the move may go ahead without a skip.
pub(crate) fn judge(
    conn: &Connection,
    actor: &Principal,
    project: &Project,
    issue_id: i64,
    from_column: Option<i64>,
    to_column: i64,
    skip_reason: Option<&str>,
) -> Result<Gate, StoreError> {
    judge_as(
        conn,
        Mover::of(actor),
        project,
        issue_id,
        from_column,
        to_column,
        skip_reason,
    )
}

fn judge_as(
    conn: &Connection,
    mover: Mover,
    project: &Project,
    issue_id: i64,
    from_column: Option<i64>,
    to_column: i64,
    skip_reason: Option<&str>,
) -> Result<Gate, StoreError> {
    let settings = settings_of(conn, project.id)?;
    // An import restores cards where they already were.
    if !settings.enabled || projects::importing() || from_column == Some(to_column) {
        return Ok(Gate::Open);
    }
    let (to_name, to_state) = column(conn, to_column)?;
    let from_state = from_column
        .map(|id| column(conn, id))
        .transpose()?
        .map(|(_, state)| state);
    let entering = working(to_state) && !from_state.is_some_and(working);
    let leaving_wanted = from_column.is_some() && from_column == settings.wanted_column_id;
    if !entering && !leaving_wanted {
        return Ok(Gate::Open);
    }
    let by_agent = mover.agent;
    let triage = by_agent && settings.triage_agent_id == Some(mover.user_id);
    // A person may park or cancel a wanted card; an agent other than the
    // triage agent may not take it out at all.
    let untriaged = leaving_wanted && !triage && (by_agent || entering);
    let checks = if entering {
        states(conn, &settings, issue_id)?
    } else {
        Vec::new()
    };
    let failing: Vec<Check> = checks
        .iter()
        .filter(|c| !c.passed)
        .map(|c| c.check)
        .collect();
    if failing.is_empty() && !untriaged {
        return Ok(if entering {
            Gate::Passed(checks.iter().map(|c| c.check).collect())
        } else {
            Gate::Open
        });
    }
    let reason = skip_reason.map(str::trim).filter(|r| !r.is_empty());
    if let Some(reason) = reason
        && !by_agent
    {
        if reason.chars().count() > MAX_REASON_CHARS {
            return Err(invalid(format!(
                "skip_reason is at most {MAX_REASON_CHARS} characters"
            )));
        }
        return Ok(Gate::Skipped {
            reason: reason.to_string(),
            failing,
            untriaged,
        });
    }
    let number: i64 = conn.query_row(
        "SELECT number FROM issue WHERE id = ?1",
        [issue_id],
        |row| row.get(0),
    )?;
    Ok(Gate::Held(Hold {
        identifier: format!("{}-{number}", project.key),
        column: to_name,
        failing,
        untriaged,
        by_agent,
    }))
}

/// The readiness rule as an execution gate, guarding card moves: a card enters
/// the working list only when it passes its readiness checks, and only the
/// triage agent takes a card out of the wanted column. A person lifts the block
/// by giving a skip reason with the move; an agent never can.
pub struct IntakeReadiness;

/// The name of [`IntakeReadiness`] in decision events.
pub const READINESS_GATE: &str = "intake_readiness";

impl gates::Gate for IntakeReadiness {
    fn name(&self) -> &'static str {
        READINESS_GATE
    }

    fn guards(&self, operation: Operation) -> bool {
        operation == Operation::MoveCard
    }

    fn check(
        &self,
        conn: &Connection,
        _: Operation,
        subject: &Subject,
    ) -> Result<Verdict, StoreError> {
        let Subject::Move {
            project_id,
            issue_id,
            from_column,
            to_column,
            mover,
        } = *subject
        else {
            return Ok(Verdict::Allow);
        };
        let key: String =
            conn.query_row("SELECT key FROM project WHERE id = ?1", [project_id], |r| {
                r.get(0)
            })?;
        let project = get_project(conn, &key)?;
        let judged = judge_as(
            conn,
            mover,
            &project,
            issue_id,
            from_column,
            to_column,
            None,
        )?;
        Ok(match judged {
            Gate::Held(hold) => Verdict::Block(Block {
                reason: hold.message(),
                owner: Owner::Intake,
                lasting: Lasting::Permanent,
                lift: Lift::Person,
            }),
            Gate::Open | Gate::Passed(_) | Gate::Skipped { .. } => Verdict::Allow,
        })
    }
}

/// Writes the event of a gate decision; nothing for [`Gate::Open`].
pub(crate) fn record(
    conn: &Connection,
    now: i64,
    actor: &Principal,
    project_id: i64,
    issue_id: i64,
    to_column: i64,
    gate: &Gate,
) -> Result<(), StoreError> {
    let (kind, mut payload) = match gate {
        Gate::Open => return Ok(()),
        Gate::Passed(checks) => ("issue.readiness_passed", json!({ "checks": checks })),
        Gate::Skipped {
            reason,
            failing,
            untriaged,
        } => (
            "issue.readiness_skipped",
            json!({ "reason": reason, "failing": failing, "untriaged": untriaged }),
        ),
        Gate::Held(hold) => ("issue.readiness_refused", hold.to_json()),
    };
    if let Some(map) = payload.as_object_mut() {
        map.insert("to_column_id".into(), json!(to_column));
    }
    emit(
        conn, now, actor, project_id, "issue", issue_id, kind, &payload,
    )?;
    // A skip is this gate's override; `judge` already refused an agent's.
    if let Gate::Skipped { reason, .. } = gate {
        let skipped = crate::events::latest_event_id(conn)?;
        gates::record_override(
            conn,
            now,
            actor,
            &gates::Override {
                operation: Operation::MoveCard,
                subject: Subject::Issue {
                    project_id,
                    issue_id,
                },
                gate: READINESS_GATE,
                lift: Lift::Person,
                reason,
                cause: Some(skipped),
            },
        )?;
    }
    Ok(())
}

/// The wanted column when a new card of this creator belongs there.
pub(crate) fn route_new(
    conn: &Connection,
    actor: &Principal,
    project_id: i64,
) -> Result<Option<i64>, StoreError> {
    let settings = settings_of(conn, project_id)?;
    Ok(settings
        .wanted_column_id
        .filter(|_| settings.enabled && !projects::importing() && settings.routes(actor)))
}

// ---- marks ----

/// What a person or the triage agent says about a card. Only the fields that
/// are present change; `null` or blank text clears.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarkPatch {
    /// `true`: the links as they are now were reviewed.
    pub links_reviewed: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    pub standalone_reason: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub open_question: Option<Option<String>>,
    /// `true`: triage of this waiting card is under way.
    pub triaging: Option<bool>,
}

impl MarkPatch {
    pub fn is_empty(&self) -> bool {
        self.links_reviewed.is_none()
            && self.standalone_reason.is_none()
            && self.open_question.is_none()
            && self.triaging.is_none()
    }
}

fn clean_mark(field: &str, text: Option<String>) -> Result<Option<String>, StoreError> {
    let Some(text) = text.map(|t| t.trim().to_string()).filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    if text.chars().count() > MAX_REASON_CHARS {
        return Err(invalid(format!(
            "{field} is at most {MAX_REASON_CHARS} characters"
        )));
    }
    Ok(Some(text))
}

/// The marks of a card made from an accepted breakdown: its links as they are
/// now count as reviewed, and `standalone_reason` places a card without links.
pub(crate) fn mark_accepted(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    issue_id: i64,
    standalone_reason: Option<String>,
) -> Result<(), StoreError> {
    let mut marks = marks_of(tx, issue_id)?;
    marks.reviewed_links = Some(link_fingerprint(tx, issue_id)?);
    marks.standalone_reason = standalone_reason;
    save_marks(tx, issue_id, &marks)?;
    emit_marks(tx, now, actor, project_id, issue_id, &marks)
}

/// Whether the card's links are marked as reviewed as they are now.
pub(crate) fn links_reviewed(conn: &Connection, issue_id: i64) -> Result<bool, StoreError> {
    passes(conn, issue_id, Check::LinksReviewed)
}

/// Marks the card's links as reviewed as they are now, keeping its other marks.
pub(crate) fn mark_links_reviewed(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    issue_id: i64,
) -> Result<(), StoreError> {
    let mut marks = marks_of(tx, issue_id)?;
    marks.reviewed_links = Some(link_fingerprint(tx, issue_id)?);
    save_marks(tx, issue_id, &marks)?;
    emit_marks(tx, now, actor, project_id, issue_id, &marks)
}

pub fn mark(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    patch: MarkPatch,
) -> Result<IssueDetail, StoreError> {
    if patch.is_empty() {
        return Err(invalid(
            "give at least one of links_reviewed, standalone_reason, open_question and triaging",
        ));
    }
    let project = get_project(tx, project_key)?;
    let detail = issues::get_issue(tx, project_key, number)?;
    let issue_id = detail.issue.id;
    let settings = settings_of(tx, project.id)?;
    if actor.role == Role::Agent
        && settings.enabled
        && settings.wanted_column_id == Some(detail.issue.column_id)
        && settings.triage_agent_id != Some(actor.user_id)
    {
        return Err(crate::Rejection::Forbidden(
            "only a person or the triage agent can mark a card that waits for triage".into(),
        )
        .into());
    }
    let current = marks_of(tx, issue_id)?;
    let mut next = current.clone();
    match patch.links_reviewed {
        Some(true) => next.reviewed_links = Some(link_fingerprint(tx, issue_id)?),
        Some(false) => next.reviewed_links = None,
        None => {}
    }
    if let Some(text) = patch.standalone_reason {
        next.standalone_reason = clean_mark("standalone_reason", text)?;
    }
    if let Some(text) = patch.open_question {
        next.open_question = clean_mark("open_question", text)?;
        // Asking ends the triage until somebody answers.
        if next.open_question.is_some() {
            next.triaging = false;
        }
    }
    if let Some(on) = patch.triaging {
        let waiting = settings.enabled && settings.wanted_column_id == Some(detail.issue.column_id);
        if on && !waiting {
            return Err(invalid(
                "only a card in the wanted column can be being triaged",
            ));
        }
        next.triaging = on;
    }
    if next == current {
        return Ok(detail);
    }
    save_marks(tx, issue_id, &next)?;
    emit_marks(tx, now, actor, project.id, issue_id, &next)?;
    issues::get_issue(tx, project_key, number)
}
