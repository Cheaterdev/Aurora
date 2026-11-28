//! The ideas pages of a project: the list (`/p/{key}/ideas`) and one idea
//! (`/p/{key}/ideas/{number}`) with its text, requirements, open questions and
//! links.
//!
//! The forms are plain HTML posts that go through the same store functions as
//! the REST API (so the same permission checks and events) and answer with a
//! redirect. A refused form comes back as the page again with the reason and
//! the text the person typed. Every form carries a request id, so sending it
//! twice changes nothing the second time.

use std::collections::HashMap;

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::ideas::{
    self, Idea, IdeaDetail, IdeaPatch, LinkKind, NewIdea, NewRequirement, Requirement,
    RequirementKind, RequirementPatch, RequirementStatus, Stage, StageMove,
};
use aurora_store::projects::{self, Project};
use aurora_store::request_log::{self, Reply, RequestKey, Run};
use aurora_store::rusqlite::{Connection, Transaction};
use aurora_store::{Store, StoreError, now_millis};
use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::{Extension, Form};
use serde::Deserialize;

use super::contexts::{apply, normalize};
use super::{PageResult, html_response, no_store, ok};
use crate::routes::ApiError;

/// Text a person typed that is shown again after a refusal, in the form it was
/// meant for.
pub enum Draft {
    /// The new idea form of the list, or the edit form of an idea.
    Idea { title: String, body: String },
    /// `id` is `None` for the form that adds a requirement.
    Requirement {
        id: Option<i64>,
        text: String,
        kind: RequirementKind,
        status: RequirementStatus,
    },
}

pub struct Row {
    pub idea: Idea,
    pub author: String,
    pub open_questions: usize,
    pub progress: Option<Progress>,
}

pub struct ListData {
    pub user: User,
    pub project: Project,
    pub rows: Vec<Row>,
    pub error: Option<String>,
    pub draft: Option<Draft>,
}

pub struct IdeaData {
    pub user: User,
    pub project: Project,
    pub idea: IdeaDetail,
    /// Every idea of the project, for the titles of links and the link form.
    pub all: Vec<Idea>,
    /// User names by id.
    pub names: HashMap<i64, String>,
    pub may_edit: bool,
    /// Whether the person may approve, drop and confirm done.
    pub may_approve: bool,
    pub notice: Option<&'static str>,
    pub error: Option<String>,
    pub draft: Option<Draft>,
}

/// Requirements covered out of those that ask for work (questions do not).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    pub covered: usize,
    pub total: usize,
}

/// Whether the idea has been broken down into tasks.
pub fn is_planned(stage: Stage) -> bool {
    matches!(stage, Stage::InDelivery | Stage::Done)
}

pub fn progress(detail: &IdeaDetail) -> Option<Progress> {
    if !is_planned(detail.idea.stage) {
        return None;
    }
    let work = || {
        detail
            .requirements
            .iter()
            .filter(|r| r.kind != RequirementKind::Question)
    };
    Some(Progress {
        covered: work()
            .filter(|r| r.status == RequirementStatus::Covered)
            .count(),
        total: work().count(),
    })
}

pub fn open_questions(detail: &IdeaDetail) -> impl Iterator<Item = &Requirement> {
    detail
        .requirements
        .iter()
        .filter(|r| r.kind == RequirementKind::Question && r.status == RequirementStatus::Open)
}

/// Who is expected to act next, and what is expected of them.
pub fn next_actor(idea: &Idea) -> (&'static str, &'static str) {
    match idea.stage {
        Stage::Draft => ("Author", "keep shaping the idea"),
        Stage::Proposed => ("Approver", "approve or drop it"),
        Stage::Approved if idea.approved_version != Some(idea.version) => {
            ("Approver", "approve the edited version")
        }
        Stage::Approved => ("Planner", "plan the approved version"),
        Stage::Planning => ("Planner", "finish the plan"),
        Stage::NeedsAnswers => ("Owner", "answer the open questions"),
        Stage::BreakdownProposed => ("Owner", "decide on the proposed breakdown"),
        Stage::InDelivery => ("Delivery", "finish the tasks"),
        Stage::Done | Stage::Dropped => ("Nobody", "the idea is closed"),
    }
}

