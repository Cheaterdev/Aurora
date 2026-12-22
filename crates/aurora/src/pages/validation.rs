//! The validation pages of a project: the test definitions and policy rules
//! (`/p/{key}/validation`), the recent runs (`.../runs`) and one run with its
//! output (`.../runs/{id}`).
//!
//! The forms are plain posts through the same store functions as the REST API,
//! so permissions and events are the same. A refused form comes back as the
//! page with the reason and what was typed. Everyone signed in may read; the
//! forms are the owner's.

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::projects::{self, Project};
use aurora_store::rusqlite::{Connection, Transaction};
use aurora_store::test_definitions::{
    self, CostClass, NewTestDefinition, TestDefinition, TestDefinitionPatch,
};
use aurora_store::validation_policy::{
    self, EffectivePolicy, Mode, ProjectPolicy, Rule, TRIGGERS, Trigger,
};
use aurora_store::validation_runs::{self, NewValidationRun, ValidationRun};
use aurora_store::{Rejection, Store, StoreError, now_millis, validation_triggers};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;

use super::contexts::apply;
use super::{PageResult, html_response, no_store, ok, validation_view as view};
use crate::routes::ApiError;
use crate::validation::Validations;

/// The posted fields, in order: a rule names several definitions.
#[derive(Clone, Default)]
pub struct Fields(Vec<(String, String)>);

impl Fields {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.0
            .iter()
            .filter(move |(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    fn text(&self, name: &str) -> &str {
        self.get(name).unwrap_or_default()
    }

    /// Everything but the request id, to tell a repeat from another form.
    fn fingerprint(&self, what: &str) -> String {
        let fields: Vec<_> = self.0.iter().filter(|(k, _)| k != "request_id").collect();
        serde_json::json!([what, fields]).to_string()
    }
}

/// The task or area the effective policy is shown for.
#[derive(Default, Deserialize)]
pub(super) struct PolicyQuery {
    done: Option<String>,
    task: Option<String>,
    area: Option<String>,
}

pub struct TaskRules {
    pub number: i64,
    pub rules: Vec<Rule>,
}

pub struct PolicyData {
    pub user: User,
    pub project: Project,
    pub manage: bool,
    pub definitions: Vec<TestDefinition>,
    pub policy: ProjectPolicy,
    pub effective: EffectivePolicy,
    pub task: Option<TaskRules>,
    /// What was asked for, to fill the form again.
    pub asked_task: String,
    pub asked_area: String,
    /// Why the effective policy asked for cannot be shown.
    pub lookup_error: Option<String>,
    pub notice: Option<&'static str>,
    pub error: Option<String>,
    /// The refused form's fields; its `form` field says which one.
    pub draft: Fields,
}

pub struct RunsData {
    pub user: User,
    pub project: Project,
    pub manage: bool,
    pub definitions: Vec<TestDefinition>,
    pub runs: Vec<ValidationRun>,
    pub now: i64,
    pub notice: Option<&'static str>,
    pub error: Option<String>,
    pub draft: Fields,
}

pub struct RunData {
    pub user: User,
    pub project: Project,
    pub manage: bool,
    pub run: ValidationRun,
    pub now: i64,
}

fn notice_text(code: Option<&str>) -> Option<&'static str> {
    Some(match code? {
        "added" => "The test definition was added.",
        "saved" => "Saved.",
        "removed" => "Removed.",
        "queued" => "The run was queued. Reload to follow it.",
        "nothing" => "The policy lists nothing to run by hand for that task.",
        _ => return None,
    })
}

fn load_policy(
    conn: &Connection,
    principal: &Principal,
    key: &str,
    query: &PolicyQuery,
) -> Result<PolicyData, StoreError> {
    let project = projects::get_project(conn, key)?;
    let asked_task = query.task.as_deref().unwrap_or_default().trim().to_string();
    let asked_area = query.area.as_deref().unwrap_or_default().trim().to_string();
    let mut task = None;
    let mut lookup_error = None;
    let mut effective = None;
    if !asked_task.is_empty() {
        // `12` and `KEY-12` both name the task.
        let digits = asked_task.rsplit('-').next().unwrap_or_default();
        match digits.parse::<i64>() {
            Ok(number) => match validation_policy::task_policy(conn, key, number) {
                Ok(found) => {
                    effective = Some(found.effective);
                    task = Some(TaskRules {
                        number,
                        rules: found.rules,
                    });
                }
                Err(StoreError::Rejected(Rejection::NotFound(_))) => {
                    lookup_error = Some(format!("There is no task {asked_task}."));
                }
                Err(err) => return Err(err),
            },
            Err(_) => lookup_error = Some("A task is given by its number.".to_string()),
        }
    } else if !asked_area.is_empty() {
        match validation_policy::effective_for_areas(conn, key, std::slice::from_ref(&asked_area)) {
            Ok(found) => effective = Some(found),
            Err(StoreError::Rejected(rejection)) => {
                lookup_error = Some(ApiError::from(StoreError::from(rejection)).message().into());
            }
            Err(err) => return Err(err),
        }
    }
    let effective = match effective {
        Some(found) => found,
        None => validation_policy::effective_for_areas(conn, key, &[])?,
    };
    Ok(PolicyData {
        user: store_auth::get_user(conn, principal.user_id)?,
        manage: principal.is_owner(),
        definitions: test_definitions::list(conn, key)?,
        policy: validation_policy::project_policy(conn, key)?,
        project,
        effective,
        task,
        asked_task,
        asked_area,
        lookup_error,
        notice: notice_text(query.done.as_deref()),
        error: None,
        draft: Fields::default(),
    })
}

fn load_runs(
    conn: &Connection,
    principal: &Principal,
    key: &str,
    done: Option<&str>,
) -> Result<RunsData, StoreError> {
    Ok(RunsData {
        project: projects::get_project(conn, key)?,
        user: store_auth::get_user(conn, principal.user_id)?,
        manage: principal.is_owner(),
        definitions: test_definitions::list(conn, key)?,
        runs: validation_runs::list(conn, key, None)?,
        now: now_millis(),
        notice: notice_text(done),
        error: None,
        draft: Fields::default(),
    })
}

pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Query(query): Query<PolicyQuery>,
) -> PageResult {
    let data = store
        .read(move |c| load_policy(c, &principal, &key, &query))
        .await?;
    Ok(no_store(ok(view::policy_page(&data))))
}

