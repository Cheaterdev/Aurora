//! The validation pages of a project: one page with the tests, the rules that
//! say when they run and the recent runs in tabs (`/p/{key}/validation`, and
//! `.../runs` with the runs in front), and one run with its output
//! (`.../runs/{id}`).
//!
//! The forms are plain posts through the same store functions as the REST API,
//! so permissions and events are the same. A refused form comes back as the
//! page with the reason and what was typed. Everyone signed in may read; the
//! forms are the owner's.

use std::collections::BTreeMap;

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::projects::{self, Project};
use aurora_store::rusqlite::{Connection, Transaction};
use aurora_store::test_definitions::{
    self, CostClass, NewTestDefinition, TestDefinition, TestDefinitionPatch,
};
use aurora_store::validation_policy::{
    self, EffectivePolicy, Mode, ProjectPolicy, Rule, TRIGGERS, Trigger,
};
use aurora_store::validation_runs::{self, NewValidationRun, Overview, ValidationRun};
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

/// The task or area the effective policy is shown for, and the tab to open.
#[derive(Default, Deserialize)]
pub(super) struct PageQuery {
    done: Option<String>,
    task: Option<String>,
    area: Option<String>,
    /// Either of the two, as typed.
    check: Option<String>,
    tab: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Tests,
    Rules,
    Results,
}

pub struct TaskRules {
    pub number: i64,
    pub rules: Vec<Rule>,
}

pub struct PageData {
    pub user: User,
    pub project: Project,
    pub manage: bool,
    pub tab: Tab,
    pub definitions: Vec<TestDefinition>,
    pub policy: ProjectPolicy,
    /// What applies to the task or area asked for.
    pub effective: Option<EffectivePolicy>,
    pub task: Option<TaskRules>,
    /// The task or area asked for, to fill the form again.
    pub asked: String,
    /// Why the effective policy asked for cannot be shown.
    pub lookup_error: Option<String>,
    pub runs: Vec<ValidationRun>,
    pub titles: BTreeMap<i64, String>,
    pub overview: Overview,
    pub now: i64,
    pub notice: Option<&'static str>,
    pub error: Option<String>,
    /// The refused form's fields; its `form` field says which one.
    pub draft: Fields,
}

pub struct RunData {
    pub user: User,
    pub project: Project,
    pub manage: bool,
    pub run: ValidationRun,
    pub title: String,
}

/// How far back the figures over the results look.
const FIGURES_MS: i64 = 14 * 24 * 3600 * 1000;

fn notice_text(code: Option<&str>) -> Option<&'static str> {
    Some(match code? {
        "added" => "The test was added.",
        "saved" => "Saved.",
        "removed" => "Removed.",
        "queued" => "The run was queued. Reload to follow it.",
        "nothing" => "No rule lists anything to run by hand for that task.",
        _ => return None,
    })
}

/// `12` and `KEY-12` name a task; anything else is an area.
fn names_a_task(key: &str, text: &str) -> bool {
    let digits = match text.rsplit_once('-') {
        Some((prefix, digits)) if prefix.eq_ignore_ascii_case(key) => digits,
        Some(_) => return false,
        None => text,
    };
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

fn load(
    conn: &Connection,
    principal: &Principal,
    key: &str,
    query: &PageQuery,
) -> Result<PageData, StoreError> {
    let project = projects::get_project(conn, key)?;
    let trimmed = |text: &Option<String>| text.as_deref().unwrap_or_default().trim().to_string();
    let mut asked_task = trimmed(&query.task);
    let mut asked_area = trimmed(&query.area);
    let check = trimmed(&query.check);
    if names_a_task(key, &check) {
        asked_task = check;
    } else if !check.is_empty() {
        asked_area = check;
    }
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
    let asked = match &task {
        Some(task) => format!("{}-{}", project.key, task.number),
        None if asked_task.is_empty() => asked_area,
        None => asked_task,
    };
    let now = now_millis();
    let runs = validation_runs::list(conn, key, None)?;
    Ok(PageData {
        user: store_auth::get_user(conn, principal.user_id)?,
        manage: principal.is_owner(),
        // The dialog that answers a question about a task or area belongs to the rules.
        tab: match query.tab.as_deref() {
            Some("results") => Tab::Results,
            Some("rules") => Tab::Rules,
            _ if !asked.is_empty() => Tab::Rules,
            _ => Tab::Tests,
        },
        definitions: test_definitions::list(conn, key)?,
        policy: validation_policy::project_policy(conn, key)?,
        project,
        effective,
        task,
        asked,
        lookup_error,
        titles: validation_runs::task_titles(conn, key, &runs)?,
        runs,
        overview: validation_runs::overview(conn, key, now - FIGURES_MS)?,
        now,
        notice: notice_text(query.done.as_deref()),
        error: None,
        draft: Fields::default(),
    })
}

pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Query(query): Query<PageQuery>,
) -> PageResult {
    let data = store
        .read(move |c| load(c, &principal, &key, &query))
        .await?;
    Ok(no_store(ok(view::page(&data))))
}

