//! A workflow as a template: one data file that another project can import.
//!
//! The file is the definition with everything that belongs to the source
//! project taken out. Nodes keep their role and lose their agent; columns,
//! labels, issue types and agents named by id become references that the
//! importing project resolves. Agents' configuration, keys, runs and activity
//! are never read, and text shaped like an API key is redacted. What cannot be
//! carried (single cards, other projects, people) refuses the export.
//!
//! An import saves an ordinary workflow of the target project, turned off. It
//! keeps no tie to the file, so editing it changes nothing elsewhere.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::StoreError;
use crate::agents::{self, NewAgent};
use crate::auth::Principal;
use crate::projects::{Project, invalid};
use crate::workflows::{
    self, Draft, MAX_DEFINITION_BYTES, MAX_DESCRIPTION_CHARS, MAX_NAME_CHARS, Workflow,
};

pub const FORMAT: &str = "aurora.workflow-template";
pub const FORMAT_VERSION: i64 = 1;
pub const MAX_TEMPLATE_VERSION: i64 = 1_000_000_000;
/// Stands for the importing project in a node's project scope.
const OWN_PROJECT: &str = "$own";

/// The data file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Template {
    pub format: String,
    pub format_version: i64,
    pub name: String,
    pub version: i64,
    #[serde(default)]
    pub description: String,
    /// The roles an import has to give an agent, one per distinct node role.
    /// An import reads them from the nodes, not from this list.
    #[serde(default)]
    pub roles: Vec<String>,
    /// The definition without name, description, agents and planning document.
    pub workflow: Map<String, Value>,
}

/// What the file calls itself. Absent: the workflow's name, version and
/// description.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportOptions {
    pub name: Option<String>,
    pub version: Option<i64>,
    pub description: Option<String>,
}

/// Who plays a role: an agent's name, or `{"create": {..}}` to register one.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Binding {
    Agent(String),
    Create(CreateBinding),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBinding {
    pub create: Box<NewAgent>,
}

/// The body of an import.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Import {
    pub template: Value,
    /// By role, ignoring case.
    #[serde(default)]
    pub roles: BTreeMap<String, Binding>,
    /// The new workflow's name. Absent: the template's.
    #[serde(default)]
    pub name: Option<String>,
    /// A document of the target project; needed when the template has a plan.
    #[serde(default)]
    pub plan_document: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Imported {
    pub workflow: Workflow,
    pub template: String,
    pub template_version: i64,
    /// The agents the import registered.
    pub created_agents: Vec<String>,
}

// ---- references ----

/// What a place in a definition names.
#[derive(Debug, Clone, Copy)]
enum Target {
    Column,
    Label,
    IssueType,
    AgentName,
    AgentId,
    AgentUser,
}

impl Target {
    /// The key of the reference object in a file.
    fn tag(self) -> &'static str {
        match self {
            Target::Column => "$column",
            Target::Label => "$label",
            Target::IssueType => "$type",
            Target::AgentName => "$agent",
            Target::AgentId => "$agent_id",
            Target::AgentUser => "$agent_user",
        }
    }

    fn of_field(field: &str) -> Option<Target> {
        Some(match field {
            "column_id" | "from_column_id" | "to_column_id" => Target::Column,
            "labels" => Target::Label,
            "type_id" => Target::IssueType,
            "run_agent" => Target::AgentName,
            "run_agent_id" => Target::AgentId,
            "assignee_id" | "actor_id" => Target::AgentUser,
            _ => return None,
        })
    }
}

/// Where a reference is: its path, and the node its link leads from.
struct Place<'a> {
    path: String,
    from: Option<&'a str>,
}

type Swap<'a> = dyn FnMut(&mut Value, Target, &Place<'_>) -> Result<(), StoreError> + 'a;

