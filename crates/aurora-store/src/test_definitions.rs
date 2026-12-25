//! Test definitions: named commands of a project that validate work. This
//! module stores them; nothing here runs one.
//!
//! A definition is a command the server will run, so only the owner (who also
//! changes the project's gate settings) may create, change or remove one.
//! Everyone who can read the project, agents included, may read them.
//!
//! The command is a program and its arguments, never a shell string. The
//! working folder is relative to the repository and cannot name anything
//! outside it as text; a symbolic link inside the repository is for whoever
//! runs the command to check.
//!
//! Events (entity `test_definition`): `test_definition.created` `{name}`,
//! `test_definition.updated` `{name, changed}` and `test_definition.deleted`
//! `{name}`. They name the changed fields and never carry the command or the
//! environment, because events also leave the server through webhooks.

use std::collections::{BTreeMap, HashSet};

use rusqlite::types::Type;
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::areas;
use crate::auth::Principal;
use crate::projects::{Rejection, conflict, emit, get_project, invalid, not_found, refusal};
use crate::validation_policy;

pub const MAX_DEFINITIONS: i64 = 200;
pub const MAX_NAME_CHARS: usize = 100;
pub const MAX_COMMAND_ARGS: usize = 64;
pub const MAX_ARG_CHARS: usize = 1000;
pub const MAX_DIR_CHARS: usize = 1000;
pub const MAX_ENV_VARS: usize = 64;
pub const MAX_ENV_NAME_CHARS: usize = 128;
pub const MAX_ENV_VALUE_CHARS: usize = 4000;
pub const DEFAULT_TIMEOUT_SECONDS: i64 = 600;
pub const MAX_TIMEOUT_SECONDS: i64 = 6 * 3600;

const ENTITY: &str = "test_definition";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostClass {
    Cheap,
    #[default]
    Normal,
    Expensive,
}

impl CostClass {
    pub fn as_str(self) -> &'static str {
        match self {
            CostClass::Cheap => "cheap",
            CostClass::Normal => "normal",
            CostClass::Expensive => "expensive",
        }
    }
}

/// What decides that a run of the command passed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    /// Exit code 0 passes, anything else fails.
    #[default]
    ExitCode,
}

