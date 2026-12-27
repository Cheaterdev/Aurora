//! Workflows read and written as automation rules: the rule operations over the
//! workflows that stand for a rule (`workflow_rule`). A rule keeps its id and
//! its firing log. The rule grammar and its checks are in
//! [`crate::automations`].
//!
//! A workflow is listed while it is as this view or the converter wrote it, or
//! was edited into something a rule still says: one straight run of action
//! blocks on one event, and nothing else set.

use serde::{Deserialize, Serialize};

use super::convert::{definition_of, free_name_for};
use super::*;
use crate::automations::{
    self, Action, LastFiring, NewRule, Rule, RulePatch, TestRequest, TestResult, Trigger,
};

pub use crate::automations::list_firings;

/// What `workflow_rule.rule_json` holds.
#[derive(Serialize, Deserialize)]
struct Stored {
    name: String,
    trigger: Trigger,
    condition: Value,
    actions: Vec<Action>,
}

fn stored_json(rule: &Rule) -> Result<String, StoreError> {
    Ok(serde_json::to_string(&Stored {
        name: rule.name.clone(),
        trigger: rule.trigger.clone(),
        condition: rule.condition.clone(),
        actions: rule.actions.clone(),
    })?)
}

fn action_of(action: &LinkAction) -> Option<Action> {
    Some(match action.clone() {
        LinkAction::Move { column_id } => Action::Move { column_id },
        LinkAction::Assign { assignee_id } => Action::Assign { assignee_id },
        LinkAction::AddLabel { label_id } => Action::AddLabel { label_id },
        LinkAction::RemoveLabel { label_id } => Action::RemoveLabel { label_id },
        LinkAction::Comment { text } => Action::Comment { text },
        LinkAction::StartAgent { agent, context, .. } => Action::StartAgent { agent, context },
        LinkAction::CreateCard {
            title,
            column_id,
            type_id,
            in_initiative,
            ..
        } => Action::CreateCard {
            title,
            column_id,
            type_id,
            in_initiative,
        },
        LinkAction::StartNode
        | LinkAction::Delegate
        | LinkAction::SendWebhook { .. }
        | LinkAction::RunTest { .. }
        | LinkAction::RequireTests { .. }
        | LinkAction::RefuseMove { .. }
        | LinkAction::AskTeam { .. } => {
            return None;
        }
    })
}

/// The rule that says all `def` says, if one does: the one whose workflow is
/// `def` again, whatever its links are called.
fn expressed(def: &Definition) -> Option<Stored> {
    let head = def.links.iter().find(|l| l.after.is_none())?;
    let mut chain = vec![head.clone()];
    chain.extend(def.followers(&head.key));
    if chain.len() != def.links.len()
        || chain.len() > automations::MAX_ACTIONS
        || !automations::TRIGGERS.contains(&head.on.as_str())
        || automations::check_condition(&head.condition).is_err()
    {
        return None;
    }
    let stored = Stored {
        name: def.name.clone(),
        trigger: Trigger {
            event: head.on.clone(),
        },
        condition: head.condition.clone(),
        actions: chain
            .iter()
            .map(|l| action_of(&l.action))
            .collect::<Option<_>>()?,
    };
    for (n, link) in chain.iter_mut().enumerate() {
        link.key = format!("step-{}", n + 1);
        link.after = (n > 0).then(|| format!("step-{n}"));
    }
    let again = definition_of(
        &stored.name,
        &stored.trigger.event,
        &stored.condition,
        &stored.actions,
        def.name.clone(),
    );
    let mut written = def.clone();
    written.links = chain;
    (again == written).then_some(stored)
}

