//! The workflow pages of a project: the list, the editor of one definition and
//! the import of a template.
//!
//! The editor holds a draft: the text of the definition. The forms of its
//! nodes and links are drawn from that text, and a post writes the changed
//! fields back into it, so both show the same thing. Checking changes nothing;
//! saving goes through the store functions of the REST API.

use std::collections::{BTreeMap, HashMap};

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::projects::{self, Project};
use aurora_store::workflow_layout::{self, Layout};
use aurora_store::workflow_templates::{self, Binding, Import, Imported, STARTER_NAME};
use aurora_store::workflows::{self, Draft, Edit, Problem, Workflow};
use aurora_store::{Rejection, Store, StoreError, now_millis};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;
use serde_json::Value;

use super::contexts::{apply, fresh_request_id};
use super::workflow_canvas::{items, text};
use super::workflow_fields::{self as fields, Choices};
use super::workflow_ops as ops;
use super::{PageResult, encode_component, html_response, no_store, ok, workflow_editor_view};
use crate::routes::ApiError;

/// The text a new workflow starts from.
const NEW_TEXT: &str = r#"{
  "name": "build",
  "budget": { "max_runs_per_day": 20 },
  "nodes": [
    { "key": "build", "role": "Builder", "agent": "", "rights": ["read", "comment"] }
  ],
  "links": [
    { "key": "start", "on": "issue.created", "action": { "kind": "start_node" }, "to": "build" }
  ]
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
    /// An update the project was offered and has not applied.
    pub offer: Option<Imported>,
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
    })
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
    Ok(workflows::check_draft(c, principal, key, draft)?.problems)
}

#[derive(Deserialize)]
pub(super) struct PageQuery {
    done: Option<String>,
}

fn load_list(
    c: &Conn,
    principal: &Principal,
    key: &str,
    done: Option<&str>,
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
    Ok(ListData {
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
        .read(move |c| load_list(c, &principal, &key, query.done.as_deref()))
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
    let (old, new) = (items(before, "nodes"), items(after, "nodes"));
    let mut followed = false;
    if old.len() != new.len() {
        return followed;
    }
    let has = |list: &[Value], key: &str| list.iter().any(|node| text(node, "key") == key);
    for (was, is) in old.iter().zip(new) {
        let (was, is) = (text(was, "key"), text(is, "key"));
        if was != is
            && !has(new, was)
            && !has(old, is)
            && let Some(at) = layout.remove(was)
        {
            layout.insert(is.to_string(), at);
            followed = true;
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
    let mut form = form;
    if let Ok(base) = serde_json::from_str::<Value>(form.get("base").map_or("", String::as_str)) {
        fields::gather_picks(&base, &mut form);
    }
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
    let from_fields = fields::apply(&base, &form, &data.choices);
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
            data.shell.error = Some(message);
            let status = axum::http::StatusCode::UNPROCESSABLE_ENTITY;
            return Ok(html_response(status, workflow_editor_view::editor(&data)));
        }
    };
    let changed = ops::run(&mut draft, sent("op"), &form, &data.choices.agents);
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
    let (by, at, checked) = (principal, key.clone(), draft.clone());
    data.problems = store.read(move |c| check(c, &by, &at, &checked)).await?;
    data.unsaved = data.saved.as_ref().is_none_or(|w| {
        serde_json::to_value(&w.definition).ok().as_ref() != Some(&data.base)
            || (data.moved && w.layout != data.layout)
    });
    if !saving || !data.problems.is_empty() {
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
            data.shell.error = Some(err.message().to_string());
            Ok(html_response(
                err.status(),
                workflow_editor_view::editor(&data),
            ))
        }
    }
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
                .read(move |c| load_list(c, &principal, &key, None))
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
}

#[derive(Deserialize)]
pub(super) struct ImportQuery {
    /// Set: a file is to be pasted, so the box starts empty.
    file: Option<String>,
}

pub(super) async fn import_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Query(query): Query<ImportQuery>,
) -> PageResult {
    let template = if query.file.is_some() {
        String::new()
    } else {
        STARTER_NAME.into()
    };
    let data = store
        .read(move |c| {
            workflows::list_workflows(c, &principal, &key)?;
            Ok(ImportData {
                shell: shell(c, &principal, &key, None)?,
                form: ImportForm {
                    template,
                    ..ImportForm::default()
                },
                offer: None,
            })
        })
        .await?;
    Ok(no_store(ok(workflow_editor_view::import(&data))))
}

fn invalid(message: String) -> ApiError {
    ApiError::from(StoreError::from(Rejection::Invalid(message)))
}

fn request(form: &ImportForm) -> Result<Import, String> {
    let text = form.template.trim();
    let template = if workflow_templates::shipped(text).is_some() {
        Value::from(text)
    } else {
        serde_json::from_str(text).map_err(|err| format!("The file is not a template: {err}"))?
    };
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
    Ok(Import {
        template,
        roles,
        name: Some(form.name.trim().to_string()).filter(|n| !n.is_empty()),
        plan_document: number(&form.plan_document, "The plan document")?,
        update: number(&form.update, "The version to update")?,
    })
}

pub(super) async fn import(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Form(form): Form<ImportForm>,
) -> Result<Response, ApiError> {
    let done = std::sync::Arc::new(std::sync::Mutex::new(None));
    let result = match request(&form) {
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
        .read(move |c| {
            Ok(ImportData {
                shell: shell(c, &principal, &at, None)?,
                form: ImportForm::default(),
                offer: None,
            })
        })
        .await?;
    data.form = form;
    match (result, imported) {
        (Err(err), _) => {
            data.shell.error = Some(err.message().to_string());
            Ok(html_response(
                err.status(),
                workflow_editor_view::import(&data),
            ))
        }
        (Ok(()), Some(imported)) => match &imported.update {
            Some(update) if !update.applied => {
                data.offer = Some(imported);
                Ok(no_store(ok(workflow_editor_view::import(&data))))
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
