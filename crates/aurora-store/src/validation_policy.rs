//! Validation policy: which test definitions run at which trigger. This module
//! stores the rules and resolves them; [`crate::validation_triggers`] queues
//! the runs they ask for.
//!
//! Rules are kept per scope: the project, an area of it (a path or `@name`, see
//! [`crate::areas`]) and a task. Narrower scopes add to what they inherit, or
//! replace it for one trigger. Only the owner writes, as for test definitions.
//!
//! Resolution leans towards running a check when in doubt:
//!
//! * A task with several areas gets the union over its areas, and an area with
//!   no rule of its own keeps the project's rules.
//! * An area rule replaces only where its area contains the task's whole area;
//!   where the two merely overlap it adds.
//! * Among area rules, running a definition wins over postponing it.
//! * A postponed definition is run at the later trigger, whatever that trigger's
//!   own rules list.
//!
//! Events (entity `validation_policy`, its id the issue for a task's rules and
//! the project otherwise): `validation_policy.changed` `{area?, issue?, rules}`
//! with the number of rules now in the scope.

use std::collections::BTreeMap;

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::areas::{self, NamedArea};
use crate::auth::Principal;
use crate::projects::{Rejection, emit, get_project, invalid, not_found};
use crate::workflow_checks;

pub const MAX_RULES: usize = 50;
/// A project has rules for at most this many areas.
pub const MAX_AREA_SCOPES: i64 = 100;

const ENTITY: &str = "validation_policy";

/// What makes checks due. Declared from earliest to latest; a check can only be
/// postponed to a later one. `Manual` is outside that order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Trigger {
    /// A new change revision touching an area.
    Revision,
    TaskCompletion,
    InitiativeCompletion,
    Manual,
    /// A workflow's test block queued the run. No policy rule can name it.
    Workflow,
}

impl Trigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Trigger::Revision => "revision",
            Trigger::TaskCompletion => "task_completion",
            Trigger::InitiativeCompletion => "initiative_completion",
            Trigger::Manual => "manual",
            Trigger::Workflow => "workflow",
        }
    }
}

pub const TRIGGERS: [Trigger; 4] = [
    Trigger::Revision,
    Trigger::TaskCompletion,
    Trigger::InitiativeCompletion,
    Trigger::Manual,
];

/// How a rule treats what broader scopes give for its trigger.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Add,
    Replace,
}

/// A rule over definitions named `D`: names outside, ids in the database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule<D = String> {
    pub trigger: Trigger,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default = "Vec::new")]
    pub definitions: Vec<D>,
    /// Set when the definitions do not run at `trigger` but at this later one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub postpone_to: Option<Trigger>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AreaRules {
    pub area: String,
    pub rules: Vec<Rule>,
}

/// The project's own rules and those of its areas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProjectPolicy {
    pub project: Vec<Rule>,
    pub areas: Vec<AreaRules>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Project,
    Area,
    Task,
}

/// The rule or workflow that put a definition where it is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Source {
    pub level: Level,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
    /// Its position among the scope's rules, from 1; 0 for a workflow.
    #[serde(skip_serializing_if = "is_zero")]
    pub rule: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Due {
    pub definition: String,
    pub from: Source,
    /// The earlier trigger this was postponed from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub postponed_from: Option<Trigger>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Postponed {
    pub definition: String,
    pub to: Trigger,
    pub from: Source,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TriggerPolicy {
    pub trigger: Trigger,
    pub run: Vec<Due>,
    pub postponed: Vec<Postponed>,
}

/// What applies to a set of areas: every trigger, in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct EffectivePolicy {
    pub areas: Vec<String>,
    pub triggers: Vec<TriggerPolicy>,
}

/// A task's own rules and what applies to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TaskPolicy {
    pub rules: Vec<Rule>,
    pub effective: EffectivePolicy,
}

#[derive(Debug, Clone)]
struct Entry {
    definition: i64,
    postpone_to: Option<Trigger>,
    from: Source,
    postponed_from: Option<Trigger>,
}