fn notice_text(code: Option<&str>) -> Option<&'static str> {
    Some(match code? {
        "created" => "The idea was created.",
        "saved" => "The idea was saved.",
        "added" => "The requirement was added.",
        "requirement" => "The requirement was saved.",
        "moved" => "The requirement was moved.",
        "removed" => "The requirement was removed.",
        "linked" => "The ideas were linked.",
        "unlinked" => "The link was removed.",
        "approved" => "The idea was approved.",
        "dropped" => "The idea was dropped.",
        "confirmed" => "The idea was confirmed done.",
        _ => return None,
    })
}

// ---- loading ----

fn names(conn: &Connection) -> Result<HashMap<i64, String>, StoreError> {
    Ok(store_auth::list_users(conn)?
        .into_iter()
        .map(|user| (user.id, user.name))
        .collect())
}

fn load_list(conn: &Connection, principal: &Principal, key: &str) -> Result<ListData, StoreError> {
    let project = projects::get_project(conn, key)?;
    let names = names(conn)?;
    let rows = ideas::list_ideas(conn, key)?
        .into_iter()
        .map(|idea| {
            let detail = ideas::get_idea(conn, key, idea.number)?;
            Ok(Row {
                author: names.get(&idea.author_id).cloned().unwrap_or_default(),
                open_questions: open_questions(&detail).count(),
                progress: progress(&detail),
                idea,
            })
        })
        .collect::<Result<Vec<_>, StoreError>>()?;
    Ok(ListData {
        user: store_auth::get_user(conn, principal.user_id)?,
        project,
        rows,
        error: None,
        draft: None,
    })
}

fn load_idea(
    conn: &Connection,
    principal: &Principal,
    key: &str,
    number: i64,
    done: Option<&str>,
) -> Result<IdeaData, StoreError> {
    let idea = ideas::get_idea(conn, key, number)?;
    Ok(IdeaData {
        user: store_auth::get_user(conn, principal.user_id)?,
        project: projects::get_project(conn, key)?,
        may_edit: ideas::may_edit(principal, &idea.idea),
        may_approve: ideas::may_approve(conn, principal, idea.idea.project_id)?,
        all: ideas::list_ideas(conn, key)?,
        names: names(conn)?,
        idea,
        notice: notice_text(done),
        error: None,
        draft: None,
    })
}

pub(super) async fn list_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
) -> PageResult {
    let data = store.read(move |c| load_list(c, &principal, &key)).await?;
    Ok(no_store(ok(super::ideas_view::list_page(&data))))
}

#[derive(Deserialize)]
pub(super) struct PageQuery {
    done: Option<String>,
}

pub(super) async fn idea_page(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Query(query): Query<PageQuery>,
) -> PageResult {
    let data = store
        .read(move |c| load_idea(c, &principal, &key, number, query.done.as_deref()))
        .await?;
    Ok(no_store(ok(super::ideas_view::idea_page(&data))))
}

// ---- forms ----

#[derive(Deserialize)]
pub(super) struct NewForm {
    title: String,
    body: String,
    request_id: Option<String>,
}

pub(super) async fn create(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path(key): Path<String>,
    Form(form): Form<NewForm>,
) -> Result<Response, ApiError> {
    let body = normalize(&form.body);
    let fingerprint = serde_json::json!(["create-idea", key, form.title, body]).to_string();
    let request = match form.request_id.as_deref().filter(|id| !id.is_empty()) {
        Some(id) => Some(
            RequestKey::new(principal.user_id, id, &[fingerprint.as_bytes()])
                .map_err(|rejection| ApiError::from(StoreError::from(rejection)))?,
        ),
        None => None,
    };
    let new = NewIdea {
        title: form.title.clone(),
        body: Some(body.clone()),
    };
    let by = principal;
    let at = key.clone();
    let now = now_millis();
    let retention = store.request_retention();
    let result = store
        .write(move |tx| {
            request_log::run(tx, request.as_ref(), now, retention, || {
                let made = ideas::create_idea(tx, now, &by, &at, new)?;
                Ok(Reply::new(200, made.idea.number.to_string()))
            })
        })
        .await;
    // A repeat leads to the idea the first answer made.
    let made = result.map(|run| match run {
        Run::Fresh(reply) => reply.body,
        Run::Replayed(reply) => reply.body.unwrap_or_default(),
    });
    match made {
        Ok(number) => {
            Ok(Redirect::to(&format!("/p/{key}/ideas/{number}?done=created")).into_response())
        }
        Err(err) => {
            let err = ApiError::from(err);
            let mut data = store.read(move |c| load_list(c, &principal, &key)).await?;
            data.error = Some(err.message().to_string());
            data.draft = Some(Draft::Idea {
                title: form.title,
                body,
            });
            Ok(html_response(
                err.status(),
                super::ideas_view::list_page(&data),
            ))
        }
    }
}

