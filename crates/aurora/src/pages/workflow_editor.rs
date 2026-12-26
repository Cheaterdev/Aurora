//! The workflow pages of a project: the list, the editor of one definition and
//! the import of a template.
//!
//! The editor holds a draft: the text of the definition. The forms of its
//! nodes and links are drawn from that text, and a post writes the changed
//! fields back into it, so both show the same thing. Checking changes nothing;
//! saving goes through the store functions of the REST API.

use std::collections::{BTreeMap, HashMap};

use aurora_store::auth::{self as store_auth, Principal, Role, User};
use aurora_store::automations::Firing;
use aurora_store::documents;
use aurora_store::projects::{self, Project};
use aurora_store::test_definitions;
use aurora_store::workflow_layout::{self, BLOCK, Layout};
use aurora_store::workflow_templates::{self, Binding, Import, Imported, STARTER_NAME, Template};
use aurora_store::workflows::{self, Draft, Edit, Problem, Workflow};
use aurora_store::{Rejection, Store, StoreError, now_millis};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;
use serde_json::Value;

use super::contexts::{apply, fresh_request_id};
use super::workflow_canvas::{items, text};
use super::workflow_condition as cond;
use super::workflow_fields::{self as fields, Choices};
use super::workflow_ops as ops;
use super::{
    PageResult, encode_component, html_response, no_store, ok, workflow_editor_view,
    workflow_import_view,
};
use crate::routes::ApiError;

/// The text a new workflow starts from: nothing to delete before building.
const NEW_TEXT: &str = r#"{
  "name": "",
  "budget": { "max_runs_per_day": 20 },
  "nodes": [],
  "links": []
}"#;

pub struct Shell {
    pub user: User,
    pub project: Project,
    pub request_id: String,
    pub notice: Option<&'static str>,
    pub error: Option<String>,
}

pub struct ListData {
    pub shell: Shell,
    pub workflows: Vec<Workflow>,
    /// How many problems each workflow has now, in the same order.
    pub problems: Vec<usize>,
    /// The firing log of the automation rules, one page of it.
    pub rule_log: Vec<Firing>,
    pub older: Option<i64>,
    /// This is an older page of the log.
    pub paged: bool,
    pub now: i64,
}

pub struct EditorData {
    pub shell: Shell,
    /// `None` for a workflow not saved yet.
    pub saved: Option<Workflow>,
    /// The version the draft started from.
    pub version: i64,
    /// The text box, as typed.
    pub text: String,
    /// The last text that was JSON; the forms and the picture show it.
    pub base: Value,
    pub base_text: String,
    pub choices: Choices,
    pub problems: Vec<Problem>,
    /// Save was asked for and the problems kept the draft from being saved.
    pub not_saved: bool,
    /// The draft differs from what is saved.
    pub unsaved: bool,
    /// Where the canvas draws the nodes.
    pub layout: Layout,
    /// The positions differ from the stored ones and go with the next save.
    pub moved: bool,
}

pub struct ImportData {
    pub shell: Shell,
    pub form: ImportForm,
    /// What the form's text stands for. `None`: a file is still to be given.
    pub template: Option<Template>,
    /// The agents of the project.
    pub agents: Vec<String>,
    /// The webhooks of the project.
    pub webhooks: Vec<String>,
    /// An update the project was offered and has not applied.
    pub offer: Option<Imported>,
}

impl ImportData {
    /// The form changes a workflow of the project instead of making one.
    pub fn updating(&self) -> bool {
        self.offer.is_some() || !self.form.update.is_empty()
    }
}

fn notice_text(code: Option<&str>) -> Option<&'static str> {
    Some(match code? {
        "created" => "The workflow was created. It is off.",
        "saved" => "The workflow was saved.",
        "on" => "The workflow is on. It reacts to events from now on.",
        "off" => "The workflow is off.",
        "imported" => "The template was imported. The workflow is off.",
        "updated" => "The update was applied.",
        _ => return None,
    })
}

type Conn = aurora_store::rusqlite::Connection;

fn shell(
    c: &Conn,
    principal: &Principal,
    key: &str,
    done: Option<&str>,
) -> Result<Shell, StoreError> {
    Ok(Shell {
        user: store_auth::get_user(c, principal.user_id)?,
        project: projects::get_project(c, key)?,
        request_id: fresh_request_id(),
        notice: notice_text(done),
        error: None,
    })
}

fn pretty(value: &impl serde::Serialize) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

