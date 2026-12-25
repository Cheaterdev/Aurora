//! What the `require_tests` blocks of enabled workflows make due, in the shape
//! [`crate::validation_policy`] resolves.
//!
//! Nothing here fires: [`crate::validation_triggers`] asks when a trigger
//! happens. A pause and a held card do not stop these checks, since either
//! would let fewer run than the owner asked for.
//!
//! Within one workflow a later block about the same definition and scope wins.
//! Between workflows, running a definition wins over postponing it.
//!
//! A workflow marked `tests_apart`, as an upgrade leaves some, is not resolved
//! together with the others: neither side takes away what the other asks for.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, params};

use crate::StoreError;
use crate::areas;
use crate::validation_policy::{Layers, Level, Mode, Rule, Trigger};
use crate::workflows::{self, LinkAction, Workflow};

/// The events a `require_tests` block can be on, and the trigger each stands
/// for. `issue.completed` and `validation.requested` are not in the event log:
/// they name a move into a completed column and "Run now".
pub const EVENTS: [(&str, Trigger); 4] = [
    ("change.revision_added", Trigger::Revision),
    ("issue.completed", Trigger::TaskCompletion),
    (
        crate::initiatives::COMPLETED_KIND,
        Trigger::InitiativeCompletion,
    ),
    ("validation.requested", Trigger::Manual),
];

pub(crate) fn trigger_of(event: &str) -> Option<Trigger> {
    EVENTS
        .iter()
        .find(|(name, _)| *name == event)
        .map(|(_, trigger)| *trigger)
}

