//! Validation policy: which test definitions run at which trigger, worked out
//! from the [workflows that require tests](crate::workflow_checks). It is only
//! read; [`crate::validation_triggers`] queues the runs it asks for.
//!
//! A requirement, here a rule, is about one scope: the project, an area of it (a
//! path or `@name`, see [`crate::areas`]) or a task. Narrower scopes add to what
//! they inherit, or replace it for one trigger.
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

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::StoreError;
use crate::areas::{self, NamedArea};
use crate::projects::{get_project, not_found};
use crate::workflow_checks;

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

/// The workflow that put a definition where it is, and for which scope.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Source {
    pub level: Level,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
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
    for rule in rules {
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
#[derive(Default)]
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

/// What the enabled workflows come to. Each set resolved apart adds to the
/// others and takes nothing from them.
fn effective(
    conn: &Connection,
    project_id: i64,
    issue: Option<i64>,
    task_areas: &[String],
) -> Result<EffectivePolicy, StoreError> {
    let map = areas::get_map(conn, project_id)?;
    let names = definition_names(conn, project_id)?;
    let mut out = resolve(&Layers::default(), &map, task_areas, &names);
    for required in workflow_checks::layers(conn, project_id, issue, None)? {
        let more = resolve(&required.layers, &map, task_areas, &names);
        let named = |mut from: Source, trigger: Trigger, definition: &str| {
            let id = names.iter().find(|(_, name)| *name == definition);
            if let Some((&id, _)) = id {
                let key = (from.level, from.area.clone(), trigger, id);
                from.workflow = required.by.get(&key).cloned();
            }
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
    }
    Ok(out)
}

fn definition_names(
    conn: &Connection,
    project_id: i64,
) -> Result<BTreeMap<i64, String>, StoreError> {
    let mut stmt = conn.prepare("SELECT id, name FROM test_definition WHERE project_id = ?1")?;
    let rows = stmt.query_map([project_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The statements of one scope as rules: definitions of one trigger that are
/// treated alike share a rule.
fn gathered(stated: &[Rule<i64>], names: &BTreeMap<i64, String>) -> Vec<Rule> {
    let mut out: Vec<Rule> = Vec::new();
    for rule in stated.iter().filter(|r| !r.definitions.is_empty()) {
        let mode = if replaces(stated, rule.trigger) {
            Mode::Replace
        } else {
            Mode::Add
        };
        let listed = rule
            .definitions
            .iter()
            .filter_map(|id| names.get(id).cloned());
        match out
            .iter_mut()
            .find(|r| r.trigger == rule.trigger && r.postpone_to == rule.postpone_to)
        {
            Some(same) => same.definitions.extend(listed),
            None => out.push(Rule {
                trigger: rule.trigger,
                mode,
                definitions: listed.collect(),
                postpone_to: rule.postpone_to,
            }),
        }
    }
    // A replacement with nothing switches a trigger off.
    for rule in stated.iter().filter(|r| r.mode == Mode::Replace) {
        if !out.iter().any(|r| r.trigger == rule.trigger) {
            out.push(Rule {
                trigger: rule.trigger,
                mode: Mode::Replace,
                definitions: Vec::new(),
                postpone_to: None,
            });
        }
    }
    out.sort_by_key(|r| r.trigger);
    out
}

/// What the enabled workflows require of the project and of its areas.
pub fn project_policy(conn: &Connection, project_key: &str) -> Result<ProjectPolicy, StoreError> {
    let project = get_project(conn, project_key)?;
    let names = definition_names(conn, project.id)?;
    let mut own = Vec::new();
    let mut by_area: BTreeMap<String, Vec<Rule>> = BTreeMap::new();
    for required in workflow_checks::layers(conn, project.id, None, None)? {
        own.extend(gathered(&required.layers.project, &names));
        for (area, stated) in &required.layers.areas {
            by_area
                .entry(area.clone())
                .or_default()
                .extend(gathered(stated, &names));
        }
    }
    Ok(ProjectPolicy {
        project: own,
        areas: by_area
            .into_iter()
            .map(|(area, rules)| AreaRules { area, rules })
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
    let names = definition_names(conn, project.id)?;
    let rules = workflow_checks::layers(conn, project.id, Some(issue), None)?
        .iter()
        .flat_map(|required| gathered(&required.layers.task, &names))
        .collect();
    let effective = effective(
        conn,
        project.id,
        Some(issue),
        &areas::effective_of_issue(conn, issue)?,
    )?;
    Ok(TaskPolicy { rules, effective })
}

/// What applies to work touching `areas`, apart from what is about one task.
pub fn effective_for_areas(
    conn: &Connection,
    project_key: &str,
    areas: &[String],
) -> Result<EffectivePolicy, StoreError> {
    let project = get_project(conn, project_key)?;
    let areas = areas::normalize_all(areas)?;
    effective(conn, project.id, None, &areas)
}

/// The ids of the definitions that `layers` make due at `trigger` for work that
/// touches `areas`.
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

/// `None` when no block of an automatic trigger reaches the task: there is then
/// no policy to tell an agent about. Blocks that only switch a trigger off
/// count.
pub(crate) fn brief(
    conn: &Connection,
    project_id: i64,
    issue: i64,
    task_areas: &[String],
) -> Result<Option<Brief>, StoreError> {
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
    if !workflows.iter().any(|w| reaches(&w.layers)) {
        return Ok(None);
    }
    let policy = effective(conn, project_id, Some(issue), task_areas)?;
    Ok(Some(brief_of(&policy)))
}