/// One change of one idea: applied once per request id, then back to the page,
/// at `anchor`; a refusal shows the page with the reason and the draft.
struct Change {
    store: Store,
    principal: Principal,
    key: String,
    number: i64,
    request_id: Option<String>,
}

impl Change {
    async fn run(
        self,
        fingerprint: serde_json::Value,
        done: &str,
        anchor: &str,
        draft: Option<Draft>,
        change: impl FnOnce(&Transaction<'_>, &Principal, &str, i64) -> Result<(), StoreError>
        + Send
        + 'static,
    ) -> Result<Response, ApiError> {
        let Change {
            store,
            principal,
            key,
            number,
            request_id,
        } = self;
        let fingerprint = serde_json::json!([key, number, fingerprint]).to_string();
        let by = principal;
        let at = key.clone();
        let result = apply(
            &store,
            &principal,
            request_id.as_deref(),
            &[b"idea", fingerprint.as_bytes()],
            move |tx| change(tx, &by, &at, number),
        )
        .await;
        match result {
            Ok(()) => Ok(
                Redirect::to(&format!("/p/{key}/ideas/{number}?done={done}{anchor}"))
                    .into_response(),
            ),
            Err(err) => {
                let mut data = store
                    .read(move |c| load_idea(c, &principal, &key, number, None))
                    .await?;
                data.error = Some(err.message().to_string());
                data.draft = draft;
                Ok(html_response(
                    err.status(),
                    super::ideas_view::idea_page(&data),
                ))
            }
        }
    }
}

#[derive(Deserialize)]
pub(super) struct SaveForm {
    title: String,
    body: String,
    request_id: Option<String>,
}

pub(super) async fn save(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(form): Form<SaveForm>,
) -> Result<Response, ApiError> {
    let body = normalize(&form.body);
    let fingerprint = serde_json::json!(["save", form.title, body]);
    let draft = Draft::Idea {
        title: form.title.clone(),
        body: body.clone(),
    };
    let patch = IdeaPatch {
        title: Some(form.title),
        body: Some(body),
    };
    let change = Change {
        store,
        principal,
        key,
        number,
        request_id: form.request_id,
    };
    change
        .run(
            fingerprint,
            "saved",
            "",
            Some(draft),
            move |tx, by, key, number| {
                ideas::update_idea(tx, now_millis(), by, key, number, patch).map(|_| ())
            },
        )
        .await
}

#[derive(Deserialize)]
pub(super) struct AddForm {
    text: String,
    kind: RequirementKind,
    request_id: Option<String>,
}

pub(super) async fn add_requirement(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(form): Form<AddForm>,
) -> Result<Response, ApiError> {
    let text = normalize(&form.text);
    let fingerprint = serde_json::json!(["add", text, form.kind]);
    let draft = Draft::Requirement {
        id: None,
        text: text.clone(),
        kind: form.kind,
        status: RequirementStatus::Open,
    };
    let new = NewRequirement {
        text,
        kind: form.kind,
        status: None,
    };
    let change = Change {
        store,
        principal,
        key,
        number,
        request_id: form.request_id,
    };
    change
        .run(
            fingerprint,
            "added",
            "#add-requirement",
            Some(draft),
            move |tx, by, key, number| {
                ideas::add_requirement(tx, now_millis(), by, key, number, new).map(|_| ())
            },
        )
        .await
}

#[derive(Deserialize)]
pub(super) struct RequirementForm {
    text: String,
    kind: RequirementKind,
    status: RequirementStatus,
    request_id: Option<String>,
}

pub(super) async fn save_requirement(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
    Form(form): Form<RequirementForm>,
) -> Result<Response, ApiError> {
    let text = normalize(&form.text);
    let fingerprint = serde_json::json!(["edit", id, text, form.kind, form.status]);
    let draft = Draft::Requirement {
        id: Some(id),
        text: text.clone(),
        kind: form.kind,
        status: form.status,
    };
    let patch = RequirementPatch {
        text: Some(text),
        kind: Some(form.kind),
        status: Some(form.status),
    };
    let change = Change {
        store,
        principal,
        key,
        number,
        request_id: form.request_id,
    };
    change
        .run(
            fingerprint,
            "requirement",
            &format!("#req-{id}"),
            Some(draft),
            move |tx, by, key, number| {
                ideas::update_requirement(tx, now_millis(), by, key, number, id, patch).map(|_| ())
            },
        )
        .await
}

#[derive(Deserialize)]
pub(super) struct StatusForm {
    status: RequirementStatus,
    request_id: Option<String>,
}

/// The one-button change: mark answered, or open again.
pub(super) async fn set_status(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
    Form(form): Form<StatusForm>,
) -> Result<Response, ApiError> {
    let fingerprint = serde_json::json!(["status", id, form.status]);
    let patch = RequirementPatch {
        status: Some(form.status),
        ..RequirementPatch::default()
    };
    let change = Change {
        store,
        principal,
        key,
        number,
        request_id: form.request_id,
    };
    change
        .run(
            fingerprint,
            "requirement",
            &format!("#req-{id}"),
            None,
            move |tx, by, key, number| {
                ideas::update_requirement(tx, now_millis(), by, key, number, id, patch).map(|_| ())
            },
        )
        .await
}

#[derive(Clone, Copy, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Direction {
    Up,
    Down,
}