#[derive(Deserialize)]
pub(super) struct DoneQuery {
    done: Option<String>,
}

pub(super) async fn runs_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Query(query): Query<DoneQuery>,
) -> PageResult {
    let data = store
        .read(move |c| load_runs(c, &principal, &key, query.done.as_deref()))
        .await?;
    Ok(no_store(ok(view::runs_page(&data))))
}

pub(super) async fn run_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> PageResult {
    let data = store
        .read(move |c| {
            Ok(RunData {
                project: projects::get_project(c, &key)?,
                user: store_auth::get_user(c, principal.user_id)?,
                manage: principal.is_owner(),
                run: validation_runs::get(c, &key, id)?,
                now: now_millis(),
            })
        })
        .await?;
    Ok(no_store(ok(view::run_page(&data))))
}

/// Applies one change of the definitions or the policy and answers with a
/// redirect, or with the page and the reason.
async fn change(
    store: &Store,
    principal: Principal,
    key: String,
    fields: Fields,
    what: String,
    done: &str,
    edit: impl FnOnce(&Transaction<'_>) -> Result<(), StoreError> + Send + 'static,
) -> Result<Response, ApiError> {
    // A task's rules are shown with the task, so the answer goes back there.
    let task = fields
        .get("task")
        .filter(|task| task.bytes().all(|b| b.is_ascii_digit()) && !task.is_empty())
        .map(str::to_string);
    let fingerprint = fields.fingerprint(&what);
    let result = apply(
        store,
        &principal,
        fields.get("request_id"),
        &[fingerprint.as_bytes()],
        edit,
    )
    .await;
    match result {
        Ok(()) => {
            let task = task.map(|n| format!("&task={n}")).unwrap_or_default();
            Ok(Redirect::to(&format!("/p/{key}/validation?done={done}{task}")).into_response())
        }
        Err(err) => {
            let query = PolicyQuery {
                task,
                ..PolicyQuery::default()
            };
            let mut data = store
                .read(move |c| load_policy(c, &principal, &key, &query))
                .await?;
            let status = err.status();
            data.error = Some(err.message().to_string());
            data.draft = fields;
            Ok(html_response(status, view::policy_page(&data)))
        }
    }
}

fn lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect()
}

/// One argument per line, kept exactly; blank lines at the end are not arguments.
fn arguments(text: &str) -> Vec<String> {
    let mut found: Vec<String> = text.lines().map(str::to_string).collect();
    while found.last().is_some_and(String::is_empty) {
        found.pop();
    }
    found
}