impl Evidence {
    pub fn as_str(self) -> &'static str {
        match self {
            Evidence::ExitCode => "exit_code",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestDefinition {
    pub id: i64,
    pub name: String,
    /// The program followed by its arguments.
    pub command: Vec<String>,
    /// Relative to the repository with `/`; empty for its root.
    pub dir: String,
    pub env: BTreeMap<String, String>,
    pub timeout_seconds: i64,
    pub cost_class: CostClass,
    /// Paths and `@names`, as issues declare them.
    pub areas: Vec<String>,
    pub evidence: Evidence,
    pub created: i64,
    pub updated: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewTestDefinition {
    pub name: String,
    pub command: Vec<String>,
    #[serde(default)]
    pub dir: String,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub timeout_seconds: Option<i64>,
    #[serde(default)]
    pub cost_class: CostClass,
    #[serde(default)]
    pub areas: Vec<String>,
    #[serde(default)]
    pub evidence: Evidence,
}

/// Only the fields present change; `env` and `areas` are replaced whole.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TestDefinitionPatch {
    pub name: Option<String>,
    pub command: Option<Vec<String>>,
    pub dir: Option<String>,
    pub env: Option<BTreeMap<String, String>>,
    pub timeout_seconds: Option<i64>,
    pub cost_class: Option<CostClass>,
    pub areas: Option<Vec<String>>,
    pub evidence: Option<Evidence>,
}

fn clean_name(name: &str) -> Result<String, StoreError> {
    let name = name.trim();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(char::is_control)
    {
        return Err(invalid(format!(
            "name is 1-{MAX_NAME_CHARS} characters without control characters"
        )));
    }
    Ok(name.to_string())
}

fn clean_command(command: &[String]) -> Result<Vec<String>, StoreError> {
    if command.is_empty() || command.len() > MAX_COMMAND_ARGS {
        return Err(invalid(format!(
            "command is the program followed by its arguments, 1-{MAX_COMMAND_ARGS} items"
        )));
    }
    if command[0].trim().is_empty() {
        return Err(invalid("command must start with the program to run"));
    }
    if command
        .iter()
        .any(|arg| arg.chars().count() > MAX_ARG_CHARS || arg.contains('\0'))
    {
        return Err(invalid(format!(
            "each command item is at most {MAX_ARG_CHARS} characters and has no NUL"
        )));
    }
    Ok(command.to_vec())
}

/// The canonical form of a working folder, refusing whatever could leave the
/// repository on any platform: a root, a drive or stream (`:`), `..`, and names
/// ending in a dot or space, which Windows strips (so `.. ` means `..`).
fn clean_dir(dir: &str) -> Result<String, StoreError> {
    if dir.chars().count() > MAX_DIR_CHARS || dir.chars().any(char::is_control) {
        return Err(invalid(format!(
            "dir is at most {MAX_DIR_CHARS} characters without control characters"
        )));
    }
    let unified = dir.replace('\\', "/");
    let outside = || invalid("dir must be a folder inside the repository, relative to its root");
    if unified.starts_with('/') || unified.contains(':') {
        return Err(outside());
    }
    let mut parts = Vec::new();
    for part in unified.split('/') {
        match part {
            "" | "." => {}
            other if other.ends_with(['.', ' ']) => return Err(outside()),
            other => parts.push(other),
        }
    }
    Ok(parts.join("/"))
}

fn clean_env(env: &BTreeMap<String, String>) -> Result<BTreeMap<String, String>, StoreError> {
    if env.len() > MAX_ENV_VARS {
        return Err(invalid(format!("env has at most {MAX_ENV_VARS} variables")));
    }
    // Windows does not tell names apart by case.
    let mut seen = HashSet::new();
    for (name, value) in env {
        let valid = name.len() <= MAX_ENV_NAME_CHARS
            && name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        if !valid {
            return Err(invalid(format!(
                "{name:?} is not a variable name: letters, digits and _, not starting with a digit"
            )));
        }
        if !seen.insert(name.to_ascii_uppercase()) {
            return Err(invalid(format!("env names {name} twice")));
        }
        if value.chars().count() > MAX_ENV_VALUE_CHARS || value.contains('\0') {
            return Err(invalid(format!(
                "the value of {name} is at most {MAX_ENV_VALUE_CHARS} characters and has no NUL"
            )));
        }
    }
    Ok(env.clone())
}

fn clean_timeout(seconds: i64) -> Result<i64, StoreError> {
    if !(1..=MAX_TIMEOUT_SECONDS).contains(&seconds) {
        return Err(invalid(format!(
            "timeout_seconds is 1-{MAX_TIMEOUT_SECONDS}"
        )));
    }
    Ok(seconds)
}

fn json_column<T: serde::de::DeserializeOwned>(row: &Row<'_>, at: usize) -> rusqlite::Result<T> {
    serde_json::from_str(&row.get::<_, String>(at)?)
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(at, Type::Text, Box::new(err)))
}

/// A column holding one of the plain words of an enum.
fn word_column<T: serde::de::DeserializeOwned>(row: &Row<'_>, at: usize) -> rusqlite::Result<T> {
    serde_json::from_value(json!(row.get::<_, String>(at)?))
        .map_err(|err| rusqlite::Error::FromSqlConversionFailure(at, Type::Text, Box::new(err)))
}

fn definition_row(row: &Row<'_>) -> rusqlite::Result<TestDefinition> {
    Ok(TestDefinition {
        id: row.get(0)?,
        name: row.get(1)?,
        command: json_column(row, 2)?,
        dir: row.get(3)?,
        env: json_column(row, 4)?,
        timeout_seconds: row.get(5)?,
        cost_class: word_column(row, 6)?,
        areas: json_column(row, 7)?,
        evidence: word_column(row, 8)?,
        created: row.get(9)?,
        updated: row.get(10)?,
    })
}

const SELECT: &str = "SELECT id, name, command, dir, env, timeout_seconds, cost_class, areas, \
                      evidence, created, updated FROM test_definition";

/// The definitions of a project, by name.
pub fn list(conn: &Connection, project_key: &str) -> Result<Vec<TestDefinition>, StoreError> {
    let project = get_project(conn, project_key)?;
    let mut stmt = conn.prepare(&format!("{SELECT} WHERE project_id = ?1 ORDER BY name"))?;
    let rows = stmt.query_map([project.id], definition_row)?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn find(conn: &Connection, project_id: i64, id: i64) -> Result<TestDefinition, StoreError> {
    conn.query_row(
        &format!("{SELECT} WHERE project_id = ?1 AND id = ?2"),
        params![project_id, id],
        definition_row,
    )
    .optional()?
    .ok_or_else(|| not_found("test definition"))
}

pub fn get(conn: &Connection, project_key: &str, id: i64) -> Result<TestDefinition, StoreError> {
    let project = get_project(conn, project_key)?;
    find(conn, project.id, id)
}

pub fn get_by_name(
    conn: &Connection,
    project_key: &str,
    name: &str,
) -> Result<TestDefinition, StoreError> {
    let project = get_project(conn, project_key)?;
    conn.query_row(
        &format!("{SELECT} WHERE project_id = ?1 AND name = ?2"),
        params![project.id, name.trim()],
        definition_row,
    )
    .optional()?
    .ok_or_else(|| not_found("test definition"))
}

fn owner(actor: &Principal) -> Result<(), StoreError> {
    if actor.is_owner() {
        Ok(())
    } else {
        Err(Rejection::Forbidden("only the owner can change test definitions".into()).into())
    }
}

fn taken(name: &str) -> String {
    format!("a test definition named {name} exists already")
}

pub fn create(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    new: NewTestDefinition,
) -> Result<TestDefinition, StoreError> {
    owner(actor)?;
    let project = get_project(tx, project_key)?;
    let name = clean_name(&new.name)?;
    let command = clean_command(&new.command)?;
    let dir = clean_dir(&new.dir)?;
    let env = clean_env(&new.env)?;
    let timeout = clean_timeout(new.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT_SECONDS))?;
    let areas = areas::normalize_all(&new.areas)?;
    areas::check_names_known(tx, project.id, &areas)?;
    let count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM test_definition WHERE project_id = ?1",
        [project.id],
        |row| row.get(0),
    )?;
    if count >= MAX_DEFINITIONS {
        return Err(invalid(format!(
            "a project has at most {MAX_DEFINITIONS} test definitions"
        )));
    }
    tx.execute(
        "INSERT INTO test_definition (project_id, name, command, dir, env, timeout_seconds,
             cost_class, areas, evidence, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
        params![
            project.id,
            name,
            serde_json::to_string(&command)?,
            dir,
            serde_json::to_string(&env)?,
            timeout,
            new.cost_class.as_str(),
            serde_json::to_string(&areas)?,
            new.evidence.as_str(),
            now,
        ],
    )
    .map_err(|err| refusal(err, || taken(&name)))?;
    let id = tx.last_insert_rowid();
    emit(
        tx,
        now,
        actor,
        project.id,
        ENTITY,
        id,
        "test_definition.created",
        &json!({ "name": name }),
    )?;
    find(tx, project.id, id)
}