/// Calls `swap` on every value of a definition that names something of its
/// project. Export and import share it, so neither can miss a place.
fn each_reference(def: &mut Map<String, Value>, swap: &mut Swap<'_>) -> Result<(), StoreError> {
    for field in ["hold_label", "plan_label"] {
        if let Some(value) = def.get_mut(field).filter(|v| !v.is_null()) {
            let place = Place {
                path: field.into(),
                from: None,
            };
            swap(value, Target::Label, &place)?;
        }
    }
    for (i, node) in list_mut(def, "nodes").iter_mut().enumerate() {
        let labels = node.pointer_mut("/scope/labels");
        for value in labels.and_then(Value::as_array_mut).into_iter().flatten() {
            let place = Place {
                path: format!("nodes[{i}].scope.labels"),
                from: None,
            };
            swap(value, Target::Label, &place)?;
        }
    }
    for (i, link) in list_mut(def, "links").iter_mut().enumerate() {
        let from = link.get("from").and_then(Value::as_str).map(String::from);
        if let Some(value) = link.pointer_mut("/action/column_id") {
            let place = Place {
                path: format!("links[{i}].action.column_id"),
                from: from.as_deref(),
            };
            swap(value, Target::Column, &place)?;
        }
        if let Some(condition) = link.get_mut("condition") {
            let place = Place {
                path: format!("links[{i}].condition"),
                from: from.as_deref(),
            };
            condition_references(condition, &place, swap, 0)?;
        }
    }
    Ok(())
}

fn condition_references(
    condition: &mut Value,
    place: &Place<'_>,
    swap: &mut Swap<'_>,
    depth: usize,
) -> Result<(), StoreError> {
    // Far deeper than the grammar allows; only stops a hostile file.
    if depth > 16 {
        return Err(refused(&place.path, "the condition is nested too deeply"));
    }
    let Some(map) = condition.as_object_mut() else {
        return Ok(());
    };
    for key in ["all", "any"] {
        let parts = map.get_mut(key).and_then(Value::as_array_mut);
        for part in parts.into_iter().flatten() {
            condition_references(part, place, swap, depth + 1)?;
        }
    }
    if let Some(inner) = map.get_mut("not") {
        condition_references(inner, place, swap, depth + 1)?;
    }
    let Some(field) = map.get("field").and_then(Value::as_str).map(String::from) else {
        return Ok(());
    };
    let Some(value) = map.get_mut("value") else {
        return Ok(());
    };
    let values: Vec<&mut Value> = match value {
        Value::Array(items) => items.iter_mut().collect(),
        one => vec![one],
    };
    if let Some(target) = Target::of_field(&field) {
        for value in values {
            if !value.is_null() {
                swap(value, target, place)?;
            }
        }
    } else if field.starts_with("payload.") && values.iter().any(|v| v.is_number()) {
        return Err(refused(
            &place.path,
            format!("a template cannot carry a number compared with {field}: it may be an id"),
        ));
    }
    Ok(())
}

fn list_mut<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut [Value] {
    match map.get_mut(key) {
        Some(Value::Array(items)) => items,
        _ => &mut [],
    }
}

fn refused(path: &str, message: impl std::fmt::Display) -> StoreError {
    invalid(format!("the template is refused: {path}: {message}"))
}

fn role_key(role: &str) -> String {
    role.trim().to_lowercase()
}

/// The distinct roles of the nodes, in node order, as first written.
fn roles_of(def: &Map<String, Value>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    def.get("nodes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|node| node.get("role").and_then(Value::as_str))
        .filter(|role| seen.insert(role_key(role)))
        .map(|role| role.trim().to_string())
        .collect()
}

// ---- export ----

/// The columns of a state type, in board order.
fn columns_of(conn: &Connection, project: i64, state: &str) -> Result<Vec<i64>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id FROM \"column\" WHERE project_id = ?1 AND state_type = ?2
         ORDER BY position, id",
    )?;
    let ids = stmt.query_map(params![project, state], |r| r.get(0))?;
    Ok(ids.collect::<Result<_, _>>()?)
}