fn choices(c: &Conn, principal: &Principal, key: &str) -> Result<Choices, StoreError> {
    Ok(Choices {
        agents: workflows::agent_names(c, principal, key)?,
        columns: projects::list_columns(c, key)?
            .into_iter()
            .map(|column| (column.id, column.name))
            .collect(),
        labels: projects::list_labels(c, key)?
            .into_iter()
            .map(|label| (label.id, label.name))
            .collect(),
        types: projects::list_issue_types(c, key)?
            .into_iter()
            .map(|kind| (kind.id, kind.name))
            .collect(),
        users: store_auth::list_users(c)?
            .into_iter()
            .filter(|user| !user.disabled)
            .map(|user| (user.id, user.name))
            .collect(),
        teams: aurora_store::teams::list(c)?
            .into_iter()
            .filter(|team| team.enabled)
            .map(|team| (team.user_id, team.name))
            .collect(),
        webhooks: webhook_names(c, principal, key)?,
        tests: test_definitions::list(c, key)?
            .into_iter()
            .map(|definition| definition.name)
            .collect(),
        documents: documents::list_documents(c, key, false)?
            .into_iter()
            .map(|document| (document.id, document.title))
            .collect(),
    })
}

/// Agents may not read webhooks, and cannot save a workflow that sends anyway.
fn webhook_names(c: &Conn, principal: &Principal, key: &str) -> Result<Vec<String>, StoreError> {
    if principal.role == Role::Agent {
        return Ok(Vec::new());
    }
    Ok(aurora_store::webhooks::list(c, principal, key)?
        .into_iter()
        .map(|hook| hook.name)
        .collect())
}

/// The editor of the saved workflow `name`, or of a new one.
fn editor(
    c: &Conn,
    principal: &Principal,
    key: &str,
    name: Option<&str>,
    done: Option<&str>,
) -> Result<EditorData, StoreError> {
    let saved = name
        .map(|name| workflows::get_workflow(c, principal, key, name))
        .transpose()?;
    let text = saved
        .as_ref()
        .map_or_else(|| NEW_TEXT.to_string(), |w| pretty(&w.definition));
    let base: Value = serde_json::from_str(&text)?;
    let mut data = EditorData {
        shell: shell(c, principal, key, done)?,
        version: saved.as_ref().map_or(0, |w| w.version),
        base_text: text.clone(),
        text,
        base,
        choices: choices(c, principal, key)?,
        problems: Vec::new(),
        not_saved: false,
        unsaved: saved.is_none(),
        layout: saved.as_ref().map(|w| w.layout.clone()).unwrap_or_default(),
        moved: false,
        saved,
    };
    // Agents and columns may have changed since it was saved.
    data.problems = check(c, principal, key, &data.base)?;
    Ok(data)
}

fn check(
    c: &Conn,
    principal: &Principal,
    key: &str,
    definition: &Value,
) -> Result<Vec<Problem>, StoreError> {
    let draft = Draft {
        definition: definition.clone(),
    };
    let mut problems = workflows::check_draft(c, principal, key, draft)?.problems;
    for problem in &mut problems {
        if let Some(words) = not_done(problem, definition) {
            problem.message = words.into();
        }
    }
    Ok(problems)
}

pub const NEEDS_CONTENT: &str = "Add an action or a step";
pub const NEEDS_NAME: &str = "Give the workflow a name";
pub const NEEDS_AGENT: &str = "Choose an agent";
pub const NEEDS_WEBHOOK: &str = "Choose a webhook";

/// The words for something only not filled in yet, in place of the store's,
/// which are written for a caller of the API.
fn not_done(problem: &Problem, definition: &Value) -> Option<&'static str> {
    let path = problem.path.as_str();
    let message = problem.message.as_str();
    if path == "nodes" && items(definition, "links").is_empty() {
        items(definition, "nodes")
            .is_empty()
            .then_some(NEEDS_CONTENT)
    } else if path == "name" && text(definition, "name").trim().is_empty() {
        Some(NEEDS_NAME)
    } else if path.ends_with(".agent") && message == "unknown agent \"\"" {
        Some(NEEDS_AGENT)
    } else if path.ends_with(".webhook") && message.starts_with("there is no webhook named \"\"") {
        Some(NEEDS_WEBHOOK)
    } else {
        None
    }
}

#[derive(Deserialize)]
pub(super) struct PageQuery {
    done: Option<String>,
    /// Only older entries of the rule firing log.
    before: Option<i64>,
}

