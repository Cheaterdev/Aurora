//! The upgrade which turns what exists into teams. It runs inside the
//! migration's transaction, so it happens as a whole or not at all.
//!
//! It writes in plain SQL, not through the store's readers, so that a column
//! added by a later migration cannot break it. Every event it appends is marked
//! as imported: nothing that acts on changes (runner, workflows, webhooks)
//! answers to one, so nothing starts and nobody is told of an assignment.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};

use crate::StoreError;
use crate::auth::{self, Role};
use crate::projects::{ImportedOrigin, emit_as};
use crate::teams;

/// An agent's link to an area which is not archived, in a project the agent may
/// work in.
struct Link {
    agent: i64,
    context: i64,
    model: Option<String>,
    effort: Option<String>,
}

struct Context {
    project: i64,
    project_key: String,
    name: String,
    owned: bool,
}

struct Source {
    user: i64,
    name: String,
    disabled: bool,
}

/// `(context, user of the agent) -> user of the copy`
type Copies = BTreeMap<(i64, i64), i64>;

pub(crate) fn run(tx: &Transaction<'_>) -> Result<(), StoreError> {
    let _origin = ImportedOrigin::enter();
    let now = crate::now_millis();
    let people = personal_teams(tx, now)?;
    let copies = areas(tx, now)?;
    move_cards(tx, now, &people, &copies)?;
    definitions(tx, now, &people)
}

