//! The automations page of a project: the rules with their on/off switch and
//! last firing, the firing log, and a JSON text box to create or edit a rule.
//!
//! The forms are plain HTML posts that go through the same store functions as
//! the REST API (so the same permission checks and events) and answer with a
//! redirect. A refused rule comes back as the page again with the reason and
//! the text the person typed. Every form carries a request id, so sending it
//! twice changes nothing the second time.

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::automations::{self, Firing, NewRule, Rule, RulePatch};
use aurora_store::projects::{self, Project};
use aurora_store::{Store, StoreError, now_millis};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;
use serde_json::json;

use super::contexts::{apply, fresh_request_id};
use super::{PageResult, html_response, no_store, ok};
use crate::routes::ApiError;

/// Firings shown on one page of the log.
const LOG_PAGE: i64 = 50;

/// A rule as the JSON box shows it, and the box for a new rule before the
/// person has typed anything.
const NEW_RULE_EXAMPLE: &str = "{\n  \"name\": \"Greet new issues\",\n  \"trigger\": \"issue.created\",\n  \"condition\": {},\n  \"actions\": [\n    { \"kind\": \"comment\", \"text\": \"Thanks {actor}: {issue} is in the queue.\" }\n  ]\n}";

/// Text a person typed that is shown again after a refusal; `rule` is the rule
/// it was meant for, `None` for a new one.
#[derive(Clone)]
pub struct Draft {
    pub rule: Option<i64>,
    pub text: String,
}

pub struct PageData {
    pub user: User,
    pub project: Project,
    pub rules: Vec<Rule>,
    pub firings: Vec<Firing>,
    /// The id to pass as `before` for the next older page of the log.
    pub older: Option<i64>,
    pub now: i64,
    pub notice: Option<&'static str>,
    pub error: Option<String>,
    pub draft: Option<Draft>,
    pub new_text: &'static str,
    pub request_id: String,
}

fn notice_text(code: Option<&str>) -> Option<&'static str> {
    Some(match code? {
        "created" => "The rule was created.",
        "saved" => "The rule was saved.",
        "on" => "The rule is on. It reacts to events from now on.",
        "off" => "The rule is off.",
        _ => return None,
    })
}

/// One page of the firing log, newest first, and the id to pass as `before`
/// for the next older one.
pub(super) fn log_page(
    conn: &aurora_store::rusqlite::Connection,
    key: &str,
    before: Option<i64>,
) -> Result<(Vec<Firing>, Option<i64>), StoreError> {
    let mut firings = automations::list_firings(conn, key, None, before, Some(LOG_PAGE + 1))?;
    let older = if i64::try_from(firings.len()).unwrap_or(0) > LOG_PAGE {
        firings.truncate(usize::try_from(LOG_PAGE).unwrap_or(50));
        firings.last().map(|f| f.id)
    } else {
        None
    };
    Ok((firings, older))
}

fn load(
    store_conn: &aurora_store::rusqlite::Connection,
    principal: &Principal,
    key: &str,
    before: Option<i64>,
    done: Option<&str>,
) -> Result<PageData, StoreError> {
    let project = projects::get_project(store_conn, key)?;
    let rules = automations::list_rules(store_conn, key)?;
    let (firings, older) = log_page(store_conn, key, before)?;
    Ok(PageData {
        user: store_auth::get_user(store_conn, principal.user_id)?,
        project,
        rules,
        firings,
        older,
        now: now_millis(),
        notice: notice_text(done),
        error: None,
        draft: None,
        new_text: NEW_RULE_EXAMPLE,
        request_id: fresh_request_id(),
    })
}

#[derive(Deserialize)]
pub(super) struct PageQuery {
    done: Option<String>,
    before: Option<i64>,
}

pub(super) async fn page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Query(query): Query<PageQuery>,
) -> PageResult {
    let data = store
        .read(move |c| load(c, &principal, &key, query.before, query.done.as_deref()))
        .await?;
    Ok(no_store(ok(super::automations_view::page(&data))))
}

fn back(key: &str, done: &str) -> Response {
    Redirect::to(&format!("/p/{key}/automations?done={done}")).into_response()
}