fn load_list(
    c: &Conn,
    principal: &Principal,
    key: &str,
    done: Option<&str>,
    before: Option<i64>,
) -> Result<ListData, StoreError> {
    let workflows = workflows::list_workflows(c, principal, key)?;
    // Agents and columns may have changed since a workflow was saved.
    let problems = workflows
        .iter()
        .map(|workflow| {
            let definition = serde_json::to_value(&workflow.definition)?;
            Ok(check(c, principal, key, &definition)?.len())
        })
        .collect::<Result<_, StoreError>>()?;
    let (rule_log, older) = super::automations::log_page(c, key, before)?;
    Ok(ListData {
        rule_log,
        older,
        paged: before.is_some(),
        now: now_millis(),
        workflows,
        problems,
        shell: shell(c, principal, key, done)?,
    })
}

pub(super) async fn list(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Query(query): Query<PageQuery>,
) -> PageResult {
    let data = store
        .read(move |c| load_list(c, &principal, &key, query.done.as_deref(), query.before))
        .await?;
    Ok(no_store(ok(workflow_editor_view::list(&data))))
}

pub(super) async fn new_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
) -> PageResult {
    let data = store
        .read(move |c| editor(c, &principal, &key, None, None))
        .await?;
    Ok(no_store(ok(workflow_editor_view::editor(&data))))
}

pub(super) async fn edit_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, name)): Path<(String, String)>,
    Query(query): Query<PageQuery>,
) -> PageResult {
    let data = store
        .read(move |c| editor(c, &principal, &key, Some(&name), query.done.as_deref()))
        .await?;
    Ok(no_store(ok(workflow_editor_view::editor(&data))))
}

fn to_editor(key: &str, name: &str, done: &str) -> Response {
    let name = encode_component(name);
    Redirect::to(&format!("/p/{key}/workflows/{name}?done={done}")).into_response()
}

pub(super) async fn create(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Form(form): Form<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    submit(store, principal, key, None, form).await
}

pub(super) async fn save(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, name)): Path<(String, String)>,
    Form(form): Form<HashMap<String, String>>,
) -> Result<Response, ApiError> {
    submit(store, principal, key, Some(name), form).await
}

/// Moves the position of a renamed node to its new key. A node is taken as
/// renamed when it kept its place in the list and the old key is gone. Says
/// whether a position moved.
fn follow_renames(before: &Value, after: &Value, layout: &mut Layout) -> bool {
    let mut followed = false;
    for (list, prefix) in [("nodes", ""), ("links", BLOCK)] {
        let (old, new) = (items(before, list), items(after, list));
        if old.len() != new.len() {
            continue;
        }
        let has = |list: &[Value], key: &str| list.iter().any(|item| text(item, "key") == key);
        for (was, is) in old.iter().zip(new) {
            let (was, is) = (text(was, "key"), text(is, "key"));
            if was != is
                && !has(new, was)
                && !has(old, is)
                && let Some(at) = layout.remove(&format!("{prefix}{was}"))
            {
                layout.insert(format!("{prefix}{is}"), at);
                followed = true;
            }
        }
    }
    followed
}