fn portable(
    conn: &Connection,
    project: &Project,
    // (node key, role, agent name)
    cast: &[(String, String, String)],
    value: &Value,
    target: Target,
    place: &Place<'_>,
) -> Result<Value, StoreError> {
    let unknown = || {
        refused(
            &place.path,
            format!("{value} names nothing of this project that a template can carry"),
        )
    };
    let text = |sql: &str, id: i64| -> Result<Option<String>, StoreError> {
        Ok(conn
            .query_row(sql, params![id, project.id], |r| r.get(0))
            .optional()?)
    };
    let reference = match target {
        Target::Column => {
            let id = value.as_i64().ok_or_else(unknown)?;
            let state = text(
                "SELECT state_type FROM \"column\" WHERE id = ?1 AND project_id = ?2",
                id,
            )?
            .ok_or_else(unknown)?;
            let nth = columns_of(conn, project.id, &state)?
                .iter()
                .position(|c| *c == id)
                .ok_or_else(unknown)?;
            json!({ "state_type": state, "nth": nth })
        }
        Target::Label | Target::IssueType => {
            let id = value.as_i64().ok_or_else(unknown)?;
            let sql = if matches!(target, Target::Label) {
                "SELECT name FROM label WHERE id = ?1 AND project_id = ?2"
            } else {
                "SELECT name FROM issue_type WHERE id = ?1 AND project_id = ?2"
            };
            json!(text(sql, id)?.ok_or_else(unknown)?)
        }
        Target::AgentName | Target::AgentId | Target::AgentUser => {
            let name: Option<String> = match target {
                Target::AgentName => value.as_str().map(String::from),
                _ => {
                    let id = value.as_i64().ok_or_else(unknown)?;
                    let sql = if matches!(target, Target::AgentId) {
                        "SELECT u.name FROM agent a JOIN user u ON u.id = a.user_id
                         WHERE a.id = ?1"
                    } else {
                        "SELECT u.name FROM agent a JOIN user u ON u.id = a.user_id
                         WHERE a.user_id = ?1"
                    };
                    conn.query_row(sql, [id], |r| r.get(0)).optional()?
                }
            };
            let plays = |name: &str| {
                let mut mine = cast
                    .iter()
                    .filter(|(_, _, agent)| agent.eq_ignore_ascii_case(name));
                // An agent with several roles means the one the link leads from.
                mine.clone()
                    .find(|(node, _, _)| Some(node.as_str()) == place.from)
                    .or_else(|| mine.next())
            };
            let (_, role, _) = name.as_deref().and_then(plays).ok_or_else(|| {
                refused(
                    &place.path,
                    "it names a person or an agent that fills no role of the workflow",
                )
            })?;
            json!(role)
        }
    };
    Ok(json!({ target.tag(): reference }))
}

fn redact(value: &mut Value) {
    match value {
        Value::String(text) => *text = crate::runs::redact_keys(text),
        Value::Array(items) => items.iter_mut().for_each(redact),
        Value::Object(map) => map.values_mut().for_each(redact),
        _ => {}
    }
}

fn check_heading(name: &str, version: i64, description: &str) -> Result<(), StoreError> {
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(refused(
            "name",
            format!("must be 1-{MAX_NAME_CHARS} characters without control characters"),
        ));
    }
    if !(1..=MAX_TEMPLATE_VERSION).contains(&version) {
        return Err(refused(
            "version",
            format!("must be 1-{MAX_TEMPLATE_VERSION}"),
        ));
    }
    if description.chars().count() > MAX_DESCRIPTION_CHARS || description.contains('\0') {
        return Err(refused(
            "description",
            format!("must be at most {MAX_DESCRIPTION_CHARS} characters"),
        ));
    }
    Ok(())
}