struct Typed {
    name: String,
    command: Vec<String>,
    dir: String,
    env: std::collections::BTreeMap<String, String>,
    timeout: Option<i64>,
    cost: CostClass,
    areas: Vec<String>,
}

fn typed(fields: &Fields) -> Result<Typed, StoreError> {
    let invalid = |text: &str| StoreError::from(Rejection::Invalid(text.to_string()));
    let mut env = std::collections::BTreeMap::new();
    for line in fields.text("env").lines().filter(|l| !l.trim().is_empty()) {
        let (name, value) = line
            .split_once('=')
            .ok_or_else(|| invalid("each environment line is NAME=value"))?;
        if env
            .insert(name.trim().to_string(), value.to_string())
            .is_some()
        {
            return Err(invalid("an environment variable is named twice"));
        }
    }
    let timeout = match fields.text("timeout").trim() {
        "" => None,
        text => Some(
            text.parse()
                .map_err(|_| invalid("the time limit is a whole number of seconds"))?,
        ),
    };
    let cost = match fields.text("cost") {
        "cheap" => CostClass::Cheap,
        "expensive" => CostClass::Expensive,
        _ => CostClass::Normal,
    };
    Ok(Typed {
        name: fields.text("name").to_string(),
        command: arguments(fields.text("command")),
        dir: fields.text("dir").trim().to_string(),
        env,
        timeout,
        cost,
        areas: lines(fields.text("areas")),
    })
}

pub(super) async fn add_definition(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    let fields = Fields(form);
    let typed = typed(&fields);
    let at = key.clone();
    let what = format!("add-definition {key}");
    change(&store, principal, key, fields, what, "added", move |tx| {
        let typed = typed?;
        let new = NewTestDefinition {
            name: typed.name,
            command: typed.command,
            dir: typed.dir,
            env: typed.env,
            timeout_seconds: typed.timeout,
            cost_class: typed.cost,
            areas: typed.areas,
            ..NewTestDefinition::default()
        };
        test_definitions::create(tx, now_millis(), &principal, &at, new).map(drop)
    })
    .await
}

pub(super) async fn save_definition(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    let fields = Fields(form);
    let typed = typed(&fields);
    let at = key.clone();
    let what = format!("save-definition {key} {id}");
    change(&store, principal, key, fields, what, "saved", move |tx| {
        let typed = typed?;
        let patch = TestDefinitionPatch {
            name: Some(typed.name),
            command: Some(typed.command),
            dir: Some(typed.dir),
            env: Some(typed.env),
            timeout_seconds: typed.timeout,
            cost_class: Some(typed.cost),
            areas: Some(typed.areas),
            evidence: None,
        };
        test_definitions::update(tx, now_millis(), &principal, &at, id, patch).map(drop)
    })
    .await
}

pub(super) async fn remove_definition(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    let fields = Fields(form);
    let at = key.clone();
    let what = format!("remove-definition {key} {id}");
    change(&store, principal, key, fields, what, "removed", move |tx| {
        test_definitions::delete(tx, now_millis(), &principal, &at, id).map(drop)
    })
    .await
}

fn trigger_of(text: &str) -> Option<Trigger> {
    TRIGGERS.into_iter().find(|t| t.as_str() == text)
}

fn rule_of(fields: &Fields) -> Result<Rule, StoreError> {
    let trigger = trigger_of(fields.text("trigger"))
        .ok_or_else(|| StoreError::from(Rejection::Invalid("choose a trigger".into())))?;
    Ok(Rule {
        trigger,
        mode: if fields.text("mode") == "replace" {
            Mode::Replace
        } else {
            Mode::Add
        },
        definitions: fields.all("definition").map(str::to_string).collect(),
        postpone_to: trigger_of(fields.text("postpone_to")),
    })
}