/// The same page with the results in front.
pub(super) async fn runs_page(
    state: State<Store>,
    principal: Extension<Principal>,
    key: Path<String>,
    Query(mut query): Query<PageQuery>,
) -> PageResult {
    query.tab = Some("results".into());
    page(state, principal, key, Query(query)).await
}

pub(super) async fn run_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> PageResult {
    let data = store
        .read(move |c| {
            let run = validation_runs::get(c, &key, id)?;
            let mut titles = validation_runs::task_titles(c, &key, std::slice::from_ref(&run))?;
            Ok(RunData {
                project: projects::get_project(c, &key)?,
                user: store_auth::get_user(c, principal.user_id)?,
                manage: principal.is_owner(),
                title: titles.remove(&run.number).unwrap_or_default(),
                run,
            })
        })
        .await?;
    Ok(no_store(ok(view::run_page(&data))))
}

/// The page again, with the form that was refused.
async fn refused(
    store: &Store,
    principal: Principal,
    key: String,
    query: PageQuery,
    fields: Fields,
    err: ApiError,
) -> Result<Response, ApiError> {
    let mut data = store
        .read(move |c| load(c, &principal, &key, &query))
        .await?;
    data.error = Some(err.message().to_string());
    data.draft = fields;
    Ok(html_response(err.status(), view::page(&data)))
}

/// Applies one change of the definitions or the policy and answers with a
/// redirect, or with the page and the reason. `back` is what the redirect
/// says was done, and the tab it opens.
async fn change(
    store: &Store,
    principal: Principal,
    key: String,
    fields: Fields,
    what: String,
    back: (&str, &str),
    edit: impl FnOnce(&Transaction<'_>) -> Result<(), StoreError> + Send + 'static,
) -> Result<Response, ApiError> {
    let (done, tab) = back;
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
            let at = task.map_or_else(|| format!("tab={tab}"), |n| format!("task={n}"));
            Ok(Redirect::to(&format!("/p/{key}/validation?done={done}&{at}")).into_response())
        }
        Err(err) => {
            let query = PageQuery {
                task,
                tab: Some(tab.to_string()),
                ..PageQuery::default()
            };
            refused(store, principal, key, query, fields, err).await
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

/// The program on the first line, then one argument per line, kept exactly;
/// blank lines at the end are not arguments. A program with spaces must be
/// quoted, so that a command typed on one line is not saved as its name.
fn command_of(text: &str) -> Result<Vec<String>, StoreError> {
    let mut found: Vec<String> = text.lines().map(str::to_string).collect();
    while found.last().is_some_and(String::is_empty) {
        found.pop();
    }
    if let Some(program) = found.first_mut() {
        let typed = program.trim();
        let quoted = typed
            .strip_prefix('"')
            .and_then(|rest| rest.strip_suffix('"'))
            .filter(|inner| !inner.contains('"'));
        if quoted.is_none() && typed.contains(char::is_whitespace) {
            return Err(Rejection::Invalid(
                "the first line is the program only: put each argument on its own line, \
                 or put a program path that has spaces in quotes"
                    .into(),
            )
            .into());
        }
        *program = quoted.unwrap_or(typed).to_string();
    }
    Ok(found)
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
        command: command_of(fields.text("command"))?,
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
    let back = ("added", "tests");
    change(&store, principal, key, fields, what, back, move |tx| {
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
    let back = ("saved", "tests");
    change(&store, principal, key, fields, what, back, move |tx| {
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
    let back = ("removed", "tests");
    change(&store, principal, key, fields, what, back, move |tx| {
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
    let rule = Rule {
        trigger,
        mode: if fields.text("mode") == "replace" {
            Mode::Replace
        } else {
            Mode::Add
        },
        definitions: fields.all("definition").map(str::to_string).collect(),
        postpone_to: trigger_of(fields.text("postpone_to")),
    };
    // An empty replacement is how a scope switches a trigger off.
    if rule.definitions.is_empty() && (rule.mode == Mode::Add || rule.postpone_to.is_some()) {
        return Err(Rejection::Invalid("choose at least one test".into()).into());
    }
    Ok(rule)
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
    let back = (done, "rules");
    change(&store, principal, key, fields, what, back, move |tx| {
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
            let query = PageQuery {
                tab: Some("results".into()),
                ..PageQuery::default()
            };
            refused(&store, principal, key, query, fields, err).await
        }
    }
}