/// A workflow of the project as a template. Changes nothing.
pub fn export(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
    name: &str,
    options: ExportOptions,
) -> Result<Template, StoreError> {
    let workflow = workflows::get_workflow(conn, actor, project_key, name)?;
    let project = crate::projects::get_project(conn, project_key)?;
    let definition = &workflow.definition;
    let cast: Vec<(String, String, String)> = definition
        .nodes
        .iter()
        .map(|n| (n.key.clone(), n.role.trim().to_string(), n.agent.clone()))
        .collect();

    let Value::Object(mut body) = serde_json::to_value(definition)? else {
        return Err(invalid("the workflow cannot be written as a template"));
    };
    for field in ["name", "description", "plan_document"] {
        body.remove(field);
    }
    for (i, node) in list_mut(&mut body, "nodes").iter_mut().enumerate() {
        let Some(node) = node.as_object_mut() else {
            continue;
        };
        node.remove("agent");
        node.remove("create_context");
        let Some(scope) = node.get_mut("scope").and_then(Value::as_object_mut) else {
            continue;
        };
        let filled = |key: &str| {
            scope
                .get(key)
                .and_then(Value::as_array)
                .is_some_and(|list| !list.is_empty())
        };
        if filled("cards") {
            return Err(refused(
                &format!("nodes[{i}].scope.cards"),
                "single cards cannot be carried to another project; remove them first",
            ));
        }
        if filled("projects") {
            let only_own = scope["projects"]
                .as_array()
                .into_iter()
                .flatten()
                .all(|p| p.as_str() == Some(project.key.as_str()));
            if !only_own {
                return Err(refused(
                    &format!("nodes[{i}].scope.projects"),
                    "other projects cannot be carried to another project; remove them first",
                ));
            }
            scope.insert("projects".into(), json!([OWN_PROJECT]));
        }
    }
    each_reference(&mut body, &mut |value, target, place| {
        *value = portable(conn, &project, &cast, value, target, place)?;
        Ok(())
    })?;

    let name = options.name.unwrap_or_else(|| definition.name.clone());
    let version = options.version.unwrap_or(workflow.version);
    let description = options
        .description
        .unwrap_or_else(|| definition.description.clone());
    let name = name.trim();
    check_heading(name, version, &description)?;
    let roles = roles_of(&body);
    let mut file = Value::Object(body);
    redact(&mut file);
    let Value::Object(body) = file else {
        return Err(invalid("the workflow cannot be written as a template"));
    };
    Ok(Template {
        format: FORMAT.into(),
        format_version: FORMAT_VERSION,
        name: crate::runs::redact_keys(name),
        version,
        description: crate::runs::redact_keys(&description),
        roles: roles.iter().map(|r| crate::runs::redact_keys(r)).collect(),
        workflow: body,
    })
}

// ---- import ----

fn read_template(raw: &Value) -> Result<Template, StoreError> {
    if raw.to_string().len() > 2 * MAX_DEFINITION_BYTES {
        return Err(refused("template", "the file is too large"));
    }
    let template: Template =
        serde_json::from_value(raw.clone()).map_err(|err| refused("template", err))?;
    if template.format != FORMAT || template.format_version != FORMAT_VERSION {
        return Err(refused(
            "format",
            format!("expected {FORMAT:?} with format_version {FORMAT_VERSION}"),
        ));
    }
    check_heading(
        template.name.trim(),
        template.version,
        &template.description,
    )?;
    for field in ["name", "description", "plan_document"] {
        if template.workflow.contains_key(field) {
            return Err(refused(
                &format!("workflow.{field}"),
                "does not belong in a template",
            ));
        }
    }
    Ok(template)
}

/// The enabled or disabled agents registered for the project, by name.
fn agents_of(conn: &Connection, project: i64) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT u.name FROM agent a JOIN user u ON u.id = a.user_id
         JOIN agent_project ap ON ap.agent_id = a.id
         WHERE ap.project_id = ?1 ORDER BY u.name",
    )?;
    let names = stmt.query_map([project], |r| r.get(0))?;
    Ok(names.collect::<Result<_, _>>()?)
}

