//! A workflow as a template: one data file that another project can import.
//!
//! The file is the definition with everything that belongs to the source
//! project taken out. Nodes keep their role and lose their agent; columns,
//! labels, issue types and agents named by id become references that the
//! importing project resolves. Agents' configuration, keys, runs and activity
//! are never read, and text shaped like an API key is redacted. What cannot be
//! carried (single cards, other projects, people) refuses the export.
//!
//! An import saves an ordinary workflow of the target project, turned off.
//! Editing it changes nothing elsewhere. The project only remembers which
//! template version it came from, so that a newer file of the same name is
//! offered as an update of it.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::StoreError;
use crate::agents::{self, NewAgent};
use crate::auth::Principal;
use crate::projects::{Project, invalid};
use crate::workflows::{
    self, CARD_TEAM, Draft, Edit, LinkAction, MAX_DEFINITION_BYTES, MAX_DESCRIPTION_CHARS,
    MAX_NAME_CHARS, Workflow,
};

/// Given instead of a file, means the template shipped with Aurora.
pub const STARTER_NAME: &str = "starter";
/// A change to this file needs a higher `version` in it, or projects that
/// imported it are not offered the update.
const STARTER: &str = include_str!("../templates/starter.json");
/// Given instead of a file, means the template that tests a finished
/// initiative. Same rule for its `version`.
pub const BATCH_CHECK_NAME: &str = "batch-check";
const BATCH_CHECK: &str = include_str!("../templates/batch-check.json");
/// The name of the template that needs no agent. Same rule for its `version`.
pub const CARD_WEBHOOK_NAME: &str = "card-webhook";
const CARD_WEBHOOK: &str = include_str!("../templates/card-webhook.json");
pub const FORMAT: &str = "aurora.workflow-template";
pub const FORMAT_VERSION: i64 = 1;
pub const MAX_TEMPLATE_VERSION: i64 = 1_000_000_000;
/// Stands for the importing project in a node's project scope.
const OWN_PROJECT: &str = "$own";

/// The text of a template shipped with Aurora, by the name given as `template`.
pub fn shipped(name: &str) -> Option<&'static str> {
    match name {
        STARTER_NAME => Some(STARTER),
        BATCH_CHECK_NAME => Some(BATCH_CHECK),
        CARD_WEBHOOK_NAME => Some(CARD_WEBHOOK),
        _ => None,
    }
}

/// A shipped template as the pages list it.
pub struct Shipped {
    pub name: &'static str,
    pub summary: &'static str,
    /// The roles an import has to give an agent.
    pub roles: Vec<String>,
}

