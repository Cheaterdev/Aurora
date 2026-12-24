//! An automation rule as a workflow of action blocks which behaves as the rule
//! did. The engine knows such a workflow by `from_rule_version`: while nobody
//! has edited it, its blocks act as a rule does (see [`Workflow::unbudgeted`]).

use super::*;
use crate::automations::{self, Action, Rule};

/// Saves the workflow that does what the rule `rule_id` does, on or off as the
/// rule is. The rule itself is left as it is, so the caller must see that only
/// one of the two acts.
///
/// The definition is not checked: what a rule names may be gone since it was
/// saved, and the workflow then fails when it acts, as the rule does.
pub fn convert_rule(
    tx: &Transaction<'_>,
    now: i64,
    project_key: &str,
    rule_id: i64,
) -> Result<Workflow, StoreError> {
    let project = get_project(tx, project_key)?;
    let rule = automations::get_rule(tx, project_key, rule_id)?;
    let since: i64 = tx.query_row(
        "SELECT since_event FROM automation WHERE id = ?1",
        [rule.id],
        |r| r.get(0),
    )?;
    let def = definition_of(&rule, free_name_for(tx, &project, &rule.name)?);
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
            now,
            since
        ],
    )?;
    let id = tx.last_insert_rowid();
    write_parts(tx, id, &def)?;
    let announce = |workflow: &Workflow, kind: &str| {
        emit_as(
            tx,
            now,
            None,
            Some(project.id),
            "workflow",
            id,
            kind,
            &payload(workflow),
        )
    };
    let mut workflow = load(tx, &project, id)?;
    announce(&workflow, "workflow.created")?;
    if rule.enabled {
        tx.execute("UPDATE workflow SET enabled = 1 WHERE id = ?1", [id])?;
        workflow = load(tx, &project, id)?;
        announce(&workflow, "workflow.enabled")?;
    }
    Ok(workflow)
}

/// The rule's name without what a workflow name may not hold, numbered when it
/// is taken.
fn free_name_for(conn: &Connection, project: &Project, name: &str) -> Result<String, StoreError> {
    let base = name.replace(['/', '\\'], "-");
    let reserved = base.eq_ignore_ascii_case("validate") || base == "." || base == "..";
    if !reserved && free_name(conn, project, &base, 0).is_ok() {
        return Ok(base);
    }
    let mut n = 2_u64;
    loop {
        let suffix = format!(" {n}");
        let kept: String = base.chars().take(MAX_NAME_CHARS - suffix.len()).collect();
        let candidate = format!("{}{suffix}", kept.trim_end());
        match free_name(conn, project, &candidate, 0) {
            Ok(()) => return Ok(candidate),
            Err(StoreError::Rejected(_)) => n += 1,
            Err(err) => return Err(err),
        }
    }
}

/// One block per action, each after the one before, so that all are applied or
/// none.
fn definition_of(rule: &Rule, name: String) -> Definition {
    // `{rule}` in a text stands for the workflow's name from now on.
    let text = |text: &str, max: usize| {
        let named = text.replace("{rule}", &rule.name);
        if name != rule.name && named.chars().count() <= max {
            named
        } else {
            text.to_string()
        }
    };
    let on = rule.trigger.event.clone();
    let mut links: Vec<Link> = Vec::new();
    let mut started: BTreeSet<String> = BTreeSet::new();
    for action in &rule.actions {
        let action = match action {
            Action::Move { column_id } => LinkAction::Move {
                column_id: *column_id,
            },
            Action::Assign { assignee_id } => LinkAction::Assign {
                assignee_id: *assignee_id,
            },
            Action::AddLabel { label_id } => LinkAction::AddLabel {
                label_id: *label_id,
            },
            Action::RemoveLabel { label_id } => LinkAction::RemoveLabel {
                label_id: *label_id,
            },
            Action::Comment { text: said } => LinkAction::Comment {
                text: text(said, MAX_TEXT_CHARS),
            },
            Action::StartAgent { agent, context } => {
                // A second start of one agent for one event is the same run.
                if !started.insert(agent.to_lowercase()) {
                    continue;
                }
                LinkAction::StartAgent {
                    agent: agent.clone(),
                    context: context.clone(),
                    message: String::new(),
                }
            }
            Action::CreateCard {
                title,
                column_id,
                type_id,
                in_initiative,
            } => LinkAction::CreateCard {
                title: text(title, crate::issues::MAX_TITLE_CHARS),
                column_id: *column_id,
                description: String::new(),
                type_id: *type_id,
                in_initiative: *in_initiative,
            },
        };
        let after = links.last().map(|l| l.key.clone());
        let head = after.is_none();
        links.push(Link {
            key: format!("step-{}", links.len() + 1),
            from: None,
            on: if head { on.clone() } else { String::new() },
            after,
            condition: if head {
                rule.condition.clone()
            } else {
                always()
            },
            action,
            to: None,
            requires_confirmation: false,
            // A block on the end of a run needs a limit to be saved; a rule's
            // own loop check is what applies while it is unedited.
            round_limit: (head && on.starts_with("run.")).then_some(1),
            settle_seconds: head.then_some(0),
        });
    }
    Definition {
        name,
        description: String::new(),
        round_limit: None,
        budget: Budget::default(),
        caps: Caps::default(),
        hold_label: None,
        burst: Burst::default(),
        plan_document: None,
        plan_label: None,
        nodes: Vec::new(),
        links,
    }
}