/// The agent each role gets, by role key; registers the ones to create. Refused
/// unless every role, and nothing else, is mapped.
fn cast_roles(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    roles: &[String],
    bindings: BTreeMap<String, Binding>,
) -> Result<(BTreeMap<String, String>, Vec<String>), StoreError> {
    let mut given = BTreeMap::new();
    for (role, binding) in bindings {
        if given.insert(role_key(&role), binding).is_some() {
            return Err(refused("roles", format!("role {role:?} is mapped twice")));
        }
    }
    let unmapped: Vec<&str> = roles
        .iter()
        .filter(|r| !given.contains_key(&role_key(r)))
        .map(String::as_str)
        .collect();
    if !unmapped.is_empty() {
        let known = agents_of(tx, project.id)?;
        let known = if known.is_empty() {
            "none".to_string()
        } else {
            known.join(", ")
        };
        return Err(invalid(format!(
            "every role needs an agent before this template can be imported; not mapped: {}. \
             Agents of project {}: {known}. Give each role an agent name, or \
             {{\"create\": {{..}}}} to register a new one",
            unmapped.join(", "),
            project.key
        )));
    }
    let wanted: BTreeSet<String> = roles.iter().map(|r| role_key(r)).collect();
    if let Some(extra) = given.keys().find(|key| !wanted.contains(*key)) {
        return Err(refused(
            "roles",
            format!("the template has no role {extra:?}"),
        ));
    }

    let mut cast = BTreeMap::new();
    let mut created = Vec::new();
    let mut named = Vec::new();
    // New agents first, so another role may name one of them.
    for (role, binding) in given {
        match binding {
            Binding::Create(CreateBinding { create }) => {
                let mut new = *create;
                if !new.projects.contains(&project.key) {
                    new.projects.push(project.key.clone());
                }
                let agent = agents::create_agent(tx, now, actor, new)?;
                created.push(agent.name.clone());
                cast.insert(role, agent.name);
            }
            Binding::Agent(name) => named.push((role, name)),
        }
    }
    let known = agents_of(tx, project.id)?;
    for (role, name) in named {
        let agent = known
            .iter()
            .find(|k| k.to_lowercase() == name.trim().to_lowercase())
            .ok_or_else(|| {
                refused(
                    "roles",
                    format!(
                        "role {role:?}: {name:?} is not an agent of project {}",
                        project.key
                    ),
                )
            })?;
        cast.insert(role, agent.clone());
    }
    Ok((cast, created))
}