/// The page again, with the reason and what the person typed.
async fn refused(
    store: &Store,
    principal: Principal,
    key: String,
    err: ApiError,
    draft: Option<Draft>,
) -> Result<Response, ApiError> {
    let status = err.status();
    let message = err.message().to_string();
    let mut data = store
        .read(move |c| load(c, &principal, &key, None, None))
        .await?;
    data.error = Some(message);
    data.draft = draft;
    Ok(html_response(status, super::automations_view::page(&data)))
}

fn invalid_text(what: &str, err: &serde_json::Error) -> ApiError {
    ApiError::from(StoreError::from(aurora_store::Rejection::Invalid(format!(
        "{what} is not a valid rule: {err}"
    ))))
}

#[derive(Deserialize)]
pub(super) struct RuleForm {
    json: String,
    request_id: Option<String>,
}

fn normalize(text: &str) -> String {
    text.replace("\r\n", "\n").replace('\r', "\n")
}

pub(super) async fn create(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Form(form): Form<RuleForm>,
) -> Result<Response, ApiError> {
    let text = normalize(&form.json);
    let draft = Draft {
        rule: None,
        text: text.clone(),
    };
    let new: NewRule = match serde_json::from_str(&text) {
        Ok(new) => new,
        Err(err) => {
            let err = invalid_text("the text", &err);
            return refused(&store, principal, key, err, Some(draft)).await;
        }
    };
    let by = principal;
    let at = key.clone();
    let result = apply(
        &store,
        &by,
        form.request_id.as_deref(),
        &[b"create-rule", key.as_bytes(), text.as_bytes()],
        move |tx| automations::create_rule(tx, now_millis(), &by, &at, new).map(|_| ()),
    )
    .await;
    match result {
        Ok(()) => Ok(back(&key, "created")),
        Err(err) => refused(&store, principal, key, err, Some(draft)).await,
    }
}

pub(super) async fn save(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    Form(form): Form<RuleForm>,
) -> Result<Response, ApiError> {
    let text = normalize(&form.json);
    let draft = Draft {
        rule: Some(id),
        text: text.clone(),
    };
    let patch: RulePatch = match serde_json::from_str(&text) {
        Ok(patch) => patch,
        Err(err) => {
            let err = invalid_text("the text", &err);
            return refused(&store, principal, key, err, Some(draft)).await;
        }
    };
    let by = principal;
    let at = key.clone();
    let result = apply(
        &store,
        &by,
        form.request_id.as_deref(),
        &[
            b"save-rule",
            key.as_bytes(),
            id.to_string().as_bytes(),
            text.as_bytes(),
        ],
        move |tx| automations::update_rule(tx, now_millis(), &by, &at, id, patch).map(|_| ()),
    )
    .await;
    match result {
        Ok(()) => Ok(back(&key, "saved")),
        Err(err) => refused(&store, principal, key, err, Some(draft)).await,
    }
}

#[derive(Deserialize)]
pub(super) struct ToggleForm {
    enabled: String,
    request_id: Option<String>,
}

pub(super) async fn toggle(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    Form(form): Form<ToggleForm>,
) -> Result<Response, ApiError> {
    let enabled = form.enabled == "yes";
    let by = principal;
    let at = key.clone();
    let result = apply(
        &store,
        &by,
        form.request_id.as_deref(),
        &[
            b"toggle-rule",
            key.as_bytes(),
            id.to_string().as_bytes(),
            if enabled { b"on" } else { b"off" },
        ],
        move |tx| automations::set_enabled(tx, now_millis(), &by, &at, id, enabled).map(|_| ()),
    )
    .await;
    match result {
        Ok(()) => Ok(back(&key, if enabled { "on" } else { "off" })),
        Err(err) => refused(&store, principal, key, err, None).await,
    }
}

/// The JSON a rule's edit box starts with.
pub fn rule_text(rule: &Rule) -> String {
    serde_json::to_string_pretty(&json!({
        "name": rule.name,
        "trigger": rule.trigger.event,
        "condition": rule.condition,
        "actions": rule.actions,
    }))
    .unwrap_or_default()
}