/// The rule a workflow with the id `rule_id` stands for, if it still does.
fn rule_of(
    conn: &Connection,
    rule_id: i64,
    workflow: &Workflow,
    json: &str,
) -> Result<Option<Rule>, StoreError> {
    let stored = if workflow.unbudgeted() {
        Some(serde_json::from_str::<Stored>(json)?)
    } else {
        expressed(&workflow.definition)
    };
    let Some(stored) = stored else {
        return Ok(None);
    };
    let last_firing = conn
        .query_row(
            "SELECT time, outcome FROM automation_firing WHERE rule_id = ?1
             ORDER BY id DESC LIMIT 1",
            [rule_id],
            |r| {
                Ok(LastFiring {
                    time: r.get(0)?,
                    outcome: r.get(1)?,
                })
            },
        )
        .optional()?;
    Ok(Some(Rule {
        id: rule_id,
        project: workflow.project.clone(),
        name: stored.name,
        enabled: workflow.enabled,
        trigger: stored.trigger,
        condition: stored.condition,
        actions: stored.actions,
        created_by: workflow.created_by,
        created: workflow.created,
        updated: workflow.updated,
        last_firing,
    }))
}

/// The project's rules with their workflows, by rule id; `only` narrows to one.
fn entries(
    conn: &Connection,
    project: &Project,
    only: Option<i64>,
) -> Result<Vec<(Workflow, Rule)>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT r.rule_id, r.workflow_id, r.rule_json FROM workflow_rule r
         JOIN workflow w ON w.id = r.workflow_id
         WHERE w.project_id = ?1 AND (?2 IS NULL OR r.rule_id = ?2)
         ORDER BY r.rule_id",
    )?;
    let rows = stmt
        .query_map(params![project.id, only], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?))
        })?
        .collect::<Result<Vec<(i64, i64, String)>, _>>()?;
    let mut found = Vec::new();
    for (rule_id, workflow_id, json) in rows {
        let workflow = load(conn, project, workflow_id)?;
        if let Some(rule) = rule_of(conn, rule_id, &workflow, &json)? {
            found.push((workflow, rule));
        }
    }
    Ok(found)
}

fn entry(conn: &Connection, project: &Project, id: i64) -> Result<(Workflow, Rule), StoreError> {
    entries(conn, project, Some(id))?
        .pop()
        .ok_or_else(|| not_found("automation"))
}

/// The rule the workflow `workflow_id` stands for now, if any.
pub(crate) fn standing_for(
    conn: &Connection,
    workflow_id: i64,
) -> Result<Option<(i64, Rule)>, StoreError> {
    let found: Option<(i64, String, i64)> = conn
        .query_row(
            "SELECT r.rule_id, p.key, w.project_id FROM workflow_rule r
             JOIN workflow w ON w.id = r.workflow_id
             JOIN project p ON p.id = w.project_id WHERE w.id = ?1",
            [workflow_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((rule_id, key, project_id)) = found else {
        return Ok(None);
    };
    let project = get_project(conn, &key)?;
    Ok(entries(conn, &project, Some(rule_id))?
        .pop()
        .map(|(_, rule)| (project_id, rule)))
}

/// A workflow that stands for a rule is changed only by someone who may also
/// manage rules, so managing workflows alone gives no right over a rule.
pub(super) fn guard(
    conn: &Connection,
    actor: &Principal,
    project: &Project,
    workflow_id: i64,
) -> Result<(), StoreError> {
    let taken_over: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow_rule WHERE workflow_id = ?1)",
        [workflow_id],
        |r| r.get(0),
    )?;
    if !taken_over {
        return Ok(());
    }
    // For rules an extension's permission is otherwise checked only where the
    // request enters, and a request for a workflow asks for another one.
    match crate::extensions::grant_of(conn, actor.user_id)? {
        Some(grant) if !grant.permissions.contains("automations.manage") => {
            Err(Rejection::Forbidden(
                "this workflow is an automation rule: changing it needs automations.manage".into(),
            )
            .into())
        }
        _ => automations::require_manager(conn, actor, project),
    }
}