/// Every template shipped with Aurora.
pub fn shipped_list() -> Vec<Shipped> {
    [
        (
            STARTER_NAME,
            "Triages, plans, builds and tests a card, and reviews a request to remove one.",
        ),
        (
            BATCH_CHECK_NAME,
            "Runs the project's full checks when an initiative is completed and files a card per failure.",
        ),
        (
            CARD_WEBHOOK_NAME,
            "Sends a webhook whenever a card moves.",
        ),
    ]
    .into_iter()
    .filter_map(|(name, summary)| {
        let template: Template = serde_json::from_str(shipped(name)?).ok()?;
        Some(Shipped {
            name,
            summary,
            roles: roles_of(&template.workflow),
        })
    })
    .collect()
}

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
    /// The webhooks the blocks send to, by the name they had; an import says
    /// which of the project's takes each. Read from the blocks, as `roles`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub webhooks: Vec<String>,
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
    /// The file, or the name of a shipped template ([`STARTER_NAME`],
    /// [`BATCH_CHECK_NAME`]).
    pub template: Value,
    /// By role, ignoring case.
    #[serde(default)]
    pub roles: BTreeMap<String, Binding>,
    /// The project's webhook for each one the template names, ignoring case.
    #[serde(default)]
    pub webhooks: BTreeMap<String, String>,
    /// The new workflow's name. Absent: the template's.
    #[serde(default)]
    pub name: Option<String>,
    /// A document of the target project; needed when the template has a plan.
    #[serde(default)]
    pub plan_document: Option<i64>,
    /// Applies an offered update: the workflow version the offer showed.
    #[serde(default)]
    pub update: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Imported {
    pub workflow: Workflow,
    pub template: String,
    pub template_version: i64,
    /// The agents the import registered.
    pub created_agents: Vec<String>,
    /// Present when the file is a newer version of the workflow's template.
    pub update: Option<Update>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Update {
    /// The template version the workflow has taken so far.
    pub from_version: i64,
    /// False: the update is only offered and nothing was written.
    pub applied: bool,
    /// The version to send as `update`.
    pub workflow_version: i64,
    /// The workflow was edited in the project since it took `from_version`;
    /// applying replaces those edits.
    pub edited_here: bool,
    /// The roles that need an agent in `roles` before it can be applied.
    pub unmapped_roles: Vec<String>,
    /// The webhooks that need one in `webhooks` before it can be applied.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unmapped_webhooks: Vec<String>,
    /// What the new file changes compared with the earlier one.
    pub differences: Vec<Difference>,
}

/// One changed place of a template; `null` stands for absent.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Difference {
    pub path: String,
    pub before: Value,
    pub after: Value,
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
    Webhook,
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
            Target::Webhook => "$webhook",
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
        for (field, target) in [
            ("column_id", Target::Column),
            ("type_id", Target::IssueType),
            ("label_id", Target::Label),
            ("assignee_id", Target::AgentUser),
            ("agent", Target::AgentName),
            ("webhook", Target::Webhook),
        ] {
            let value = link
                .get_mut("action")
                .and_then(|action| action.get_mut(field))
                // The card's team means the same in every project.
                .filter(|v| !v.is_null() && v.as_str() != Some(CARD_TEAM));
            if let Some(value) = value {
                let place = Place {
                    path: format!("links[{i}].action.{field}"),
                    from: from.as_deref(),
                };
                swap(value, target, &place)?;
            }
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

/// The role a block of a file names, as the agent it starts or assigns.
fn block_role(link: &Value) -> Option<&str> {
    let action = link.get("action")?;
    action
        .pointer("/agent/$agent")
        .or_else(|| action.pointer("/assignee_id/$agent_user"))
        .and_then(Value::as_str)
}

/// The distinct roles of a file, as first written: those of the nodes, in node
/// order, then those only blocks name.
fn roles_of(def: &Map<String, Value>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let list = |key: &str| def.get(key).and_then(Value::as_array).into_iter().flatten();
    list("nodes")
        .filter_map(|node| node.get("role").and_then(Value::as_str))
        .chain(list("links").filter_map(block_role))
        .filter(|role| seen.insert(role_key(role)))
        .map(|role| role.trim().to_string())
        .collect()
}

/// The webhook a block of a file names.
fn block_webhook(link: &Value) -> Option<&str> {
    link.pointer("/action/webhook/$webhook")
        .and_then(Value::as_str)
}

/// The distinct webhooks of a file, as first written.
fn webhooks_of(def: &Map<String, Value>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let links = def.get("links").and_then(Value::as_array);
    links
        .into_iter()
        .flatten()
        .filter_map(block_webhook)
        .filter(|name| seen.insert(role_key(name)))
        .map(|name| name.trim().to_string())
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
        // A definition holds the name already.
        Target::Webhook => value.clone(),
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
    let mut cast: Vec<(String, String, String)> = definition
        .nodes
        .iter()
        .map(|n| (n.key.clone(), n.role.trim().to_string(), n.agent.clone()))
        .collect();
    // An agent only a block names gets a role of its own, so that the import
    // asks who it is. A person gets none, so the export refuses them.
    for (i, link) in definition.links.iter().enumerate() {
        let agent: Option<String> = match &link.action {
            LinkAction::StartAgent {
                context: Some(_), ..
            } => {
                return Err(refused(
                    &format!("links[{i}].action.context"),
                    "a context of an agent cannot be carried to another project; remove it first",
                ));
            }
            LinkAction::StartAgent { agent, .. } => Some(agent.clone()).filter(|a| a != CARD_TEAM),
            LinkAction::AskTeam { agent, .. } => Some(agent.clone()),
            LinkAction::RequireTests { issue: Some(_), .. } => {
                return Err(refused(
                    &format!("links[{i}].action.issue"),
                    "a single card cannot be carried to another project; remove it first",
                ));
            }
            LinkAction::Assign {
                assignee_id: Some(id),
            } => conn
                .query_row(
                    "SELECT u.name FROM agent a JOIN user u ON u.id = a.user_id
                     WHERE a.user_id = ?1",
                    [id],
                    |r| r.get(0),
                )
                .optional()?,
            _ => None,
        };
        if let Some(agent) = agent
            && !cast
                .iter()
                .any(|(_, _, known)| known.eq_ignore_ascii_case(&agent))
        {
            let role = format!("Agent of {}", link.key);
            cast.push((String::new(), role, agent));
        }
    }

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
    let webhooks = webhooks_of(&body);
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
        webhooks: webhooks
            .iter()
            .map(|w| crate::runs::redact_keys(w))
            .collect(),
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

/// The template a shipped name or a file stands for, with the roles an import
/// of it has to give an agent.
pub fn open(raw: &Value) -> Result<Template, StoreError> {
    let mut template = match raw.as_str().and_then(shipped) {
        Some(text) => read_template(&serde_json::from_str(text)?)?,
        None => read_template(raw)?,
    };
    template.roles = roles_of(&template.workflow);
    template.webhooks = webhooks_of(&template.workflow);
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

/// The project's webhook for each one the file names, by [`role_key`]. Refused
/// unless every one, and nothing else, is mapped to a webhook it has.
fn pick_webhooks(
    conn: &Connection,
    project: &Project,
    wanted: &[String],
    given: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, StoreError> {
    let mut stmt = conn.prepare("SELECT name FROM webhook WHERE project_id = ?1 ORDER BY name")?;
    let known = stmt
        .query_map([project.id], |r| r.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut picked = BTreeMap::new();
    for (name, to) in given {
        let here = known
            .iter()
            .find(|k| k.eq_ignore_ascii_case(to.trim()))
            .ok_or_else(|| {
                refused(
                    "webhooks",
                    format!("{to:?} is not a webhook of project {}", project.key),
                )
            })?;
        if picked.insert(role_key(name), here.clone()).is_some() {
            return Err(refused("webhooks", format!("{name:?} is mapped twice")));
        }
    }
    let unmapped: Vec<&str> = wanted
        .iter()
        .filter(|w| !picked.contains_key(&role_key(w)))
        .map(String::as_str)
        .collect();
    if !unmapped.is_empty() {
        let known = if known.is_empty() {
            "none; the owner adds them".to_string()
        } else {
            known.join(", ")
        };
        return Err(invalid(format!(
            "say which webhook each one of this template is before it can be imported; not \
             mapped: {}. Webhooks of project {}: {known}",
            unmapped.join(", "),
            project.key
        )));
    }
    let asked: BTreeSet<String> = wanted.iter().map(|w| role_key(w)).collect();
    if let Some(extra) = picked.keys().find(|key| !asked.contains(*key)) {
        return Err(refused(
            "webhooks",
            format!("the template names no webhook {extra:?}"),
        ));
    }
    Ok(picked)
}

fn local(
    conn: &Connection,
    project: &Project,
    cast: &BTreeMap<String, String>,
    webhooks: &BTreeMap<String, String>,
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
        Target::Webhook => json!(
            webhooks
                .get(&role_key(name))
                .ok_or_else(|| missing(format!("webhook mapped for {name:?}")))?
        ),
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

// ---- updates ----

/// Lists whose items all have a `key` are compared item by item.
fn keyed(items: &[Value]) -> Option<BTreeMap<&str, &Value>> {
    items
        .iter()
        .map(|item| Some((item.get("key")?.as_str()?, item)))
        .collect()
}

fn differences(path: &str, before: &Value, after: &Value, out: &mut Vec<Difference>) {
    if before == after {
        return;
    }
    match (before, after) {
        (Value::Object(a), Value::Object(b)) => {
            for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
                let at = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                let old = a.get(key).unwrap_or(&Value::Null);
                differences(&at, old, b.get(key).unwrap_or(&Value::Null), out);
            }
            return;
        }
        (Value::Array(a), Value::Array(b)) => {
            if let (Some(a), Some(b)) = (keyed(a), keyed(b)) {
                for key in a.keys().chain(b.keys()).collect::<BTreeSet<_>>() {
                    let old = a.get(key).copied().unwrap_or(&Value::Null);
                    let new = b.get(key).copied().unwrap_or(&Value::Null);
                    differences(&format!("{path}[{key}]"), old, new, out);
                }
                return;
            }
        }
        _ => {}
    }
    out.push(Difference {
        path: path.into(),
        before: before.clone(),
        after: after.clone(),
    });
}

/// A workflow of the project that took an earlier version of a template.
struct Origin {
    workflow: String,
    version: i64,
    file: String,
    workflow_version: i64,
}

/// The workflow a newer file would update: the one named, else the only one that
/// took an earlier version of a template of this name.
fn older_copy(
    conn: &Connection,
    project: &Project,
    template: &Template,
    name: Option<&str>,
) -> Result<Option<Origin>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT w.name, o.version, o.file, o.workflow_version
         FROM workflow_template_origin o JOIN workflow w ON w.id = o.workflow_id
         WHERE w.project_id = ?1 AND o.name = ?2 COLLATE NOCASE AND o.version < ?3
           AND (?4 IS NULL OR w.name = ?4 COLLATE NOCASE)
         ORDER BY w.id",
    )?;
    let found = stmt.query_map(
        params![project.id, template.name.trim(), template.version, name],
        |r| {
            Ok(Origin {
                workflow: r.get(0)?,
                version: r.get(1)?,
                file: r.get(2)?,
                workflow_version: r.get(3)?,
            })
        },
    )?;
    let mut found = found.collect::<Result<Vec<_>, _>>()?;
    if found.len() > 1 {
        let names: Vec<&str> = found.iter().map(|o| o.workflow.as_str()).collect();
        return Err(refused(
            "name",
            format!(
                "several workflows can take this update; name one of them: {}",
                names.join(", ")
            ),
        ));
    }
    Ok(found.pop())
}

fn remember(
    tx: &Transaction<'_>,
    workflow: &Workflow,
    template: &Template,
) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO workflow_template_origin
             (workflow_id, name, version, file, workflow_version)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (workflow_id) DO UPDATE SET
             name = excluded.name, version = excluded.version, file = excluded.file,
             workflow_version = excluded.workflow_version",
        params![
            workflow.id,
            template.name.trim(),
            template.version,
            serde_json::to_string(template)?,
            workflow.version
        ],
    )?;
    Ok(())
}

/// The agent the workflow has where a block of the file names the role `role`
/// (a [`role_key`]): that of the link with the same key.
fn block_agent(
    conn: &Connection,
    current: &Workflow,
    file: &Map<String, Value>,
    role: &str,
) -> Result<Option<String>, StoreError> {
    let links = file.get("links").and_then(Value::as_array);
    for link in links.into_iter().flatten() {
        if block_role(link).map(role_key).as_deref() != Some(role) {
            continue;
        }
        let key = link.get("key").and_then(Value::as_str);
        let here = current
            .definition
            .links
            .iter()
            .find(|l| Some(l.key.as_str()) == key);
        match here.map(|l| &l.action) {
            Some(LinkAction::StartAgent { agent, .. } | LinkAction::AskTeam { agent, .. })
                if agent != CARD_TEAM =>
            {
                return Ok(Some(agent.clone()));
            }
            Some(LinkAction::Assign {
                assignee_id: Some(id),
            }) => {
                let name = conn
                    .query_row(
                        "SELECT u.name FROM agent a JOIN user u ON u.id = a.user_id
                         WHERE a.user_id = ?1",
                        [id],
                        |r| r.get(0),
                    )
                    .optional()?;
                if name.is_some() {
                    return Ok(name);
                }
            }
            _ => {}
        }
    }
    Ok(None)
}

/// Saves the template as a new workflow of the project, turned off.
///
/// When a workflow of the project took an earlier version of the template, the
/// answer instead offers the update and writes nothing; with `update` it
/// replaces that workflow's definition. Nothing is written, no agent either,
/// unless the whole import succeeds.
pub fn import(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    request: Import,
) -> Result<Imported, StoreError> {
    let project = workflows::managed(tx, actor, project_key)?;
    let template = match request.template.as_str().and_then(shipped) {
        Some(text) => read_template(&serde_json::from_str(text)?)?,
        None => read_template(&request.template)?,
    };
    let mut body = template.workflow.clone();
    let roles = roles_of(&body);
    let mut bindings = request.roles;
    let webhooks = webhooks_of(&body);
    let mut chosen = request.webhooks;

    let mut target = None;
    if let Some(origin) = older_copy(tx, &project, &template, request.name.as_deref())? {
        let current = workflows::get_workflow(tx, actor, &project.key, &origin.workflow)?;
        // A role the workflow already has keeps its agent unless mapped anew.
        let given: BTreeSet<String> = bindings.keys().map(|r| role_key(r)).collect();
        for role in &roles {
            let key = role_key(role);
            let node = current
                .definition
                .nodes
                .iter()
                .find(|n| role_key(&n.role) == key);
            let agent = match node {
                Some(node) => Some(node.agent.clone()),
                None => block_agent(tx, &current, &body, &key)?,
            };
            if let Some(agent) = agent.filter(|_| !given.contains(&key)) {
                bindings.insert(role.clone(), Binding::Agent(agent));
            }
        }
        // Likewise a webhook, found by the block of the same key.
        let given: BTreeSet<String> = chosen.keys().map(|w| role_key(w)).collect();
        let links = body.get("links").and_then(Value::as_array);
        for link in links.into_iter().flatten() {
            let Some(name) = block_webhook(link) else {
                continue;
            };
            if given.contains(&role_key(name)) || chosen.contains_key(name.trim()) {
                continue;
            }
            let key = link.get("key").and_then(Value::as_str);
            let here = current
                .definition
                .links
                .iter()
                .find(|l| Some(l.key.as_str()) == key);
            if let Some(LinkAction::SendWebhook { webhook }) = here.map(|l| &l.action) {
                chosen.insert(name.trim().to_string(), webhook.clone());
            }
        }
        let earlier: Template = serde_json::from_str(&origin.file)?;
        let part = |t: &Template| json!({"description": t.description, "workflow": t.workflow});
        let mut changes = Vec::new();
        differences("", &part(&earlier), &part(&template), &mut changes);
        let mapped: BTreeSet<String> = bindings.keys().map(|r| role_key(r)).collect();
        let update = Update {
            from_version: origin.version,
            applied: request.update.is_some(),
            workflow_version: current.version,
            edited_here: current.version != origin.workflow_version,
            unmapped_roles: roles
                .iter()
                .filter(|r| !mapped.contains(&role_key(r)))
                .cloned()
                .collect(),
            unmapped_webhooks: webhooks
                .iter()
                .filter(|w| !chosen.keys().any(|c| role_key(c) == role_key(w)))
                .cloned()
                .collect(),
            differences: changes,
        };
        if request.update.is_none() {
            return Ok(Imported {
                workflow: current,
                template: template.name.trim().to_string(),
                template_version: template.version,
                created_agents: Vec::new(),
                update: Some(update),
            });
        }
        target = Some((current, update));
    } else if request.update.is_some() {
        return Err(refused(
            "update",
            format!(
                "no workflow of project {} took an earlier version of this template",
                project.key
            ),
        ));
    }
    let (cast, created_agents) = cast_roles(tx, now, actor, &project, &roles, bindings)?;
    let picked = pick_webhooks(tx, &project, &webhooks, &chosen)?;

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
        *value = local(tx, &project, &cast, &picked, value, target, place)?;
        Ok(())
    })?;

    let has_plan = body.get("plan_label").is_some_and(|v| !v.is_null());
    let kept = target
        .as_ref()
        .and_then(|(current, _)| current.definition.plan_document)
        .filter(|_| has_plan);
    match request.plan_document.or(kept) {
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
    // An updated workflow keeps the name it has here.
    let name = match &target {
        Some((current, _)) => current.definition.name.clone(),
        None => request.name.unwrap_or_else(|| template.name.clone()),
    };
    body.insert("name".into(), json!(name));
    body.insert("description".into(), json!(template.description));
    let definition = Value::Object(body);

    let (workflow, update) = match (target, request.update) {
        (Some((current, update)), Some(version)) => {
            let edit = Edit {
                version,
                definition,
            };
            let name = &current.definition.name;
            let workflow = workflows::update_workflow(tx, now, actor, &project.key, name, edit)?;
            (workflow, Some(update))
        }
        _ => {
            let draft = Draft { definition };
            let workflow = workflows::create_workflow(tx, now, actor, &project.key, draft)?;
            (workflow, None)
        }
    };
    remember(tx, &workflow, &template)?;
    Ok(Imported {
        workflow,
        template: template.name.trim().to_string(),
        template_version: template.version,
        created_agents,
        update,
    })
}
