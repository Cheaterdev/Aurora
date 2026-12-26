//! The "Contexts" pages of an agent: list, create, edit instructions, rename,
//! reset, archive, delete, approve what an agent wrote, and the rules that
//! choose a context.
//!
//! These are plain HTML forms. Every change posts to a page route, goes through
//! the same store functions as the REST API (so the same permission checks and
//! events), and answers with a redirect. A reset, archive or delete first shows
//! a confirmation page; the post is refused without the `confirm=yes` that its
//! button sends. A form carries a request id, so sending it twice changes
//! nothing the second time.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

use aurora_store::agents::{self, Agent};
use aurora_store::auth::{self as store_auth, Principal, Role, User};
use aurora_store::contexts::{
    self, Context, ContextPatch, NewContext, Revision, Rule, RuleKind, Rules, Usage,
};
use aurora_store::prompt::{self, ContextLayer};
use aurora_store::request_log::{self, Reply, RequestKey, Run};
use aurora_store::rusqlite::{Connection, Transaction};
use aurora_store::{Rejection, Store, StoreError, now_millis};
use axum::extract::{Path, Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;

use super::{contexts_view, html_response, no_store, ok, view};
use crate::routes::ApiError;

/// Versions of the instructions listed on a context's page.
const HISTORY: usize = 10;

pub struct Row {
    pub context: Context,
    pub usage: Usage,
}

/// Text a person typed that is shown again after a refusal.
#[derive(Default, Clone)]
pub struct Draft {
    pub name: String,
    pub instructions: String,
}

pub struct ListData {
    pub user: User,
    pub agent: Agent,
    pub rows: Vec<Row>,
    pub rules: Rules,
    pub now: i64,
    pub notice: Option<&'static str>,
    pub error: Option<String>,
    pub draft: Draft,
    pub rules_draft: Option<Rules>,
    pub request_id: String,
    pub preview: String,
}

pub struct EditData {
    pub user: User,
    pub agent: Agent,
    pub row: Row,
    pub history: Vec<Revision>,
    pub now: i64,
    pub notice: Option<&'static str>,
    pub error: Option<String>,
    pub draft: Option<Draft>,
    pub request_id: String,
    pub preview: String,
}

/// A confirmation step before something that cannot be undone.
pub struct ConfirmData {
    pub user: User,
    pub agent: Agent,
    pub context: Context,
    pub action: Action,
    pub request_id: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Reset,
    Archive,
    Delete,
}

impl Action {
    fn parse(text: &str) -> Option<Action> {
        match text {
            "reset" => Some(Action::Reset),
            "archive" => Some(Action::Archive),
            "delete" => Some(Action::Delete),
            _ => None,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            Action::Reset => "reset",
            Action::Archive => "archive",
            Action::Delete => "delete",
        }
    }
}

fn notice_text(code: Option<&str>) -> Option<&'static str> {
    Some(match code? {
        "created" => "The context was created.",
        "saved" => "The context was saved.",
        "reset" => "The context was reset: the next run starts fresh.",
        "archived" => "The context was archived.",
        "deleted" => "The context was deleted.",
        "approved" => "The instructions were approved.",
        "rules" => "The rules were saved.",
        _ => return None,
    })
}

/// A request id no other form has: random from the process's hasher state.
pub(super) fn fresh_request_id() -> String {
    let word = || RandomState::new().build_hasher().finish();
    format!("form-{:016x}{:016x}", word(), word())
}

/// The text shown as the preview: the context block of the first message,
/// from the function the runner uses.
pub fn preview_text(name: &str, instructions: &str) -> String {
    let layer = ContextLayer {
        name: name.trim().to_string(),
        resumed: false,
        instructions: (!instructions.trim().is_empty()).then(|| instructions.to_string()),
        standing_sent: None,
    };
    prompt::render_context_layer(&layer)
        .unwrap_or_else(|err| format!("The preview could not be made: {err}"))
}

/// The same text with the line ends a browser form sends turned into `\n`,
/// so an unchanged text is not an edit.
pub(super) fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn people_only(principal: &Principal) -> Result<(), ApiError> {
    if principal.role == Role::Agent {
        return Err(
            StoreError::from(Rejection::Forbidden("these pages are for people".into())).into(),
        );
    }
    Ok(())
}