fn local(
    conn: &Connection,
    project: &Project,
    cast: &BTreeMap<String, String>,
    value: &Value,
    target: Target,
    place: &Place<'_>,
) -> Result<Value, StoreError> {
    let reference = value
        .as_object()
        .filter(|map| map.len() == 1)
        .and_then(|map| map.get(target.tag()))
        .ok_or_else(|| {
            refused(
                &place.path,
                format!("expected a {:?} reference, found {value}", target.tag()),
            )
        })?;
    let missing = |what: String| {
        refused(
            &place.path,
            format!("project {} has no {what}", project.key),
        )
    };
    if matches!(target, Target::Column) {
        let state = reference.get("state_type").and_then(Value::as_str);
        let nth = reference.get("nth").and_then(Value::as_u64);
        let (Some(state), Some(nth)) = (state, nth) else {
            return Err(refused(&place.path, "a column needs state_type and nth"));
        };
        let columns = columns_of(conn, project.id, state)?;
        let nth = usize::try_from(nth).unwrap_or(usize::MAX);
        // Fewer columns of the type than the source had: the last one.
        let id = columns
            .get(nth)
            .or_else(|| columns.last())
            .ok_or_else(|| missing(format!("column of state type {state:?}")))?;
        return Ok(json!(id));
    }
    let name = reference
        .as_str()
        .ok_or_else(|| refused(&place.path, "a reference needs a name"))?;
    let id = |sql: &str| -> Result<Option<i64>, StoreError> {
        Ok(conn
            .query_row(sql, params![project.id, name], |r| r.get(0))
            .optional()?)
    };
    Ok(match target {
        Target::Label => json!(
            id(
                "SELECT id FROM label WHERE project_id = ?1 AND name = ?2 COLLATE NOCASE
                ORDER BY name != ?2, id"
            )?
            .ok_or_else(|| missing(format!("label {name:?}; create it first")))?
        ),
        Target::IssueType => json!(
            id(
                "SELECT id FROM issue_type WHERE project_id = ?1 AND name = ?2 COLLATE NOCASE
                ORDER BY name != ?2, id"
            )?
            .ok_or_else(|| missing(format!("issue type {name:?}; create it first")))?
        ),
        _ => {
            let agent = cast
                .get(&role_key(name))
                .ok_or_else(|| refused(&place.path, format!("no node has the role {name:?}")))?;
            if matches!(target, Target::AgentName) {
                json!(agent)
            } else {
                let (agent_id, user_id): (i64, i64) = conn.query_row(
                    "SELECT a.id, a.user_id FROM agent a JOIN user u ON u.id = a.user_id
                     WHERE u.name = ?1",
                    [agent],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                if matches!(target, Target::AgentId) {
                    json!(agent_id)
                } else {
                    json!(user_id)
                }
            }
        }
    })
}

/// Saves the template as a new workflow of the project, turned off. Nothing is
/// written, no agent either, unless the whole import succeeds.
pub fn import(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    request: Import,
) -> Result<Imported, StoreError> {
    let project = workflows::managed(tx, actor, project_key)?;
    let template = read_template(&request.template)?;
    let mut body = template.workflow.clone();
    let roles = roles_of(&body);
    let (cast, created_agents) = cast_roles(tx, now, actor, &project, &roles, request.roles)?;

    for (i, node) in list_mut(&mut body, "nodes").iter_mut().enumerate() {
        let at = format!("nodes[{i}]");
        let node = node
            .as_object_mut()
            .ok_or_else(|| refused(&at, "a node is an object"))?;
        if node.contains_key("agent") {
            return Err(refused(&at, "a template names roles, not agents"));
        }
        let agent = node
            .get("role")
            .and_then(Value::as_str)
            .and_then(|role| cast.get(&role_key(role)))
            .ok_or_else(|| refused(&at, "a node needs a role"))?;
        let agent = json!(agent);
        node.insert("agent".into(), agent);
        if node.get("context").is_some_and(|c| !c.is_null()) {
            node.insert("create_context".into(), json!(true));
        }
        let scope = node.get_mut("scope").and_then(Value::as_object_mut);
        if let Some(scope) = scope {
            if scope
                .get("cards")
                .and_then(Value::as_array)
                .is_some_and(|c| !c.is_empty())
            {
                return Err(refused(&at, "a template cannot name cards"));
            }
            for entry in list_mut(scope, "projects") {
                if entry.as_str() != Some(OWN_PROJECT) {
                    return Err(refused(&at, "a template cannot name projects"));
                }
                *entry = json!(project.key);
            }
        }
    }
    each_reference(&mut body, &mut |value, target, place| {
        *value = local(tx, &project, &cast, value, target, place)?;
        Ok(())
    })?;

    let has_plan = body.get("plan_label").is_some_and(|v| !v.is_null());
    match request.plan_document {
        Some(document) => {
            body.insert("plan_document".into(), json!(document));
        }
        None if has_plan => {
            return Err(refused(
                "plan_document",
                format!(
                    "the template works from a plan: give the id of the planning document of \
                     project {}",
                    project.key
                ),
            ));
        }
        None => {}
    }
    let name = request.name.unwrap_or_else(|| template.name.clone());
    body.insert("name".into(), json!(name));
    body.insert("description".into(), json!(template.description));

    let draft = Draft {
        definition: Value::Object(body),
    };
    let workflow = workflows::create_workflow(tx, now, actor, &project.key, draft)?;
    Ok(Imported {
        workflow,
        template: template.name.trim().to_string(),
        template_version: template.version,
        created_agents,
    })
}