fn personal_teams(tx: &Transaction<'_>, now: i64) -> Result<BTreeMap<i64, i64>, StoreError> {
    let people = tx
        .prepare("SELECT id FROM user WHERE kind = 'human' ORDER BY id")?
        .query_map([], |r| r.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    people
        .into_iter()
        .map(|person| Ok((person, teams::create_personal(tx, now, None, person)?)))
        .collect()
}

/// Gives each area with exactly one agent a team of its own: the agent itself
/// when it serves no other area, else a copy of it. An area has one owning
/// team, so one with several agents stays without one.
fn areas(tx: &Transaction<'_>, now: i64) -> Result<Copies, StoreError> {
    let links = tx
        .prepare(
            "SELECT l.agent_id, l.context_id, l.model, l.effort
             FROM project_context_agent l
             JOIN project_context c ON c.id = l.context_id AND c.archived = 0
             JOIN agent_project ap ON ap.agent_id = l.agent_id AND ap.project_id = c.project_id
             WHERE l.active = 1 ORDER BY l.context_id, l.agent_id",
        )?
        .query_map([], |r| {
            Ok(Link {
                agent: r.get(0)?,
                context: r.get(1)?,
                model: r.get(2)?,
                effort: r.get(3)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut agents_of: BTreeMap<i64, usize> = BTreeMap::new();
    let mut contexts_of: BTreeMap<i64, usize> = BTreeMap::new();
    for link in &links {
        *agents_of.entry(link.context).or_default() += 1;
        *contexts_of.entry(link.agent).or_default() += 1;
    }

    let mut copies = Copies::new();
    for link in links.iter().filter(|l| agents_of[&l.context] == 1) {
        let context = tx.query_row(
            "SELECT c.project_id, p.key, c.name, c.team_user_id IS NOT NULL
             FROM project_context c JOIN project p ON p.id = c.project_id WHERE c.id = ?1",
            [link.context],
            |r| {
                Ok(Context {
                    project: r.get(0)?,
                    project_key: r.get(1)?,
                    name: r.get(2)?,
                    owned: r.get(3)?,
                })
            },
        )?;
        if context.owned {
            continue;
        }
        let source = tx.query_row(
            "SELECT u.id, u.name, u.disabled FROM agent a JOIN user u ON u.id = a.user_id
             WHERE a.id = ?1",
            [link.agent],
            |r| {
                Ok(Source {
                    user: r.get(0)?,
                    name: r.get(1)?,
                    disabled: r.get(2)?,
                })
            },
        )?;
        let owner = if contexts_of[&link.agent] == 1 {
            source.user
        } else {
            let user = copy_agent(tx, now, link, &context, &source)?;
            copies.insert((link.context, source.user), user);
            user
        };
        own(tx, now, &context, link.context, owner)?;
    }
    Ok(copies)
}

/// A second registry entry with what `source` has, for one area and its
/// project only. It shares the source's limits.
fn copy_agent(
    tx: &Transaction<'_>,
    now: i64,
    link: &Link,
    context: &Context,
    source: &Source,
) -> Result<i64, StoreError> {
    let name = teams::free_name(tx, &format!("{}-{}", source.name, context.name), "")?;
    let user = auth::insert_user(tx, now, None, &name, Role::Agent, None)?.id;
    if source.disabled {
        tx.execute("UPDATE user SET disabled = 1 WHERE id = ?1", [user])?;
    }
    tx.execute(
        "INSERT INTO agent (user_id, description, command, args, model, instructions, work_dir,
             max_concurrent, timeout_seconds, on_assign, on_mention, enabled, created, updated,
             max_cost_micros, max_run_seconds, context_mode, manage_contexts,
             manage_automations, role, manage_workflows, placement, tool, auto_restart,
             default_context, duty, shares_limits_of)
         SELECT ?1, description, command, args, model, instructions, work_dir,
             max_concurrent, timeout_seconds, on_assign, on_mention, enabled, ?2, ?2,
             max_cost_micros, max_run_seconds, context_mode, manage_contexts,
             manage_automations, role, manage_workflows, placement, tool, auto_restart,
             default_context, 'owner', id
         FROM agent WHERE id = ?3",
        params![user, now, link.agent],
    )?;
    let agent = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO agent_project (agent_id, project_id) VALUES (?1, ?2)",
        params![agent, context.project],
    )?;
    let mut created = tx.query_row(
        "SELECT on_assign, on_mention, enabled, max_concurrent, timeout_seconds, context_mode,
                manage_contexts, manage_automations, manage_workflows, role, placement, tool,
                max_cost_micros, max_run_seconds
         FROM agent WHERE id = ?1",
        [agent],
        |r| {
            let mut created = json!({
                "name": name,
                "user_id": user,
                "on_assign": r.get::<_, bool>(0)?,
                "on_mention": r.get::<_, bool>(1)?,
                "enabled": r.get::<_, bool>(2)?,
                "max_concurrent": r.get::<_, i64>(3)?,
                "timeout_seconds": r.get::<_, i64>(4)?,
                "projects": [context.project_key],
                "context_mode": r.get::<_, String>(5)?,
                "manage_contexts": r.get::<_, bool>(6)?,
                "manage_automations": r.get::<_, bool>(7)?,
                "manage_workflows": r.get::<_, bool>(8)?,
                "role": r.get::<_, String>(9)?,
                "placement": r.get::<_, String>(10)?,
                "tool": r.get::<_, Option<String>>(11)?,
            });
            if let Some(cost) = r.get::<_, Option<i64>>(12)? {
                created["max_cost_micros"] = json!(cost);
            }
            if let Some(seconds) = r.get::<_, Option<i64>>(13)? {
                created["max_run_seconds"] = json!(seconds);
            }
            Ok(created)
        },
    )?;
    created["copy_of"] = json!(link.agent);
    emit_as(
        tx,
        now,
        None,
        None,
        "agent",
        agent,
        "agent.created",
        &created,
    )?;

    // The source keeps its link: whatever still names it goes on as before.
    tx.execute(
        "INSERT INTO project_context_agent (context_id, agent_id, model, effort)
         VALUES (?1, ?2, ?3, ?4)",
        params![link.context, agent, link.model, link.effort],
    )?;
    emit_as(
        tx,
        now,
        None,
        Some(context.project),
        "project_context",
        link.context,
        "project_context.agent_linked",
        &json!({ "agent_id": agent }),
    )?;

    let templates = tx
        .prepare(
            "SELECT issue_type_id, body FROM prompt_template
             WHERE agent_id = ?1 AND project_id = ?2 ORDER BY id",
        )?
        .query_map(params![link.agent, context.project], |r| {
            Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (issue_type, body) in templates {
        tx.execute(
            "INSERT INTO prompt_template
                 (agent_id, project_id, issue_type_id, body, created, updated)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
            params![agent, context.project, issue_type, body, now],
        )?;
        emit_as(
            tx,
            now,
            None,
            None,
            "agent",
            agent,
            "prompt_template.saved",
            &json!({
                "agent_id": agent,
                "project": context.project_key,
                "issue_type": issue_type,
                "created": true,
                "body": { "changed": true, "chars": body.chars().count() },
            }),
        )?;
    }
    Ok(user)
}

fn own(
    tx: &Transaction<'_>,
    now: i64,
    context: &Context,
    id: i64,
    team: i64,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE project_context SET team_user_id = ?1 WHERE id = ?2",
        params![team, id],
    )?;
    emit_as(
        tx,
        now,
        None,
        Some(context.project),
        "project_context",
        id,
        "project_context.owner_changed",
        &json!({ "from": null, "to": team }),
    )
}

/// Cards of a person go to the person's own team and keep their area. Cards of
/// an agent which was copied for their area go to the copy.
fn move_cards(
    tx: &Transaction<'_>,
    now: i64,
    people: &BTreeMap<i64, i64>,
    copies: &Copies,
) -> Result<(), StoreError> {
    let cards = tx
        .prepare(
            "SELECT id, project_id, context_id, assignee_id FROM issue
             WHERE assignee_id IS NOT NULL ORDER BY id",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (issue, project, context, from) in cards {
        let copy = context.and_then(|c| copies.get(&(c, from)));
        let Some(&to) = people.get(&from).or(copy) else {
            continue;
        };
        tx.execute(
            "UPDATE issue SET assignee_id = ?1 WHERE id = ?2",
            params![to, issue],
        )?;
        // What a workflow noted about the card is compared with the card.
        tx.execute(
            "UPDATE workflow_firing SET assignee_id = ?1 WHERE issue_id = ?2 AND assignee_id = ?3",
            params![to, issue, from],
        )?;
        emit_as(
            tx,
            now,
            None,
            Some(project),
            "issue",
            issue,
            "issue.updated",
            &json!({ "changes": { "assignee_id": { "from": from, "to": to } } }),
        )?;
    }
    Ok(())
}

/// Puts the person's own team where a stored definition names a person as
/// assignee. Actors stay people.
fn name_teams(value: &mut Value, people: &BTreeMap<i64, i64>) -> bool {
    let team = |value: &mut Value| match value.as_i64().and_then(|id| people.get(&id)) {
        Some(&team) => {
            *value = json!(team);
            true
        }
        None => false,
    };
    let mut changed = false;
    match value {
        Value::Object(map) => {
            if let Some(id) = map.get_mut("assignee_id") {
                changed |= team(id);
            }
            if map.get("field").and_then(Value::as_str) == Some("assignee_id") {
                match map.get_mut("value") {
                    Some(Value::Array(list)) => {
                        for id in list {
                            changed |= team(id);
                        }
                    }
                    Some(id) => changed |= team(id),
                    None => {}
                }
            }
            for child in map.values_mut() {
                changed |= name_teams(child, people);
            }
        }
        Value::Array(list) => {
            for child in list {
                changed |= name_teams(child, people);
            }
        }
        _ => {}
    }
    changed
}

/// The `body_json` rows of `select` (rowid first) which name a person.
fn rewrite(
    tx: &Transaction<'_>,
    select: &str,
    update: &str,
    people: &BTreeMap<i64, i64>,
) -> Result<BTreeSet<i64>, StoreError> {
    let rows = tx
        .prepare(select)?
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut touched = BTreeSet::new();
    for (row, owner, body) in rows {
        let mut body: Value = serde_json::from_str(&body)?;
        if name_teams(&mut body, people) {
            tx.execute(update, params![body.to_string(), row])?;
            touched.insert(owner);
        }
    }
    Ok(touched)
}

/// Workflows (automation rules are workflows too) and the work they have
/// waiting.
fn definitions(
    tx: &Transaction<'_>,
    now: i64,
    people: &BTreeMap<i64, i64>,
) -> Result<(), StoreError> {
    let changed = rewrite(
        tx,
        "SELECT rowid, workflow_id, body_json FROM workflow_link",
        "UPDATE workflow_link SET body_json = ?1 WHERE rowid = ?2",
        people,
    )?;
    rewrite(
        tx,
        "SELECT id, id, body_json FROM workflow_firing WHERE state IN ('pending', 'waiting')",
        "UPDATE workflow_firing SET body_json = ?1 WHERE id = ?2",
        people,
    )?;
    for id in changed {
        let found = tx
            .query_row(
                "SELECT project_id, name, enabled, version FROM workflow WHERE id = ?1",
                [id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        json!({
                            "name": r.get::<_, String>(1)?,
                            "enabled": r.get::<_, bool>(2)?,
                            "version": r.get::<_, i64>(3)?,
                        }),
                    ))
                },
            )
            .optional()?;
        if let Some((project, payload)) = found {
            emit_as(
                tx,
                now,
                None,
                Some(project),
                "workflow",
                id,
                "workflow.updated",
                &payload,
            )?;
        }
    }
    Ok(())
}