fn refusal_page(user: Option<&User>, err: ApiError) -> Response {
    html_response(
        err.status(),
        view::message("Refused", err.message(), user, None),
    )
}

// ---- loading ----

fn load_list(
    conn: &Connection,
    principal: &Principal,
    agent_id: i64,
    done: Option<&str>,
) -> Result<ListData, StoreError> {
    let agent = agents::get_agent(conn, principal, agent_id)?;
    let list = contexts::list_contexts(conn, principal, agent_id, true)?;
    let usages = contexts::usage_of_agent(conn, principal, agent_id)?;
    let rows = list
        .into_iter()
        .map(|context| {
            let usage = usages
                .iter()
                .find(|usage| usage.context_id == context.id)
                .cloned()
                .unwrap_or(Usage {
                    context_id: context.id,
                    runs: 0,
                    runs_with_cost: 0,
                    cost_micros: 0,
                    issues: Vec::new(),
                    issue_count: 0,
                });
            Row { context, usage }
        })
        .collect();
    Ok(ListData {
        user: store_auth::get_user(conn, principal.user_id)?,
        agent,
        rows,
        rules: contexts::get_rules(conn, principal, agent_id)?,
        now: now_millis(),
        notice: notice_text(done),
        error: None,
        draft: Draft::default(),
        rules_draft: None,
        request_id: fresh_request_id(),
        preview: preview_text("", ""),
    })
}

fn load_edit(
    conn: &Connection,
    principal: &Principal,
    agent_id: i64,
    id: i64,
    done: Option<&str>,
) -> Result<EditData, StoreError> {
    let agent = agents::get_agent(conn, principal, agent_id)?;
    let context = contexts::get_context(conn, principal, id)?;
    if context.agent_id != agent_id {
        return Err(StoreError::from(Rejection::NotFound("context".into())));
    }
    let usage = contexts::usage_of_agent(conn, principal, agent_id)?
        .into_iter()
        .find(|usage| usage.context_id == id)
        .ok_or_else(|| StoreError::from(Rejection::NotFound("context".into())))?;
    let preview = preview_text(&context.name, &context.instructions);
    Ok(EditData {
        user: store_auth::get_user(conn, principal.user_id)?,
        agent,
        history: contexts::instruction_history(conn, principal, id, HISTORY)?,
        row: Row { context, usage },
        now: now_millis(),
        notice: notice_text(done),
        error: None,
        draft: None,
        request_id: fresh_request_id(),
        preview,
    })
}

// ---- reading pages ----

#[derive(Deserialize)]
pub(super) struct DoneQuery {
    done: Option<String>,
}

pub(super) async fn list_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(agent_id): Path<i64>,
    Query(query): Query<DoneQuery>,
) -> Result<Response, ApiError> {
    people_only(&principal)?;
    let data = store
        .read(move |c| load_list(c, &principal, agent_id, query.done.as_deref()))
        .await?;
    Ok(no_store(ok(contexts_view::list(&data))))
}

pub(super) async fn edit_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((agent_id, id)): Path<(i64, i64)>,
    Query(query): Query<DoneQuery>,
) -> Result<Response, ApiError> {
    people_only(&principal)?;
    let data = store
        .read(move |c| load_edit(c, &principal, agent_id, id, query.done.as_deref()))
        .await?;
    Ok(no_store(ok(contexts_view::edit(&data))))
}

pub(super) async fn confirm_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((agent_id, id, action)): Path<(i64, i64, String)>,
) -> Result<Response, ApiError> {
    people_only(&principal)?;
    let action = Action::parse(&action)
        .ok_or_else(|| ApiError::from(StoreError::from(Rejection::NotFound("page".into()))))?;
    let data = store
        .read(move |c| {
            let edit = load_edit(c, &principal, agent_id, id, None)?;
            Ok(ConfirmData {
                user: edit.user,
                agent: edit.agent,
                context: edit.row.context,
                action,
                request_id: edit.request_id,
            })
        })
        .await?;
    Ok(no_store(ok(contexts_view::confirm(&data))))
}