/// A post of the editor: `op` is `save`, a change of the draft's nodes or links
/// (see [`ops::run`]) which is then checked, or `check`.
async fn submit(
    store: Store,
    principal: Principal,
    key: String,
    name: Option<String>,
    form: HashMap<String, String>,
) -> Result<Response, ApiError> {
    let sent = |field: &str| form.get(field).map_or("", String::as_str);
    let text = sent("text").replace("\r\n", "\n");
    let base_text = sent("base").replace("\r\n", "\n");
    let version: i64 = sent("version").parse().unwrap_or(0);
    let saving = sent("op") == "save";
    let (at, wanted) = (key.clone(), name.clone());
    let mut data = store
        .read(move |c| editor(c, &principal, &at, wanted.as_deref(), None))
        .await?;
    data.version = version;
    data.unsaved = true;
    // Absent or unreadable: the stored positions stay as they are.
    if let Ok(placed) = serde_json::from_str::<Layout>(sent("layout")) {
        data.layout = placed;
        data.moved = true;
    }
    let base: Value = serde_json::from_str(&base_text).unwrap_or_else(|_| data.base.clone());
    let mut filled_form = form.clone();
    fields::gather_picks(&base, &mut filled_form, &data.choices);
    cond::gather(&base, &mut filled_form, &data.choices);
    let from_fields = fields::apply(&base, &filled_form, &data.choices);
    let typed = text.trim() != base_text.trim();
    let filled = from_fields != base;
    let draft: Result<Value, String> = match (typed, filled) {
        (true, true) => Err(
            "Both the text and the fields were changed. Check after changing one of them, \
             so that neither is lost."
                .into(),
        ),
        (true, false) => serde_json::from_str(&text)
            .map_err(|err| format!("The text is not a definition: {err}")),
        _ => Ok(from_fields),
    };
    let mut draft = match draft {
        Ok(draft) => draft,
        Err(message) => {
            data.text = text;
            data.base_text = pretty(&base);
            data.base = base;
            data.problems = Vec::new();
            data.shell.error = Some(if saving { not_saved(&message) } else { message });
            let status = axum::http::StatusCode::UNPROCESSABLE_ENTITY;
            return Ok(html_response(status, workflow_editor_view::editor(&data)));
        }
    };
    let changed = ops::run(&mut draft, sent("op"), &form, &data.choices);
    // Typed text stays as typed; changed fields and buttons rewrite it.
    data.text = if changed || (filled && !typed) {
        pretty(&draft)
    } else {
        text
    };
    data.base_text = data.text.clone();
    data.base = draft.clone();
    data.moved |= follow_renames(&base, &draft, &mut data.layout);
    let placed = data.moved.then(|| data.layout.clone());
    let (checked, mut wrong) = fields::mistyped(&draft, &data.choices);
    let (by, at) = (principal, key.clone());
    let mut found = store.read(move |c| check(c, &by, &at, &checked)).await?;
    // What the checks say about a stand-in says nothing about the draft.
    found.retain(|problem| !wrong.iter().any(|w| w.path == problem.path));
    wrong.append(&mut found);
    data.problems = wrong;
    data.unsaved = data.saved.as_ref().is_none_or(|w| {
        serde_json::to_value(&w.definition).ok().as_ref() != Some(&data.base)
            || (data.moved && w.layout != data.layout)
    });
    if !saving || !data.problems.is_empty() {
        data.not_saved = saving;
        let status = if saving {
            axum::http::StatusCode::UNPROCESSABLE_ENTITY
        } else {
            axum::http::StatusCode::OK
        };
        return Ok(html_response(status, workflow_editor_view::editor(&data)));
    }
    let saved_name = draft
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let positions = serde_json::to_string(&placed).unwrap_or_default();
    let fingerprint = [
        b"save-workflow".as_slice(),
        key.as_bytes(),
        name.as_deref().unwrap_or("").as_bytes(),
        data.base_text.as_bytes(),
        positions.as_bytes(),
    ];
    let (by, at, current) = (principal, key.clone(), name.clone());
    let result = apply(
        &store,
        &principal,
        form.get("request_id").map(String::as_str),
        &fingerprint,
        move |tx| {
            let stored = match current {
                Some(current) => {
                    let edit = Edit {
                        version,
                        definition: draft,
                    };
                    workflows::update_workflow(tx, now_millis(), &by, &at, &current, edit)?
                }
                None => {
                    let new = Draft { definition: draft };
                    workflows::create_workflow(tx, now_millis(), &by, &at, new)?
                }
            };
            if let Some(placed) = placed {
                let name = &stored.definition.name;
                workflow_layout::set_layout(tx, now_millis(), &by, &at, name, placed)?;
            }
            Ok(())
        },
    )
    .await;
    match result {
        Ok(()) => {
            let done = if name.is_some() { "saved" } else { "created" };
            Ok(to_editor(&key, &saved_name, done))
        }
        Err(err) => {
            data.shell.error = Some(not_saved(err.message()));
            Ok(html_response(
                err.status(),
                workflow_editor_view::editor(&data),
            ))
        }
    }
}

fn not_saved(why: &str) -> String {
    format!("Not saved. {why}")
}

#[derive(Deserialize)]
pub(super) struct ToggleForm {
    enabled: String,
    request_id: Option<String>,
    #[serde(default)]
    from_list: bool,
}

