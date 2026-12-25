//! The upgrade which makes the validation rules workflows of `require_tests`
//! blocks, one workflow for each scope. Nothing is queued: the workflows see
//! only the events the validation triggers have not handled yet, which the
//! rules would have seen.

use super::*;
use crate::automations;
use crate::events;
use crate::validation_policy::{Mode, Rule, TRIGGERS};
use crate::validation_triggers;

/// What the rules of one scope are about.
pub(crate) enum About<'a> {
    Project,
    Area(&'a str),
    /// A task, by number.
    Task(i64),
}

/// Runs inside the migration's transaction.
pub(crate) fn run(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let scopes: Vec<(String, String, Option<i64>, String)> = {
        let mut stmt = tx.prepare(
            "SELECT p.key, v.area, i.number, v.rules FROM validation_policy v
             JOIN project p ON p.id = v.project_id
             LEFT JOIN issue i ON i.id = v.issue_id
             WHERE v.issue_id IS NULL OR i.id IS NOT NULL
             ORDER BY p.id, i.number, v.area",
        )?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<Result<_, _>>()?
    };
    if scopes.is_empty() {
        return Ok(());
    }
    let now = crate::now_millis();
    // A missing cursor starts at the newest event, so history stays handled.
    validation_triggers::register_consumer(tx, now)?;
    let since = events::get_cursor(tx, validation_triggers::CONSUMER)?.last_event_id;
    for (key, area, number, rules) in scopes {
        let rules: Vec<Rule<i64>> = serde_json::from_str(&rules)?;
        let about = match number {
            Some(number) => About::Task(number),
            None if area.is_empty() => About::Project,
            None => About::Area(&area),
        };
        save(tx, now, &get_project(tx, &key)?, since, &about, &rules)?;
    }
    Ok(())
}

/// Saves the workflow, on, which requires what `rules` ask for; none when they
/// ask for nothing and replace nothing.
pub(crate) fn save(
    tx: &Transaction<'_>,
    now: i64,
    project: &Project,
    since: i64,
    about: &About<'_>,
    rules: &[Rule<i64>],
) -> Result<Option<i64>, StoreError> {
    let links = links_of(tx, project.id, about, rules)?;
    if links.is_empty() {
        return Ok(None);
    }
    let (name, description) = match about {
        About::Project => (
            "Tests for the project".to_string(),
            "What the whole project requires.".to_string(),
        ),
        About::Area(area) => (
            format!("Tests for area {area}"),
            format!("What the area {area} requires."),
        ),
        About::Task(number) => (
            format!("Tests for {}-{number}", project.key),
            format!("What the task {}-{number} requires.", project.key),
        ),
    };
    let name: String = name.chars().take(MAX_NAME_CHARS).collect();
    let def = Definition {
        name: super::convert::free_name_for(tx, project, name.trim_end(), 0)?,
        description: description.chars().take(MAX_DESCRIPTION_CHARS).collect(),
        round_limit: None,
        budget: Budget::default(),
        caps: Caps::default(),
        hold_label: None,
        burst: Burst::default(),
        plan_document: None,
        plan_label: None,
        nodes: Vec::new(),
        links,
    };
    let by = automations::actor_principal(tx, now)?.user_id;
    tx.execute(
        "INSERT INTO workflow (project_id, name, description, budget_json, caps_json, burst_json,
                               created_by, updated_by, created, updated, since_event, enabled)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8, ?8, ?9, 1)",
        params![
            project.id,
            def.name,
            def.description,
            serde_json::to_string(&def.budget)?,
            serde_json::to_string(&def.caps)?,
            serde_json::to_string(&def.burst)?,
            by,
            now,
            since
        ],
    )?;
    let id = tx.last_insert_rowid();
    write_parts(tx, id, &def)?;
    let workflow = load(tx, project, id)?;
    for kind in ["workflow.created", "workflow.enabled"] {
        emit_as(
            tx,
            now,
            None,
            Some(project.id),
            "workflow",
            id,
            kind,
            &payload(&workflow),
        )?;
    }
    Ok(Some(id))
}

/// The blocks that say what the rules of one scope say: for each trigger, what
/// the last rule about a definition said of it. Definitions postponed alike
/// share a block, so the rules of any scope fit in one workflow.
fn links_of(
    conn: &Connection,
    project_id: i64,
    about: &About<'_>,
    rules: &[Rule<i64>],
) -> Result<Vec<Link>, StoreError> {
    let mut links = Vec::new();
    for trigger in TRIGGERS {
        let mut replace = false;
        let mut stated: Vec<(i64, Option<Trigger>)> = Vec::new();
        for rule in rules.iter().filter(|r| r.trigger == trigger) {
            replace |= rule.mode == Mode::Replace;
            for &definition in &rule.definitions {
                match stated.iter_mut().find(|(id, _)| *id == definition) {
                    Some(old) => old.1 = rule.postpone_to,
                    None => stated.push((definition, rule.postpone_to)),
                }
            }
        }
        let mut groups: Vec<(Option<Trigger>, Vec<String>)> = Vec::new();
        for (definition, to) in stated {
            let name: Option<String> = conn
                .query_row(
                    "SELECT name FROM test_definition WHERE project_id = ?1 AND id = ?2",
                    params![project_id, definition],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(name) = name else {
                continue;
            };
            match groups.iter_mut().find(|(at, _)| *at == to) {
                Some((_, names)) => names.push(name),
                None => groups.push((to, vec![name])),
            }
        }
        let mut blocks: Vec<(Option<Trigger>, Vec<String>)> = Vec::new();
        for (to, names) in groups {
            blocks.extend(names.chunks(MAX_LINKS).map(|part| (to, part.to_vec())));
        }
        if replace && blocks.is_empty() {
            blocks.push((None, Vec::new()));
        }
        let Some(&(on, _)) = workflow_checks::EVENTS.iter().find(|(_, t)| *t == trigger) else {
            continue;
        };
        for (postpone_to, definitions) in blocks {
            let (area, issue) = match about {
                About::Project => (None, None),
                About::Area(area) => (Some((*area).to_string()), None),
                About::Task(number) => (None, Some(*number)),
            };
            links.push(Link {
                key: format!("tests-{}", links.len() + 1),
                from: None,
                on: on.to_string(),
                after: None,
                branch: None,
                condition: always(),
                action: LinkAction::RequireTests {
                    definitions,
                    replace,
                    postpone_to,
                    area,
                    issue,
                },
                to: None,
                requires_confirmation: false,
                round_limit: None,
                settle_seconds: None,
            });
        }
    }
    Ok(links)
}