#[derive(Deserialize)]
pub(super) struct MoveForm {
    direction: Direction,
    request_id: Option<String>,
}

pub(super) async fn move_requirement(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
    Form(form): Form<MoveForm>,
) -> Result<Response, ApiError> {
    let direction = form.direction;
    let fingerprint = serde_json::json!(["move", id, direction]);
    let change = Change {
        store,
        principal,
        key,
        number,
        request_id: form.request_id,
    };
    change
        .run(
            fingerprint,
            "moved",
            &format!("#req-{id}"),
            None,
            move |tx, by, key, number| {
                let up = matches!(direction, Direction::Up);
                ideas::move_requirement(tx, now_millis(), by, key, number, id, up)
            },
        )
        .await
}

#[derive(Deserialize)]
pub(super) struct PlainForm {
    request_id: Option<String>,
}

pub(super) async fn remove_requirement(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
    Form(form): Form<PlainForm>,
) -> Result<Response, ApiError> {
    let change = Change {
        store,
        principal,
        key,
        number,
        request_id: form.request_id,
    };
    change
        .run(
            serde_json::json!(["remove", id]),
            "removed",
            "",
            None,
            move |tx, by, key, number| {
                ideas::remove_requirement(tx, now_millis(), by, key, number, id)
            },
        )
        .await
}

#[derive(Clone, Copy, Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Decision {
    Approved,
    Dropped,
    Done,
}

#[derive(Deserialize)]
pub(super) struct DecisionForm {
    stage: Decision,
    /// The version the person was shown.
    version: i64,
    request_id: Option<String>,
}

pub(super) async fn decide(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(form): Form<DecisionForm>,
) -> Result<Response, ApiError> {
    let (stage, done) = match form.stage {
        Decision::Approved => (Stage::Approved, "approved"),
        Decision::Dropped => (Stage::Dropped, "dropped"),
        Decision::Done => (Stage::Done, "confirmed"),
    };
    let wanted = StageMove {
        stage,
        version: Some(form.version),
    };
    let fingerprint = serde_json::json!(["decide", form.stage, form.version]);
    let change = Change {
        store,
        principal,
        key,
        number,
        request_id: form.request_id,
    };
    change
        .run(fingerprint, done, "", None, move |tx, by, key, number| {
            ideas::move_stage(tx, now_millis(), by, key, number, wanted).map(|_| ())
        })
        .await
}

#[derive(Deserialize)]
pub(super) struct LinkForm {
    kind: LinkKind,
    to: i64,
    request_id: Option<String>,
}

pub(super) async fn add_link(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(form): Form<LinkForm>,
) -> Result<Response, ApiError> {
    let (kind, to) = (form.kind, form.to);
    let change = Change {
        store,
        principal,
        key,
        number,
        request_id: form.request_id,
    };
    change
        .run(
            serde_json::json!(["link", kind, to]),
            "linked",
            "#links",
            None,
            move |tx, by, key, number| {
                ideas::add_link(tx, now_millis(), by, key, number, kind, to).map(|_| ())
            },
        )
        .await
}

pub(super) async fn remove_link(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
    Form(form): Form<PlainForm>,
) -> Result<Response, ApiError> {
    let change = Change {
        store,
        principal,
        key,
        number,
        request_id: form.request_id,
    };
    change
        .run(
            serde_json::json!(["unlink", id]),
            "unlinked",
            "#links",
            None,
            move |tx, by, key, number| ideas::remove_link(tx, now_millis(), by, key, number, id),
        )
        .await
}