/// A patch that changes nothing writes nothing.
pub fn update(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    patch: TestDefinitionPatch,
) -> Result<TestDefinition, StoreError> {
    owner(actor)?;
    let project = get_project(tx, project_key)?;
    let old = find(tx, project.id, id)?;
    let mut new = old.clone();
    let mut changed = Vec::new();
    if let Some(name) = &patch.name {
        new.name = clean_name(name)?;
        if new.name != old.name {
            changed.push("name");
        }
    }
    if let Some(command) = &patch.command {
        new.command = clean_command(command)?;
        if new.command != old.command {
            changed.push("command");
        }
    }
    if let Some(dir) = &patch.dir {
        new.dir = clean_dir(dir)?;
        if new.dir != old.dir {
            changed.push("dir");
        }
    }
    if let Some(env) = &patch.env {
        new.env = clean_env(env)?;
        if new.env != old.env {
            changed.push("env");
        }
    }
    if let Some(seconds) = patch.timeout_seconds {
        new.timeout_seconds = clean_timeout(seconds)?;
        if new.timeout_seconds != old.timeout_seconds {
            changed.push("timeout_seconds");
        }
    }
    if let Some(class) = patch.cost_class {
        new.cost_class = class;
        if class != old.cost_class {
            changed.push("cost_class");
        }
    }
    if let Some(list) = &patch.areas {
        new.areas = areas::normalize_all(list)?;
        // Kept areas stay valid even if the area map lost a name since.
        if new.areas != old.areas {
            areas::check_names_known(tx, project.id, &new.areas)?;
            changed.push("areas");
        }
    }
    if let Some(evidence) = patch.evidence {
        new.evidence = evidence;
        if evidence != old.evidence {
            changed.push("evidence");
        }
    }
    if changed.is_empty() {
        return Ok(old);
    }
    tx.execute(
        "UPDATE test_definition SET name = ?1, command = ?2, dir = ?3, env = ?4,
             timeout_seconds = ?5, cost_class = ?6, areas = ?7, evidence = ?8, updated = ?9
         WHERE id = ?10",
        params![
            new.name,
            serde_json::to_string(&new.command)?,
            new.dir,
            serde_json::to_string(&new.env)?,
            new.timeout_seconds,
            new.cost_class.as_str(),
            serde_json::to_string(&new.areas)?,
            new.evidence.as_str(),
            now,
            id,
        ],
    )
    .map_err(|err| refusal(err, || taken(&new.name)))?;
    if new.name != old.name {
        crate::workflows::rename_test(tx, now, actor, &project, &old.name, &new.name)?;
    }
    emit(
        tx,
        now,
        actor,
        project.id,
        ENTITY,
        id,
        "test_definition.updated",
        &json!({ "name": new.name, "changed": changed }),
    )?;
    find(tx, project.id, id)
}

/// Removes a definition and answers what it was.
pub fn delete(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
) -> Result<TestDefinition, StoreError> {
    owner(actor)?;
    let project = get_project(tx, project_key)?;
    let old = find(tx, project.id, id)?;
    if validation_policy::uses(tx, project.id, id)? {
        return Err(conflict(format!(
            "the validation policy uses {}; take it out of the rules first",
            old.name
        )));
    }
    if let Some(workflow) = crate::workflows::names_test(tx, project.id, &old.name)? {
        return Err(conflict(format!(
            "the workflow {workflow} runs {}; take it out of the workflow first",
            old.name
        )));
    }
    tx.execute("DELETE FROM test_definition WHERE id = ?1", [id])?;
    emit(
        tx,
        now,
        actor,
        project.id,
        ENTITY,
        id,
        "test_definition.deleted",
        &json!({ "name": old.name }),
    )?;
    Ok(old)
}