pub(super) async fn toggle(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, name)): Path<(String, String)>,
    Form(form): Form<ToggleForm>,
) -> Result<Response, ApiError> {
    let enabled = form.enabled == "yes";
    let word: &[u8] = if enabled { b"on" } else { b"off" };
    let (by, at, which) = (principal, key.clone(), name.clone());
    let result = apply(
        &store,
        &principal,
        form.request_id.as_deref(),
        &[b"toggle-workflow", key.as_bytes(), name.as_bytes(), word],
        move |tx| workflows::set_enabled(tx, now_millis(), &by, &at, &which, enabled).map(|_| ()),
    )
    .await;
    let done = if enabled { "on" } else { "off" };
    match result {
        Ok(()) if form.from_list => {
            Ok(Redirect::to(&format!("/p/{key}/workflows?done={done}")).into_response())
        }
        Ok(()) => Ok(to_editor(&key, &name, done)),
        Err(err) if form.from_list => {
            let mut data = store
                .read(move |c| load_list(c, &principal, &key, None, None))
                .await?;
            data.shell.error = Some(err.message().to_string());
            Ok(html_response(
                err.status(),
                workflow_editor_view::list(&data),
            ))
        }
        Err(err) => {
            let mut data = store
                .read(move |c| editor(c, &principal, &key, Some(&name), None))
                .await?;
            data.shell.error = Some(err.message().to_string());
            Ok(html_response(
                err.status(),
                workflow_editor_view::editor(&data),
            ))
        }
    }
}

#[derive(Deserialize, Default, Clone)]
#[serde(default)]
pub struct ImportForm {
    pub template: String,
    pub roles: String,
    pub name: String,
    pub plan_document: String,
    pub update: String,
    pub request_id: String,
    /// `roles`: only show the page that gives the roles an agent.
    pub step: String,
    /// `name = webhook` lines, as `roles`.
    pub webhooks: String,
    /// The agent picked for each role, as `role.NAME`, and the webhook for
    /// each one of the file, as `webhook.NAME`.
    #[serde(flatten)]
    pub picks: BTreeMap<String, String>,
}

impl ImportForm {
    /// Writes the picked agents into the lines of `roles`.
    fn take_picks(&mut self) {
        for (name, agent) in std::mem::take(&mut self.picks) {
            if let Some(role) = name.strip_prefix("role.")
                && !agent.trim().is_empty()
            {
                self.roles.push_str(&format!("\n{role} = {agent}"));
            }
            if let Some(hook) = name.strip_prefix("webhook.")
                && !agent.trim().is_empty()
            {
                self.webhooks.push_str(&format!("\n{hook} = {agent}"));
            }
        }
    }

    pub fn webhook_of(&self, name: &str) -> Option<&str> {
        self.webhooks
            .lines()
            .rev()
            .filter_map(|line| line.rsplit_once('='))
            .find(|(file, _)| file.trim().eq_ignore_ascii_case(name))
            .map(|(_, here)| here.trim())
    }

    pub fn agent_of(&self, role: &str) -> Option<&str> {
        self.roles
            .lines()
            .rev()
            .filter_map(|line| line.split_once('='))
            .find(|(name, _)| name.trim().eq_ignore_ascii_case(role))
            .map(|(_, agent)| agent.trim())
    }
}

#[derive(Deserialize)]
pub(super) struct ImportQuery {
    /// Set: a file is to be given.
    file: Option<String>,
    /// The name of a shipped template; the starter if absent.
    template: Option<String>,
}

fn import_data(
    c: &Conn,
    principal: &Principal,
    key: &str,
    form: ImportForm,
    template: Option<Template>,
) -> Result<ImportData, StoreError> {
    Ok(ImportData {
        shell: shell(c, principal, key, None)?,
        agents: workflows::agent_names(c, principal, key)?,
        webhooks: webhook_names(c, principal, key)?,
        form,
        template,
        offer: None,
    })
}

pub(super) async fn import_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Query(query): Query<ImportQuery>,
) -> PageResult {
    let mut form = ImportForm::default();
    let mut template = None;
    if query.file.is_none() {
        let name = query.template.as_deref().unwrap_or(STARTER_NAME);
        // Only a shipped name: a file never travels in an address.
        if workflow_templates::shipped(name).is_none() {
            return Err(StoreError::from(Rejection::NotFound("template".into())).into());
        }
        template = Some(workflow_templates::open(&Value::from(name))?);
        form.template = name.into();
    }
    let data = store
        .read(move |c| {
            workflows::list_workflows(c, &principal, &key)?;
            import_data(c, &principal, &key, form, template)
        })
        .await?;
    Ok(no_store(ok(workflow_import_view::import(&data))))
}

fn template_of(form: &ImportForm) -> Result<Value, String> {
    let text = form.template.trim();
    if text.is_empty() {
        return Err("Choose a file or paste its text.".into());
    }
    if workflow_templates::shipped(text).is_some() {
        return Ok(Value::from(text));
    }
    serde_json::from_str(text).map_err(|err| format!("The file is not a template: {err}"))
}