/// Writes the workflow of `rule`, under the rule's id and on or off as it is.
/// The definition is not checked: what a rule names may be gone since it was
/// saved, and the workflow then fails when it acts, as the rule does.
pub(super) fn save_new(
    tx: &Transaction<'_>,
    now: i64,
    by: Option<i64>,
    project: &Project,
    rule: &Rule,
    since: i64,
) -> Result<Workflow, StoreError> {
    let def = definition_of(
        &rule.name,
        &rule.trigger.event,
        &rule.condition,
        &rule.actions,
        free_name_for(tx, project, &rule.name, 0)?,
    );
    tx.execute(
        "INSERT INTO workflow (project_id, name, description, budget_json, caps_json, burst_json,
                               created_by, updated_by, created, updated, since_event,
                               from_rule_version)
         VALUES (?1, ?2, '', ?3, ?4, ?5, ?6, ?6, ?7, ?8, ?9, 1)",
        params![
            project.id,
            def.name,
            serde_json::to_string(&def.budget)?,
            serde_json::to_string(&def.caps)?,
            serde_json::to_string(&def.burst)?,
            rule.created_by,
            rule.created,
            rule.updated,
            since
        ],
    )?;
    let id = tx.last_insert_rowid();
    write_parts(tx, id, &def)?;
    tx.execute(
        "INSERT INTO workflow_rule (rule_id, workflow_id, rule_json) VALUES (?1, ?2, ?3)",
        params![rule.id, id, stored_json(rule)?],
    )?;
    let announce = |workflow: &Workflow, kind: &str| {
        emit_as(
            tx,
            now,
            by,
            Some(project.id),
            "workflow",
            id,
            kind,
            &payload(workflow),
        )
    };
    let mut workflow = load(tx, project, id)?;
    announce(&workflow, "workflow.created")?;
    if rule.enabled {
        tx.execute("UPDATE workflow SET enabled = 1 WHERE id = ?1", [id])?;
        workflow = load(tx, project, id)?;
        announce(&workflow, "workflow.enabled")?;
    }
    Ok(workflow)
}

pub fn get_rule(conn: &Connection, project_key: &str, id: i64) -> Result<Rule, StoreError> {
    // As for rules, a project that does not exist has no such rule.
    let project = get_project(conn, project_key).map_err(|_| not_found("automation"))?;
    Ok(entry(conn, &project, id)?.1)
}

pub fn list_rules(conn: &Connection, project_key: &str) -> Result<Vec<Rule>, StoreError> {
    let project = get_project(conn, project_key)?;
    Ok(entries(conn, &project, None)?
        .into_iter()
        .map(|(_, rule)| rule)
        .collect())
}

fn free_rule_name(
    conn: &Connection,
    project: &Project,
    name: &str,
    except: i64,
) -> Result<(), StoreError> {
    let taken = entries(conn, project, None)?
        .iter()
        .any(|(_, rule)| rule.id != except && rule.name.eq_ignore_ascii_case(name));
    if taken {
        return Err(conflict(format!(
            "project {} already has a rule named {name}",
            project.key
        )));
    }
    Ok(())
}

/// One above every id a rule has had, so that no log is taken over.
fn next_rule_id(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT COALESCE(MAX(seq), 0) + 1 FROM sqlite_sequence
         WHERE name IN ('automation', 'workflow_rule')",
        [],
        |r| r.get(0),
    )?)
}

pub fn create_rule(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    new: NewRule,
) -> Result<Rule, StoreError> {
    let project = get_project(tx, project_key)?;
    automations::require_manager(tx, actor, &project)?;
    let checked = automations::check(
        tx,
        &project,
        &new.name,
        new.trigger,
        new.condition,
        &new.actions,
    )?;
    free_rule_name(tx, &project, &checked.name, 0)?;
    let rule = Rule {
        id: next_rule_id(tx)?,
        project: project.key.clone(),
        name: checked.name,
        enabled: new.enabled.unwrap_or(true),
        trigger: checked.trigger,
        condition: checked.condition,
        actions: checked.actions,
        created_by: actor.user_id,
        created: now,
        updated: now,
        last_firing: None,
    };
    let since = crate::events::latest_event_id(tx)?;
    save_new(tx, now, Some(actor.user_id), &project, &rule, since)?;
    Ok(entry(tx, &project, rule.id)?.1)
}