/// A later statement about a definition takes the earlier one's place.
fn state(into: &mut Vec<Entry>, entry: Entry) {
    match into.iter_mut().find(|e| e.definition == entry.definition) {
        Some(old) => *old = entry,
        None => into.push(entry),
    }
}

/// Joins statements of equals: running wins over postponing, and of two
/// postponements the earlier target.
fn join(into: &mut Vec<Entry>, entry: Entry) {
    match into.iter_mut().find(|e| e.definition == entry.definition) {
        Some(old) => {
            if entry.postpone_to < old.postpone_to {
                *old = entry;
            }
        }
        None => into.push(entry),
    }
}

/// One scope's statements about a trigger, laid over `into`.
fn apply(
    into: &mut Vec<Entry>,
    rules: &[Rule<i64>],
    trigger: Trigger,
    level: Level,
    area: Option<&str>,
) {
    for (at, rule) in rules.iter().enumerate() {
        if rule.trigger != trigger {
            continue;
        }
        for &definition in &rule.definitions {
            state(
                into,
                Entry {
                    definition,
                    postpone_to: rule.postpone_to,
                    from: Source {
                        level,
                        area: area.map(str::to_string),
                        rule: at + 1,
                        workflow: None,
                    },
                    postponed_from: None,
                },
            );
        }
    }
}

fn replaces(rules: &[Rule<i64>], trigger: Trigger) -> bool {
    rules
        .iter()
        .any(|r| r.trigger == trigger && r.mode == Mode::Replace)
}

/// Whether the rules of `scope` can touch the task area, and whether they cover
/// all of it. A name the map does not know may touch anything but covers only
/// itself.
fn reach(map: &[NamedArea], scope: &str, task: &str) -> (bool, bool) {
    if scope == task {
        return (true, true);
    }
    let one = |area: &str| areas::resolve(map, &[area.to_string()]);
    let (scope, task) = (one(scope), one(task));
    let touches = areas::any_overlap(&scope.prefixes, &task.prefixes);
    let covers = scope.unknown.is_empty()
        && task
            .prefixes
            .iter()
            .all(|t| scope.prefixes.iter().any(|s| areas::contains(s, t)));
    (touches, covers)
}

/// One area's rules, by the area's text.
pub(crate) type Scope = (String, Vec<Rule<i64>>);

/// The rules that bear on one task, broadest first.
pub(crate) struct Layers {
    pub(crate) project: Vec<Rule<i64>>,
    pub(crate) areas: Vec<Scope>,
    pub(crate) task: Vec<Rule<i64>>,
}

fn resolve_trigger(
    layers: &Layers,
    map: &[NamedArea],
    task_areas: &[String],
    trigger: Trigger,
) -> Vec<Entry> {
    let mut base = Vec::new();
    apply(&mut base, &layers.project, trigger, Level::Project, None);
    let mut out = Vec::new();
    for task in task_areas {
        let mut replaced = false;
        let mut siblings = Vec::new();
        for (area, rules) in &layers.areas {
            let (touches, covers) = reach(map, area, task);
            if !touches {
                continue;
            }
            replaced |= covers && replaces(rules, trigger);
            let mut own = Vec::new();
            apply(&mut own, rules, trigger, Level::Area, Some(area));
            for entry in own {
                join(&mut siblings, entry);
            }
        }
        let mut here = if replaced { Vec::new() } else { base.clone() };
        for entry in siblings {
            state(&mut here, entry);
        }
        for entry in here {
            join(&mut out, entry);
        }
    }
    if task_areas.is_empty() {
        out = base;
    }
    if replaces(&layers.task, trigger) {
        out.clear();
    }
    apply(&mut out, &layers.task, trigger, Level::Task, None);
    out
}