/// The enabled workflows with such a block that were on when `event` happened,
/// each with whether it is resolved apart.
fn requiring(
    conn: &Connection,
    project_id: i64,
    event: Option<i64>,
) -> Result<Vec<(Workflow, bool)>, StoreError> {
    let key: String =
        conn.query_row("SELECT key FROM project WHERE id = ?1", [project_id], |r| {
            r.get(0)
        })?;
    let mut out = Vec::new();
    for workflow in workflows::enabled_workflows(conn, &key)? {
        if !workflow.definition.requires_tests() {
            continue;
        }
        let (since, apart): (i64, bool) = conn.query_row(
            "SELECT since_event, tests_apart FROM workflow WHERE id = ?1",
            [workflow.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if event.is_none_or(|event| event > since) {
            out.push((workflow, apart));
        }
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Scope {
    Project,
    Area(String),
    Task,
}

/// The definitions of a scope at a trigger, each with where it is postponed to.
type Stated = BTreeMap<(Scope, Trigger), Vec<(i64, Option<Trigger>)>>;

fn state(into: &mut Vec<(i64, Option<Trigger>)>, definition: i64, to: Option<Trigger>) {
    match into.iter_mut().find(|(id, _)| *id == definition) {
        Some(old) => old.1 = to,
        None => into.push((definition, to)),
    }
}

/// What the workflows require, in the shape of a policy.
pub(crate) struct Required {
    pub(crate) layers: Layers,
    /// The workflow that states a definition for a scope and trigger; of
    /// several, one whose statement runs soonest.
    pub(crate) by: BTreeMap<(Level, Option<String>, Trigger, i64), String>,
    /// Names with no definition that are due for a revision or at completion:
    /// what they require cannot be run, so it cannot count as met.
    pub(crate) missing: BTreeSet<String>,
}

/// The workflows' statements about a task, or about no particular task: one
/// [`Required`] for each set of workflows resolved together, none when no
/// workflow requires anything.
pub(crate) fn layers(
    conn: &Connection,
    project_id: i64,
    issue_id: Option<i64>,
    event: Option<i64>,
) -> Result<Vec<Required>, StoreError> {
    let (apart, together): (Vec<_>, Vec<_>) = requiring(conn, project_id, event)?
        .into_iter()
        .partition(|(_, apart)| *apart);
    let number: Option<i64> = match issue_id {
        Some(id) => {
            Some(conn.query_row("SELECT number FROM issue WHERE id = ?1", [id], |r| r.get(0))?)
        }
        None => None,
    };
    [together, apart]
        .into_iter()
        .filter(|set| !set.is_empty())
        .map(|set| {
            let set = set.into_iter().map(|(workflow, _)| workflow).collect();
            resolved_together(conn, project_id, number, set)
        })
        .collect()
}

fn resolved_together(
    conn: &Connection,
    project_id: i64,
    number: Option<i64>,
    found: Vec<Workflow>,
) -> Result<Required, StoreError> {
    let mut all = Stated::new();
    let mut replaced = BTreeSet::new();
    let mut by = BTreeMap::new();
    let mut soonest = BTreeMap::new();
    let mut missing = BTreeSet::new();
    for workflow in found {
        let mut own = Stated::new();
        for link in &workflow.definition.links {
            let LinkAction::RequireTests {
                definitions,
                replace,
                postpone_to,
                area,
                issue,
            } = &link.action
            else {
                continue;
            };
            let Some(trigger) = trigger_of(&link.on) else {
                continue;
            };
            let scope = match (area, issue) {
                (_, Some(card)) if Some(*card) != number => continue,
                (_, Some(_)) => Scope::Task,
                // A stored area that no longer reads as one narrows nothing.
                (Some(area), None) => areas::normalize(area).map_or(Scope::Project, Scope::Area),
                (None, None) => Scope::Project,
            };
            if *replace {
                replaced.insert((scope.clone(), trigger));
            }
            let at = own.entry((scope.clone(), trigger)).or_default();
            for name in definitions {
                let id: Option<i64> = conn
                    .query_row(
                        "SELECT id FROM test_definition WHERE project_id = ?1 AND name = ?2",
                        params![project_id, name.trim()],
                        |r| r.get(0),
                    )
                    .optional()?;
                let Some(id) = id else {
                    let last = Trigger::TaskCompletion;
                    if trigger <= last && postpone_to.is_none_or(|to| to <= last) {
                        missing.insert(name.trim().to_string());
                    }
                    continue;
                };
                state(at, id, *postpone_to);
                let (level, area) = match &scope {
                    Scope::Project => (Level::Project, None),
                    Scope::Area(area) => (Level::Area, Some(area.clone())),
                    Scope::Task => (Level::Task, None),
                };
                let key = (level, area, trigger, id);
                if soonest.get(&key).is_none_or(|old| *postpone_to < *old) {
                    soonest.insert(key.clone(), *postpone_to);
                    by.insert(key, workflow.definition.name.clone());
                }
            }
        }
        for (key, stated) in own {
            let into = all.entry(key).or_default();
            for (definition, to) in stated {
                match into.iter_mut().find(|(id, _)| *id == definition) {
                    // `None`, which runs now, is the least.
                    Some(old) => old.1 = old.1.min(to),
                    None => into.push((definition, to)),
                }
            }
        }
    }
    let mut scopes: BTreeMap<Scope, Vec<Rule<i64>>> = BTreeMap::new();
    for (scope, trigger) in replaced {
        scopes.entry(scope).or_default().push(Rule {
            trigger,
            mode: Mode::Replace,
            definitions: Vec::new(),
            postpone_to: None,
        });
    }
    for ((scope, trigger), stated) in all {
        let rules = scopes.entry(scope).or_default();
        rules.extend(stated.into_iter().map(|(definition, postpone_to)| Rule {
            trigger,
            mode: Mode::Add,
            definitions: vec![definition],
            postpone_to,
        }));
    }
    let mut layers = Layers {
        project: Vec::new(),
        areas: Vec::new(),
        task: Vec::new(),
    };
    for (scope, rules) in scopes {
        match scope {
            Scope::Project => layers.project = rules,
            Scope::Area(area) => layers.areas.push((area, rules)),
            Scope::Task => layers.task = rules,
        }
    }
    Ok(Required {
        layers,
        by,
        missing,
    })
}

/// Whether a workflow that was on at `event` requires any test.
pub(crate) fn any(
    conn: &Connection,
    project_id: i64,
    event: Option<i64>,
) -> Result<bool, StoreError> {
    Ok(!requiring(conn, project_id, event)?.is_empty())
}