fn invalid(message: String) -> ApiError {
    ApiError::from(StoreError::from(Rejection::Invalid(message)))
}

fn request(form: &ImportForm, template: Value, own_name: &str) -> Result<Import, String> {
    let mut roles = BTreeMap::new();
    for line in form.roles.lines().filter(|l| !l.trim().is_empty()) {
        let (role, agent) = line
            .split_once('=')
            .ok_or_else(|| format!("Write a role as `Role = agent`, not {line:?}"))?;
        let binding = serde_json::from_value::<Binding>(Value::from(agent.trim()))
            .map_err(|err| err.to_string())?;
        roles.insert(role.trim().to_string(), binding);
    }
    let number = |text: &str, what: &str| -> Result<Option<i64>, String> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        text.parse()
            .map(Some)
            .map_err(|_| format!("{what} must be a number"))
    };
    // A webhook's name may hold `=`; the project's own is after the last one.
    let webhooks = form
        .webhooks
        .lines()
        .filter_map(|line| line.rsplit_once('='))
        .map(|(file, here)| (file.trim().to_string(), here.trim().to_string()))
        .collect();
    Ok(Import {
        template,
        roles,
        webhooks,
        // The template's own name says nothing: a workflow that took an earlier
        // version may have another name here and is still offered the update.
        name: Some(form.name.trim().to_string()).filter(|n| !n.is_empty() && n != own_name),
        plan_document: number(&form.plan_document, "The plan document")?,
        update: number(&form.update, "The version to update")?,
    })
}

pub(super) async fn import(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Form(mut form): Form<ImportForm>,
) -> Result<Response, ApiError> {
    form.take_picks();
    let opened = template_of(&form).map_err(invalid).and_then(|raw| {
        let template = workflow_templates::open(&raw)?;
        Ok((raw, template))
    });
    let (raw, template) = match opened {
        Ok(opened) => opened,
        Err(err) => {
            let mut data = store
                .read(move |c| import_data(c, &principal, &key, form, None))
                .await?;
            data.shell.error = Some(err.message().to_string());
            return Ok(html_response(
                err.status(),
                workflow_import_view::import(&data),
            ));
        }
    };
    if form.step == "roles" {
        let data = store
            .read(move |c| {
                workflows::list_workflows(c, &principal, &key)?;
                import_data(c, &principal, &key, form, Some(template))
            })
            .await?;
        return Ok(no_store(ok(workflow_import_view::import(&data))));
    }
    let done = std::sync::Arc::new(std::sync::Mutex::new(None));
    let result = match request(&form, raw, &template.name) {
        Ok(wanted) => {
            let (by, at, slot) = (principal, key.clone(), done.clone());
            apply(
                &store,
                &principal,
                Some(&form.request_id),
                &[
                    b"import-workflow",
                    key.as_bytes(),
                    form.template.as_bytes(),
                    form.roles.as_bytes(),
                    form.webhooks.as_bytes(),
                    form.name.as_bytes(),
                    form.plan_document.as_bytes(),
                    form.update.as_bytes(),
                ],
                move |tx| {
                    let imported = workflow_templates::import(tx, now_millis(), &by, &at, wanted)?;
                    *slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(imported);
                    Ok(())
                },
            )
            .await
        }
        Err(message) => Err(invalid(message)),
    };
    let imported = done.lock().unwrap_or_else(|p| p.into_inner()).take();
    let at = key.clone();
    let mut data = store
        .read(move |c| import_data(c, &principal, &at, form, Some(template)))
        .await?;
    match (result, imported) {
        (Err(err), _) => {
            data.shell.error = Some(err.message().to_string());
            Ok(html_response(
                err.status(),
                workflow_import_view::import(&data),
            ))
        }
        (Ok(()), Some(imported)) => match &imported.update {
            Some(update) if !update.applied => {
                data.offer = Some(imported);
                Ok(no_store(ok(workflow_import_view::import(&data))))
            }
            update => {
                let done = if update.is_some() {
                    "updated"
                } else {
                    "imported"
                };
                Ok(to_editor(&key, &imported.workflow.definition.name, done))
            }
        },
        // The same form sent again: it was imported the first time.
        (Ok(()), None) => {
            Ok(Redirect::to(&format!("/p/{key}/workflows?done=imported")).into_response())
        }
    }
}