/// Adds, replaces or removes one rule of a scope. A rule is named by its
/// position and by what it was when the page was drawn, so a page that is out
/// of date changes nothing.
fn edit_rules(
    tx: &Transaction<'_>,
    actor: &Principal,
    key: &str,
    fields: &Fields,
) -> Result<(), StoreError> {
    let invalid = |text: &str| StoreError::from(Rejection::Invalid(text.to_string()));
    let task = match fields.get("task") {
        Some(text) => Some(
            text.parse::<i64>()
                .map_err(|_| invalid("a task is given by its number"))?,
        ),
        None => None,
    };
    let area = fields.text("area").trim();
    let area = (!area.is_empty()).then_some(area);
    let mut rules = match task {
        Some(number) => validation_policy::task_policy(tx, key, number)?.rules,
        None => {
            let policy = validation_policy::project_policy(tx, key)?;
            match area {
                Some(area) => {
                    let wanted = aurora_store::areas::normalize(area)
                        .map_err(|why| StoreError::from(Rejection::Invalid(why)))?;
                    policy
                        .areas
                        .into_iter()
                        .find(|scope| scope.area == wanted)
                        .map(|scope| scope.rules)
                        .unwrap_or_default()
                }
                None => policy.project,
            }
        }
    };
    let remove = fields.text("action") == "remove";
    match fields.get("index") {
        Some(index) => {
            let index: usize = index
                .parse()
                .map_err(|_| invalid("there is no such rule"))?;
            let now = rules.get(index).map(serde_json::to_string).transpose()?;
            if now.as_deref() != Some(fields.text("expected")) {
                return Err(invalid(
                    "the rules changed since this page was loaded; look again",
                ));
            }
            if remove {
                rules.remove(index);
            } else {
                rules[index] = rule_of(fields)?;
            }
        }
        None => rules.push(rule_of(fields)?),
    }
    let now = now_millis();
    match task {
        Some(number) => {
            validation_policy::set_task_rules(tx, now, actor, key, number, &rules).map(drop)
        }
        None => validation_policy::set_rules(tx, now, actor, key, area, &rules).map(drop),
    }
}

pub(super) async fn save_rule(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    let fields = Fields(form);
    let at = key.clone();
    let what = format!("rule {key}");
    let done = if fields.text("action") == "remove" {
        "removed"
    } else {
        "saved"
    };
    let posted = fields.clone();
    change(&store, principal, key, fields, what, done, move |tx| {
        edit_rules(tx, &principal, &at, &posted)
    })
    .await
}

/// "Run now": one definition, or everything the policy lists under `manual`,
/// on a task's newest revision; or one definition on a given revision again.
pub(super) async fn run_now(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Extension(validations): Extension<Validations>,
    Path(key): Path<String>,
    Form(form): Form<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    let fields = Fields(form);
    let posted = fields.clone();
    let at = key.clone();
    let fingerprint = fields.fingerprint(&format!("run {key}"));
    // Whether the policy had anything to run by hand.
    let empty = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let nothing = empty.clone();
    let result = apply(
        &store,
        &principal,
        fields.get("request_id"),
        &[fingerprint.as_bytes()],
        move |tx| {
            let invalid = |text: &str| StoreError::from(Rejection::Invalid(text.to_string()));
            let now = now_millis();
            if let Some(revision) = posted.get("revision_id") {
                let new = NewValidationRun {
                    definition_id: posted
                        .text("definition")
                        .parse()
                        .map_err(|_| invalid("choose a test definition"))?,
                    revision_id: revision
                        .parse()
                        .map_err(|_| invalid("there is no such revision"))?,
                };
                return validation_runs::create(tx, now, &principal, &at, new).map(drop);
            }
            let typed = posted.text("number").trim();
            let number: i64 = typed
                .rsplit('-')
                .next()
                .unwrap_or_default()
                .parse()
                .map_err(|_| invalid("a task is given by its number"))?;
            match posted.text("definition") {
                "manual" => {
                    let runs = validation_triggers::run_manual(tx, now, &principal, &at, number)?;
                    nothing.store(runs.is_empty(), std::sync::atomic::Ordering::Relaxed);
                    Ok(())
                }
                id => {
                    let id = id
                        .parse()
                        .map_err(|_| invalid("choose a test definition"))?;
                    validation_triggers::run_on_newest(tx, now, &principal, &at, number, id)
                        .map(drop)
                }
            }
        },
    )
    .await;
    match result {
        Ok(()) => {
            validations.kick();
            let done = if empty.load(std::sync::atomic::Ordering::Relaxed) {
                "nothing"
            } else {
                "queued"
            };
            Ok(Redirect::to(&format!("/p/{key}/validation/runs?done={done}")).into_response())
        }
        Err(err) => {
            let status = err.status();
            let message = err.message().to_string();
            let mut data = store
                .read(move |c| load_runs(c, &principal, &key, None))
                .await?;
            data.error = Some(message);
            data.draft = fields;
            Ok(html_response(status, view::runs_page(&data)))
        }
    }
}