/// The workflow takes the rule's blocks again and acts as a rule again.
pub fn update_rule(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    patch: RulePatch,
) -> Result<Rule, StoreError> {
    let project = get_project(tx, project_key)?;
    automations::require_manager(tx, actor, &project)?;
    let (workflow, current) = entry(tx, &project, id)?;
    let current_actions: Vec<Value> = current
        .actions
        .iter()
        .map(serde_json::to_value)
        .collect::<Result<_, _>>()?;
    let checked = automations::check(
        tx,
        &project,
        patch.name.as_deref().unwrap_or(&current.name),
        patch.trigger.unwrap_or(current.trigger.clone()),
        Some(patch.condition.unwrap_or(current.condition.clone())),
        patch.actions.as_deref().unwrap_or(&current_actions),
    )?;
    free_rule_name(tx, &project, &checked.name, id)?;
    let workflow_name = if checked.name == current.name {
        workflow.definition.name.clone()
    } else {
        free_name_for(tx, &project, &checked.name, workflow.id)?
    };
    let def = definition_of(
        &checked.name,
        &checked.trigger.event,
        &checked.condition,
        &checked.actions,
        workflow_name,
    );
    tx.execute(
        "UPDATE workflow SET name = ?1, version = version + 1, from_rule_version = version + 1,
                             updated_by = ?2, updated = ?3
         WHERE id = ?4",
        params![def.name, actor.user_id, now, workflow.id],
    )?;
    write_parts(tx, workflow.id, &def)?;
    let rule = Rule {
        name: checked.name,
        trigger: checked.trigger,
        condition: checked.condition,
        actions: checked.actions,
        ..current
    };
    tx.execute(
        "UPDATE workflow_rule SET rule_json = ?1 WHERE rule_id = ?2",
        params![stored_json(&rule)?, id],
    )?;
    if !is_agent(actor) {
        crate::workflow_engine::resolve_markers(tx, workflow.id)?;
    }
    let workflow = load(tx, &project, workflow.id)?;
    emit(tx, now, actor, &project, &workflow, "workflow.updated")?;
    Ok(entry(tx, &project, id)?.1)
}

/// Turns a rule on or off, with the rights rules have: an agent that manages
/// rules may turn one on. No change, no event. A pause of the workflow stays.
pub fn set_enabled(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    enabled: bool,
) -> Result<Rule, StoreError> {
    let project = get_project(tx, project_key)?;
    automations::require_manager(tx, actor, &project)?;
    let (workflow, current) = entry(tx, &project, id)?;
    if current.enabled == enabled {
        return Ok(current);
    }
    // An edited workflow acts as a rule again once a rule operation takes it.
    tx.execute(
        "UPDATE workflow SET enabled = ?1, since_event = ?2, updated = ?3, updated_by = ?4,
                             off_reason = '', from_rule_version = version
         WHERE id = ?5",
        params![
            enabled,
            crate::events::latest_event_id(tx)?,
            now,
            actor.user_id,
            workflow.id
        ],
    )?;
    tx.execute(
        "UPDATE workflow_rule SET rule_json = ?1 WHERE rule_id = ?2",
        params![stored_json(&current)?, id],
    )?;
    let workflow = load(tx, &project, workflow.id)?;
    let kind = if enabled {
        "workflow.enabled"
    } else {
        "workflow.disabled"
    };
    emit(tx, now, actor, &project, &workflow, kind)?;
    Ok(entry(tx, &project, id)?.1)
}

/// Deletes the rule's workflow; the firing log stays. Refused while the
/// workflow is paused.
pub fn delete_rule(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
) -> Result<(), StoreError> {
    let project = get_project(tx, project_key)?;
    automations::require_manager(tx, actor, &project)?;
    let (workflow, _) = entry(tx, &project, id)?;
    if workflow.paused.is_some() {
        return Err(conflict("the workflow is paused; resume it first"));
    }
    crate::workflow_engine::resolve_markers(tx, workflow.id)?;
    tx.execute("DELETE FROM workflow WHERE id = ?1", [workflow.id])?;
    emit(tx, now, actor, &project, &workflow, "workflow.deleted")
}

/// The dry run, a saved rule being one of this view.
pub fn test_rule(
    conn: &Connection,
    project_key: &str,
    request: TestRequest,
) -> Result<TestResult, StoreError> {
    automations::test_with(conn, project_key, request, get_rule)
}