fn resolve(
    layers: &Layers,
    map: &[NamedArea],
    task_areas: &[String],
    names: &BTreeMap<i64, String>,
) -> EffectivePolicy {
    let mut found: Vec<Vec<Entry>> = TRIGGERS
        .iter()
        .map(|&t| resolve_trigger(layers, map, task_areas, t))
        .collect();
    // `TRIGGERS` is in order and a target is always later, so one pass carries
    // every postponement.
    for at in 0..found.len() {
        for entry in found[at].clone() {
            let Some(to) = entry.postpone_to else {
                continue;
            };
            let Some(target) = TRIGGERS.iter().position(|t| *t == to) else {
                continue;
            };
            if !found[target]
                .iter()
                .any(|e| e.definition == entry.definition)
            {
                found[target].push(Entry {
                    postpone_to: None,
                    postponed_from: Some(TRIGGERS[at]),
                    ..entry
                });
            }
        }
    }
    let triggers = TRIGGERS
        .iter()
        .zip(found)
        .map(|(&trigger, entries)| {
            let mut policy = TriggerPolicy {
                trigger,
                run: Vec::new(),
                postponed: Vec::new(),
            };
            for entry in entries {
                let Some(definition) = names.get(&entry.definition).cloned() else {
                    continue;
                };
                match entry.postpone_to {
                    Some(to) => policy.postponed.push(Postponed {
                        definition,
                        to,
                        from: entry.from,
                    }),
                    None => policy.run.push(Due {
                        definition,
                        from: entry.from,
                        postponed_from: entry.postponed_from,
                    }),
                }
            }
            policy
        })
        .collect();
    EffectivePolicy {
        areas: task_areas.to_vec(),
        triggers,
    }
}

/// What `rules` and the enabled workflows come to together. The two are
/// resolved apart, so neither takes away what the other asks for.
fn effective(
    conn: &Connection,
    project_id: i64,
    issue: Option<i64>,
    rules: &Layers,
    task_areas: &[String],
) -> Result<EffectivePolicy, StoreError> {
    let map = areas::get_map(conn, project_id)?;
    let names = definition_names(conn, project_id)?;
    let mut out = resolve(rules, &map, task_areas, &names);
    let Some(required) = workflow_checks::layers(conn, project_id, issue, None)? else {
        return Ok(out);
    };
    let more = resolve(&required.layers, &map, task_areas, &names);
    let named = |mut from: Source, trigger: Trigger, definition: &str| {
        let id = names.iter().find(|(_, name)| *name == definition);
        if let Some((&id, _)) = id {
            let key = (from.level, from.area.clone(), trigger, id);
            from.workflow = required.by.get(&key).cloned();
        }
        from.rule = 0;
        from
    };
    for (into, from) in out.triggers.iter_mut().zip(more.triggers) {
        for due in from.run {
            if into.run.iter().any(|d| d.definition == due.definition) {
                continue;
            }
            let stated_at = due.postponed_from.unwrap_or(into.trigger);
            into.run.push(Due {
                from: named(due.from, stated_at, &due.definition),
                ..due
            });
        }
        for later in from.postponed {
            if into
                .postponed
                .iter()
                .any(|p| p.definition == later.definition)
            {
                continue;
            }
            into.postponed.push(Postponed {
                from: named(later.from, into.trigger, &later.definition),
                ..later
            });
        }
        let run = &into.run;
        into.postponed
            .retain(|p| !run.iter().any(|d| d.definition == p.definition));
    }
    Ok(out)
}

fn decode(raw: String) -> rusqlite::Result<Vec<Rule<i64>>> {
    serde_json::from_str(&raw)
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(0, Type::Text, Box::new(err)))
}

/// The rules of one scope; empty when it has none.
fn stored(
    conn: &Connection,
    project_id: i64,
    issue_id: Option<i64>,
    area: &str,
) -> Result<Vec<Rule<i64>>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT rules FROM validation_policy
             WHERE project_id = ?1 AND issue_id IS ?2 AND area = ?3",
            params![project_id, issue_id, area],
            |row| decode(row.get(0)?),
        )
        .optional()?
        .unwrap_or_default())
}