#[derive(Deserialize)]
pub(super) struct PreviewForm {
    name: Option<String>,
    instructions: Option<String>,
}

/// The live preview next to the instructions box (posted by the page script).
pub(super) async fn preview(
    Extension(principal): Extension<Principal>,
    Form(form): Form<PreviewForm>,
) -> Result<Response, ApiError> {
    people_only(&principal)?;
    let text = preview_text(
        form.name.as_deref().unwrap_or(""),
        &normalize(form.instructions.as_deref().unwrap_or("")),
    );
    Ok((
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        text,
    )
        .into_response())
}

// ---- changing things ----

/// Runs `change` once per request id (when the form has one): the id is
/// recorded in the same transaction as the change.
pub(super) async fn apply(
    store: &Store,
    principal: &Principal,
    request_id: Option<&str>,
    fingerprint: &[&[u8]],
    change: impl FnOnce(&Transaction<'_>) -> Result<(), StoreError> + Send + 'static,
) -> Result<(), ApiError> {
    let key = match request_id.filter(|id| !id.is_empty()) {
        Some(id) => Some(
            RequestKey::new(principal.user_id, id, fingerprint)
                .map_err(|rejection| ApiError::from(StoreError::from(rejection)))?,
        ),
        None => None,
    };
    let now = now_millis();
    let retention = store.request_retention();
    let outcome = store
        .write(move |tx| {
            request_log::run(tx, key.as_ref(), now, retention, || {
                change(tx)?;
                Ok(Reply::new(200, String::new()))
            })
        })
        .await?;
    match outcome {
        Run::Fresh(_) | Run::Replayed(_) => Ok(()),
    }
}

fn back_to_list(agent_id: i64, done: &str) -> Response {
    Redirect::to(&format!("/agents/{agent_id}/contexts?done={done}")).into_response()
}

fn back_to_context(agent_id: i64, id: i64, done: &str) -> Response {
    Redirect::to(&format!("/agents/{agent_id}/contexts/{id}?done={done}")).into_response()
}

/// A change that touches the context `id` of the agent `agent_id` and no
/// other agent's.
fn belongs(tx: &Transaction<'_>, agent_id: i64, id: i64) -> Result<Context, StoreError> {
    let context = contexts::context_config(tx, id)?;
    if context.agent_id == agent_id {
        Ok(context)
    } else {
        Err(Rejection::NotFound("context".into()).into())
    }
}

#[derive(Deserialize)]
pub(super) struct CreateForm {
    name: String,
    instructions: Option<String>,
    request_id: Option<String>,
}

pub(super) async fn create(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(agent_id): Path<i64>,
    Form(form): Form<CreateForm>,
) -> Result<Response, ApiError> {
    people_only(&principal)?;
    let name = form.name.clone();
    let instructions = normalize(form.instructions.as_deref().unwrap_or(""));
    let by = principal;
    let new = NewContext {
        name: name.clone(),
        instructions: Some(instructions.clone()),
    };
    let created = std::sync::Arc::new(std::sync::atomic::AtomicI64::new(0));
    let slot = created.clone();
    let result = apply(
        &store,
        &by,
        form.request_id.as_deref(),
        &[
            b"create",
            agent_id.to_string().as_bytes(),
            name.as_bytes(),
            instructions.as_bytes(),
        ],
        move |tx| {
            let context = contexts::create_context(tx, now_millis(), &by, agent_id, new)?;
            slot.store(context.id, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        },
    )
    .await;
    match result {
        Ok(()) => {
            let id = created.load(std::sync::atomic::Ordering::SeqCst);
            // A repeated form changes nothing and so has no new id to go to.
            if id > 0 {
                Ok(back_to_context(agent_id, id, "created"))
            } else {
                Ok(back_to_list(agent_id, "created"))
            }
        }
        Err(err) => {
            let status = err.status();
            let message = err.message().to_string();
            let draft = Draft {
                name: form.name,
                instructions,
            };
            let mut data = store
                .read(move |c| load_list(c, &principal, agent_id, None))
                .await?;
            data.preview = preview_text(&draft.name, &draft.instructions);
            data.draft = draft;
            data.error = Some(message);
            Ok(html_response(status, contexts_view::list(&data)))
        }
    }
}

#[derive(Deserialize)]
pub(super) struct EditForm {
    name: String,
    instructions: Option<String>,
    /// The version of the instructions the person started from.
    base_version: i64,
    request_id: Option<String>,
}

pub(super) async fn save(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((agent_id, id)): Path<(i64, i64)>,
    Form(form): Form<EditForm>,
) -> Result<Response, ApiError> {
    people_only(&principal)?;
    let instructions = normalize(form.instructions.as_deref().unwrap_or(""));
    let patch = ContextPatch {
        name: Some(form.name.clone()),
        instructions: Some(instructions.clone()),
    };
    let base = form.base_version;
    let by = principal;
    let result = apply(
        &store,
        &by,
        form.request_id.as_deref(),
        &[
            b"save",
            id.to_string().as_bytes(),
            form.name.as_bytes(),
            instructions.as_bytes(),
        ],
        move |tx| {
            let current = belongs(tx, agent_id, id)?;
            if current.instructions_version != base {
                return Err(Rejection::Conflict(format!(
                    "the instructions are at version {} now, not {base}: someone changed them \
                     while you were editing. Read them again and make your change once more",
                    current.instructions_version
                ))
                .into());
            }
            contexts::update_context(tx, now_millis(), &by, id, patch)?;
            Ok(())
        },
    )
    .await;
    match result {
        Ok(()) => Ok(back_to_context(agent_id, id, "saved")),
        Err(err) => {
            let status = err.status();
            let message = err.message().to_string();
            let mut data = store
                .read(move |c| load_edit(c, &principal, agent_id, id, None))
                .await?;
            data.preview = preview_text(&form.name, &instructions);
            data.draft = Some(Draft {
                name: form.name,
                instructions,
            });
            data.error = Some(message);
            Ok(html_response(status, contexts_view::edit(&data)))
        }
    }
}

#[derive(Deserialize)]
pub(super) struct ApproveForm {
    version: i64,
    request_id: Option<String>,
}

pub(super) async fn approve(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((agent_id, id)): Path<(i64, i64)>,
    Form(form): Form<ApproveForm>,
) -> Result<Response, ApiError> {
    people_only(&principal)?;
    let version = form.version;
    let by = principal;
    let result = apply(
        &store,
        &by,
        form.request_id.as_deref(),
        &[
            b"approve",
            id.to_string().as_bytes(),
            version.to_string().as_bytes(),
        ],
        move |tx| {
            belongs(tx, agent_id, id)?;
            contexts::approve_instructions(tx, now_millis(), &by, id, version)?;
            Ok(())
        },
    )
    .await;
    match result {
        Ok(()) => Ok(back_to_context(agent_id, id, "approved")),
        Err(err) => {
            let status = err.status();
            let message = err.message().to_string();
            let mut data = store
                .read(move |c| load_edit(c, &principal, agent_id, id, None))
                .await?;
            data.error = Some(message);
            Ok(html_response(status, contexts_view::edit(&data)))
        }
    }
}

#[derive(Deserialize)]
pub(super) struct ConfirmForm {
    confirm: Option<String>,
    request_id: Option<String>,
}

/// Reset, archive or delete. Refused without `confirm=yes`.
pub(super) async fn confirmed(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((agent_id, id, action)): Path<(i64, i64, String)>,
    Form(form): Form<ConfirmForm>,
) -> Result<Response, ApiError> {
    people_only(&principal)?;
    let action = Action::parse(&action)
        .ok_or_else(|| ApiError::from(StoreError::from(Rejection::NotFound("page".into()))))?;
    if form.confirm.as_deref() != Some("yes") {
        return Ok(refusal_page(
            None,
            StoreError::from(Rejection::Invalid(format!(
                "this needs your confirmation: open the {} page of the context and confirm there",
                action.word()
            )))
            .into(),
        ));
    }
    let by = principal;
    let result = apply(
        &store,
        &by,
        form.request_id.as_deref(),
        &[
            b"confirmed",
            action.word().as_bytes(),
            id.to_string().as_bytes(),
        ],
        move |tx| {
            belongs(tx, agent_id, id)?;
            match action {
                Action::Reset => contexts::reset_context(tx, now_millis(), &by, id).map(|_| ()),
                Action::Archive => contexts::archive_context(tx, now_millis(), &by, id).map(|_| ()),
                Action::Delete => contexts::delete_context(tx, now_millis(), &by, id),
            }
        },
    )
    .await;
    if result.is_ok() && matches!(action, Action::Reset | Action::Delete) {
        crate::contexts::clear_build_folder(&store, id).await;
    }
    match result {
        Ok(()) => Ok(match action {
            Action::Reset => back_to_context(agent_id, id, "reset"),
            Action::Archive => back_to_context(agent_id, id, "archived"),
            Action::Delete => back_to_list(agent_id, "deleted"),
        }),
        Err(err) => {
            let status = err.status();
            let message = err.message().to_string();
            let mut data = store
                .read(move |c| load_edit(c, &principal, agent_id, id, None))
                .await?;
            data.error = Some(message);
            Ok(html_response(status, contexts_view::edit(&data)))
        }
    }
}

/// The rules form: fields `rule_kind_N`, `rule_value_N`, `rule_context_N`,
/// `rule_order_N` and `rule_remove_N` for each row N, and `default_context`.
fn rules_from_form(pairs: &[(String, String)]) -> Result<(Rules, Option<String>), String> {
    let get = |name: &str| {
        pairs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.trim().to_string())
    };
    let mut rows: Vec<(i64, usize, Rule)> = Vec::new();
    for index in 0..contexts::MAX_RULES + 10 {
        let Some(kind) = get(&format!("rule_kind_{index}")) else {
            continue;
        };
        let value = get(&format!("rule_value_{index}")).unwrap_or_default();
        let context = get(&format!("rule_context_{index}")).unwrap_or_default();
        if get(&format!("rule_remove_{index}")).is_some()
            || (value.is_empty() && context.is_empty())
        {
            continue;
        }
        let kind = match kind.as_str() {
            "label" => RuleKind::Label,
            "issue_type" => RuleKind::IssueType,
            _ => return Err("a rule has an unknown kind".to_string()),
        };
        let order = get(&format!("rule_order_{index}"))
            .and_then(|text| text.parse::<i64>().ok())
            .unwrap_or(i64::try_from(index).unwrap_or(0) + 1);
        rows.push((
            order,
            index,
            Rule {
                kind,
                value,
                context,
            },
        ));
    }
    // Equal numbers keep the order the rows were shown in.
    rows.sort_by_key(|(order, index, _)| (*order, *index));
    let default_context = get("default_context").filter(|name| !name.is_empty());
    let request_id = get("request_id");
    Ok((
        Rules {
            rules: rows.into_iter().map(|(_, _, rule)| rule).collect(),
            default_context,
        },
        request_id,
    ))
}

pub(super) async fn save_rules(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(agent_id): Path<i64>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    people_only(&principal)?;
    let parsed = rules_from_form(&pairs);
    let (rules, request_id) = match parsed {
        Ok(found) => found,
        Err(message) => {
            return Ok(refusal_page(
                None,
                StoreError::from(Rejection::Invalid(message)).into(),
            ));
        }
    };
    let canonical = serde_json::to_vec(&serde_json::json!({
        "rules": rules.rules.iter().map(|rule| (rule.kind == RuleKind::Label, &rule.value, &rule.context)).collect::<Vec<_>>(),
        "default": rules.default_context,
    }))
    .unwrap_or_default();
    let by = principal;
    let to_save = rules.clone();
    let result = apply(
        &store,
        &by,
        request_id.as_deref(),
        &[b"rules", agent_id.to_string().as_bytes(), &canonical],
        move |tx| {
            contexts::set_rules(tx, now_millis(), &by, agent_id, to_save)?;
            Ok(())
        },
    )
    .await;
    match result {
        Ok(()) => Ok(back_to_list(agent_id, "rules")),
        Err(err) => {
            let status = err.status();
            let message = err.message().to_string();
            let mut data = store
                .read(move |c| load_list(c, &principal, agent_id, None))
                .await?;
            data.rules_draft = Some(rules);
            data.error = Some(message);
            Ok(html_response(status, contexts_view::list(&data)))
        }
    }
}