fn stored_areas(conn: &Connection, project_id: i64) -> Result<Vec<Scope>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT area, rules FROM validation_policy
         WHERE project_id = ?1 AND issue_id IS NULL AND area <> '' ORDER BY area",
    )?;
    let rows = stmt.query_map([project_id], |row| Ok((row.get(0)?, decode(row.get(1)?)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn definition_names(
    conn: &Connection,
    project_id: i64,
) -> Result<BTreeMap<i64, String>, StoreError> {
    let mut stmt = conn.prepare("SELECT id, name FROM test_definition WHERE project_id = ?1")?;
    let rows = stmt.query_map([project_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn named(rules: Vec<Rule<i64>>, names: &BTreeMap<i64, String>) -> Vec<Rule> {
    rules
        .into_iter()
        .map(|rule| Rule {
            trigger: rule.trigger,
            mode: rule.mode,
            definitions: rule
                .definitions
                .iter()
                .filter_map(|id| names.get(id).cloned())
                .collect(),
            postpone_to: rule.postpone_to,
        })
        .collect()
}

pub fn project_policy(conn: &Connection, project_key: &str) -> Result<ProjectPolicy, StoreError> {
    let project = get_project(conn, project_key)?;
    let names = definition_names(conn, project.id)?;
    Ok(ProjectPolicy {
        project: named(stored(conn, project.id, None, "")?, &names),
        areas: stored_areas(conn, project.id)?
            .into_iter()
            .map(|(area, rules)| AreaRules {
                area,
                rules: named(rules, &names),
            })
            .collect(),
    })
}

fn issue_id(conn: &Connection, project_id: i64, number: i64) -> Result<i64, StoreError> {
    conn.query_row(
        "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
        params![project_id, number],
        |row| row.get(0),
    )
    .optional()?
    .ok_or_else(|| not_found("issue"))
}

/// The one place the policy of a task is resolved, from its declared areas.
pub fn task_policy(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<TaskPolicy, StoreError> {
    let project = get_project(conn, project_key)?;
    let issue = issue_id(conn, project.id, number)?;
    let layers = Layers {
        project: stored(conn, project.id, None, "")?,
        areas: stored_areas(conn, project.id)?,
        task: stored(conn, project.id, Some(issue), "")?,
    };
    let effective = effective(
        conn,
        project.id,
        Some(issue),
        &layers,
        &areas::effective_of_issue(conn, issue)?,
    )?;
    Ok(TaskPolicy {
        rules: named(layers.task, &definition_names(conn, project.id)?),
        effective,
    })
}

/// What applies to work touching `areas` when a task adds no rule of its own.
pub fn effective_for_areas(
    conn: &Connection,
    project_key: &str,
    areas: &[String],
) -> Result<EffectivePolicy, StoreError> {
    let project = get_project(conn, project_key)?;
    let areas = areas::normalize_all(areas)?;
    let layers = Layers {
        project: stored(conn, project.id, None, "")?,
        areas: stored_areas(conn, project.id)?,
        task: Vec::new(),
    };
    effective(conn, project.id, None, &layers, &areas)
}

/// Whether the project has any rule at all.
pub(crate) fn has_rules(conn: &Connection, project_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM validation_policy WHERE project_id = ?1)",
        [project_id],
        |row| row.get(0),
    )?)
}

/// The ids of the definitions due at `trigger` for a task whose work touches
/// `areas`.
pub(crate) fn due(
    conn: &Connection,
    project_id: i64,
    issue: i64,
    areas: &[String],
    trigger: Trigger,
) -> Result<Vec<i64>, StoreError> {
    let layers = Layers {
        project: stored(conn, project_id, None, "")?,
        areas: stored_areas(conn, project_id)?,
        task: stored(conn, project_id, Some(issue), "")?,
    };
    due_in(conn, project_id, &layers, areas, trigger)
}

/// As [`due`], for rules that need not be the stored ones.
pub(crate) fn due_in(
    conn: &Connection,
    project_id: i64,
    layers: &Layers,
    areas: &[String],
    trigger: Trigger,
) -> Result<Vec<i64>, StoreError> {
    let names = definition_names(conn, project_id)?;
    let effective = resolve(layers, &areas::get_map(conn, project_id)?, areas, &names);
    let due = effective.triggers.iter().filter(|t| t.trigger == trigger);
    Ok(due
        .flat_map(|t| &t.run)
        .filter_map(|d| {
            names
                .iter()
                .find(|(_, name)| **name == d.definition)
                .map(|(id, _)| *id)
        })
        .collect())
}

/// What a run's first message says about the checks of its task.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Brief {
    /// Due for each change (the revision trigger).
    pub now: Vec<String>,
    /// Due before the task is finished.
    pub completion: Vec<String>,
    /// Not due for a change, with the trigger each waits for.
    pub postponed: Vec<(String, &'static str)>,
}

fn brief_of(policy: &EffectivePolicy) -> Brief {
    let at = |trigger| policy.triggers.iter().find(|t| t.trigger == trigger);
    let run = |trigger| at(trigger).map_or(&[][..], |t| &t.run[..]);
    let names = |due: &[Due]| -> Vec<String> { due.iter().map(|d| d.definition.clone()).collect() };
    let now = names(run(Trigger::Revision));
    let completion = names(run(Trigger::TaskCompletion));
    let held = |name: &str| {
        at(Trigger::Revision).is_some_and(|t| t.postponed.iter().any(|p| p.definition == name))
    };
    let mut postponed = Vec::new();
    for name in &completion {
        if held(name) && !now.contains(name) {
            postponed.push((name.clone(), "task completion"));
        }
    }
    // Every postponement ends up running at its target, so this covers the rest.
    for name in names(run(Trigger::InitiativeCompletion)) {
        if !now.contains(&name) && !completion.contains(&name) {
            postponed.push((name, "initiative completion"));
        }
    }
    Brief {
        now,
        completion,
        postponed,
    }
}

/// `None` when no rule or workflow block of an automatic trigger reaches the
/// task: there is then no policy to tell an agent about. Rules that only switch
/// a trigger off count.
pub(crate) fn brief(
    conn: &Connection,
    project_id: i64,
    issue: i64,
    task_areas: &[String],
) -> Result<Option<Brief>, StoreError> {
    let layers = Layers {
        project: stored(conn, project_id, None, "")?,
        areas: stored_areas(conn, project_id)?,
        task: stored(conn, project_id, Some(issue), "")?,
    };
    let map = areas::get_map(conn, project_id)?;
    let automatic = |rules: &[Rule<i64>]| rules.iter().any(|r| r.trigger != Trigger::Manual);
    let reaches = |layers: &Layers| {
        automatic(&layers.project)
            || automatic(&layers.task)
            || layers.areas.iter().any(|(area, rules)| {
                automatic(rules) && task_areas.iter().any(|task| reach(&map, area, task).0)
            })
    };
    let workflows = workflow_checks::layers(conn, project_id, Some(issue), None)?;
    if !(reaches(&layers) || workflows.is_some_and(|w| reaches(&w.layers))) {
        return Ok(None);
    }
    let policy = effective(conn, project_id, Some(issue), &layers, task_areas)?;
    Ok(Some(brief_of(&policy)))
}

fn owner(actor: &Principal) -> Result<(), StoreError> {
    if actor.is_owner() {
        Ok(())
    } else {
        Err(Rejection::Forbidden("only the owner can change the validation policy".into()).into())
    }
}

/// The rules as stored: definitions looked up by name, nonsense refused.
fn checked(
    conn: &Connection,
    project_id: i64,
    rules: &[Rule],
) -> Result<Vec<Rule<i64>>, StoreError> {
    if rules.len() > MAX_RULES {
        return Err(invalid(format!("a scope has at most {MAX_RULES} rules")));
    }
    let mut out = Vec::new();
    for (at, rule) in rules.iter().enumerate() {
        let n = at + 1;
        if rule.trigger == Trigger::Workflow || rule.postpone_to == Some(Trigger::Workflow) {
            return Err(invalid(format!(
                "rule {n}: workflow is not a trigger a rule can name"
            )));
        }
        if let Some(to) = rule.postpone_to
            && (to <= rule.trigger || to == Trigger::Manual)
        {
            return Err(invalid(format!(
                "rule {n}: postpone_to must be a later trigger: revision, task_completion, \
                 initiative_completion"
            )));
        }
        // An empty replacement is how a scope switches a trigger off.
        if rule.definitions.is_empty() && (rule.mode == Mode::Add || rule.postpone_to.is_some()) {
            return Err(invalid(format!("rule {n} names no test definition")));
        }
        let mut ids = Vec::new();
        for name in &rule.definitions {
            let id: i64 = conn
                .query_row(
                    "SELECT id FROM test_definition WHERE project_id = ?1 AND name = ?2",
                    params![project_id, name.trim()],
                    |row| row.get(0),
                )
                .optional()?
                .ok_or_else(|| {
                    invalid(format!(
                        "rule {n}: there is no test definition named {name}"
                    ))
                })?;
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        out.push(Rule {
            trigger: rule.trigger,
            mode: rule.mode,
            definitions: ids,
            postpone_to: rule.postpone_to,
        });
    }
    Ok(out)
}

/// Writes one scope; `false` when it already held exactly these rules.
fn replace_scope(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    issue_id: Option<i64>,
    area: &str,
    rules: &[Rule<i64>],
) -> Result<bool, StoreError> {
    if stored(tx, project_id, issue_id, area)? == rules {
        return Ok(false);
    }
    tx.execute(
        "DELETE FROM validation_policy WHERE project_id = ?1 AND issue_id IS ?2 AND area = ?3",
        params![project_id, issue_id, area],
    )?;
    if !rules.is_empty() {
        crate::validation_triggers::register_consumer(tx, now)?;
        tx.execute(
            "INSERT INTO validation_policy (project_id, issue_id, area, rules, updated)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                project_id,
                issue_id,
                area,
                serde_json::to_string(rules)?,
                now
            ],
        )?;
    }
    Ok(true)
}

/// Replaces the rules of the project (`area` absent) or of one of its areas;
/// no rules removes the scope. Unchanged rules write nothing.
pub fn set_rules(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    area: Option<&str>,
    rules: &[Rule],
) -> Result<ProjectPolicy, StoreError> {
    owner(actor)?;
    let project = get_project(tx, project_key)?;
    let area = match area {
        Some(text) => areas::normalize(text).map_err(invalid)?,
        None => String::new(),
    };
    let rules = checked(tx, project.id, rules)?;
    // Rules of a name the map has since lost can still be removed.
    if !area.is_empty() && !rules.is_empty() && stored(tx, project.id, None, &area)?.is_empty() {
        areas::check_names_known(tx, project.id, std::slice::from_ref(&area))?;
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM validation_policy
             WHERE project_id = ?1 AND issue_id IS NULL AND area <> ''",
            [project.id],
            |row| row.get(0),
        )?;
        if count >= MAX_AREA_SCOPES {
            return Err(invalid(format!(
                "a project has rules for at most {MAX_AREA_SCOPES} areas"
            )));
        }
    }
    if replace_scope(tx, now, project.id, None, &area, &rules)? {
        let mut payload = json!({ "rules": rules.len() });
        if !area.is_empty() {
            payload["area"] = json!(area);
        }
        emit(
            tx,
            now,
            actor,
            project.id,
            ENTITY,
            project.id,
            "validation_policy.changed",
            &payload,
        )?;
    }
    project_policy(tx, project_key)
}

/// Replaces a task's own rules; no rules removes them.
pub fn set_task_rules(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    rules: &[Rule],
) -> Result<TaskPolicy, StoreError> {
    owner(actor)?;
    let project = get_project(tx, project_key)?;
    let issue = issue_id(tx, project.id, number)?;
    let rules = checked(tx, project.id, rules)?;
    if replace_scope(tx, now, project.id, Some(issue), "", &rules)? {
        emit(
            tx,
            now,
            actor,
            project.id,
            ENTITY,
            issue,
            "validation_policy.changed",
            &json!({ "issue": format!("{}-{number}", project.key), "rules": rules.len() }),
        )?;
    }
    task_policy(tx, project_key, number)
}

/// Whether any rule of the project lists the definition.
pub(crate) fn uses(
    conn: &Connection,
    project_id: i64,
    definition: i64,
) -> Result<bool, StoreError> {
    let mut stmt = conn.prepare("SELECT rules FROM validation_policy WHERE project_id = ?1")?;
    let rows = stmt.query_map([project_id], |row| decode(row.get(0)?))?;
    for rules in rows {
        if rules?.iter().any(|r| r.definitions.contains(&definition)) {
            return Ok(true);
        }
    }
    Ok(false)
}
