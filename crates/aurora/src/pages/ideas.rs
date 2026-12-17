//! The ideas pages of a project: the list (`/p/{key}/ideas`) and one idea
//! (`/p/{key}/ideas/{number}`) with its text, open questions, the planner's
//! proposal, what changed since the planned version, requirements, links, the
//! question about a dropped idea's open cards and the evaluation after delivery.
//!
//! The forms are plain HTML posts that go through the same store functions as
//! the REST API (so the same permission checks and events) and answer with a
//! redirect. A refused form comes back as the page again with the reason and
//! the text the person typed. Every form carries a request id, so sending it
//! twice changes nothing the second time.

use std::collections::HashMap;

use aurora_store::auth::{self as store_auth, Principal, User};
use aurora_store::idea_discovery::{self, Discovery};
use aurora_store::idea_evaluation::{self, AfterDelivery, NewEvaluation, Outcome, Verdict};
use aurora_store::idea_planning::{self, Proposal};
use aurora_store::idea_replanning::{self, OpenChoice, OpenTasks};
use aurora_store::idea_tracing::Progress;
use aurora_store::ideas::{
    self, Idea, IdeaDetail, IdeaPatch, LinkKind, NewIdea, NewRequirement, Requirement,
    RequirementKind, RequirementPatch, RequirementStatus, Stage, StageMove,
};
use aurora_store::projects::{self, Project, Rejection};
use aurora_store::request_log::{self, Reply, RequestKey, Run};
use aurora_store::rusqlite::{Connection, Transaction};
use aurora_store::{Store, StoreError, idea_delivery, idea_planner, now_millis};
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
    /// The answer to an open question.
    Answer { id: i64, text: String },
    /// The reason for refusing the proposal.
    Refusal { reason: String },
    /// The evaluation note being written.
    Evaluation { note: String },
}

pub struct Row {
    pub idea: Idea,
    pub author: String,
    pub open_questions: usize,
    pub progress: Option<Progress>,
    pub offered_done: bool,
    pub after_delivery: Option<AfterDelivery>,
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
    /// The newest proposal of the planner, accepted or not.
    pub proposal: Option<Proposal>,
    /// The discovery reports of the idea, the newest version first.
    pub discovery: Vec<Discovery>,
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

/// Whether the idea has been broken down into tasks.
pub fn is_planned(detail: &IdeaDetail) -> bool {
    matches!(detail.idea.stage, Stage::InDelivery | Stage::Done)
        || detail.tracing.progress.tasks > 0
}

pub fn progress(detail: &IdeaDetail) -> Option<Progress> {
    is_planned(detail).then_some(detail.tracing.progress)
}

pub fn open_questions(detail: &IdeaDetail) -> impl Iterator<Item = &Requirement> {
    detail
        .requirements
        .iter()
        .filter(|r| r.kind == RequirementKind::Question && r.status == RequirementStatus::Open)
}

/// Who is expected to act next, and what is expected of them.
pub fn next_actor(
    idea: &Idea,
    offered_done: bool,
    after: Option<AfterDelivery>,
) -> (&'static str, &'static str) {
    match idea.stage {
        Stage::InDelivery if offered_done => ("Owner", "confirm that the idea is done"),
        Stage::Done if after == Some(AfterDelivery::AwaitingEvaluation) => {
            ("Approver", "evaluate the outcome against the requirements")
        }
        Stage::Done if after == Some(AfterDelivery::EvaluationProposed) => {
            ("Approver", "confirm the proposed evaluation")
        }
        Stage::Draft => ("Author", "keep shaping the idea"),
        Stage::Proposed => ("Approver", "approve or drop it"),
        Stage::Approved if idea.approved_version != Some(idea.version) => {
            ("Approver", "approve the edited version")
        }
        Stage::Approved | Stage::Planning if idea.planner_attention.is_some() => (
            "Approver",
            "look at the planner's failed run and plan again",
        ),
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
        "answered" => "The question was answered.",
        "accepted" => "The proposal was accepted and its cards were made.",
        "refused" => "The proposal was refused; the idea is back with the planner.",
        "open-tasks" => "The choice for the open cards was recorded.",
        "plan-again" => "The planner was asked to plan the idea again.",
        "evaluated" => "The evaluation was saved.",
        "evaluation-confirmed" => "The evaluation was confirmed.",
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
                offered_done: detail.tracing.offered_done,
                after_delivery: detail.tracing.after_delivery,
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
        proposal: idea_planning::current_proposal(conn, key, number)?,
        discovery: idea_discovery::list(conn, key, number)?,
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

/// The text a question keeps once it is answered: the answer follows it, so
/// the planner reads both.
fn answered_text(question: &str, answer: &str) -> String {
    format!("{}\n\nAnswer: {answer}", question.trim_end())
}

#[derive(Deserialize)]
pub(super) struct AnswerForm {
    #[serde(default)]
    answer: String,
    request_id: Option<String>,
}

/// Answers an open question: the answer is added to its text and it is marked
/// answered, in one change, as a `PATCH` of the requirement would. Without an
/// answer it is only marked answered.
pub(super) async fn answer(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
    Form(form): Form<AnswerForm>,
) -> Result<Response, ApiError> {
    let answer = normalize(&form.answer).trim().to_string();
    let fingerprint = serde_json::json!(["answer", id, answer]);
    let draft = Draft::Answer {
        id,
        text: answer.clone(),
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
            "answered",
            "#open-questions",
            Some(draft),
            move |tx, by, key, number| answer_question(tx, by, key, number, id, &answer),
        )
        .await
}

/// The change behind [`answer`], also used by the inbox. `answer` is already
/// normalized and trimmed.
pub(super) fn answer_question(
    tx: &Transaction<'_>,
    by: &Principal,
    key: &str,
    number: i64,
    id: i64,
    answer: &str,
) -> Result<(), StoreError> {
    let detail = ideas::get_idea(tx, key, number)?;
    let question = detail
        .requirements
        .iter()
        .find(|r| r.id == id && r.kind == RequirementKind::Question)
        .ok_or_else(|| StoreError::from(Rejection::NotFound("question".into())))?;
    if question.status != RequirementStatus::Open {
        return Err(Rejection::Conflict("the question is answered already".into()).into());
    }
    let patch = RequirementPatch {
        text: (!answer.is_empty()).then(|| answered_text(&question.text, answer)),
        status: Some(RequirementStatus::Answered),
        ..RequirementPatch::default()
    };
    ideas::update_requirement(tx, now_millis(), by, key, number, id, patch).map(|_| ())
}

#[derive(Deserialize)]
pub(super) struct AcceptForm {
    proposal_id: i64,
    request_id: Option<String>,
}

pub(super) async fn accept(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(form): Form<AcceptForm>,
) -> Result<Response, ApiError> {
    let proposal = form.proposal_id;
    let change = Change {
        store,
        principal,
        key,
        number,
        request_id: form.request_id,
    };
    change
        .run(
            serde_json::json!(["accept", proposal]),
            "accepted",
            "",
            None,
            move |tx, by, key, number| {
                idea_delivery::accept(tx, now_millis(), by, key, number, proposal).map(|_| ())
            },
        )
        .await
}

#[derive(Deserialize)]
pub(super) struct RefuseForm {
    proposal_id: i64,
    reason: String,
    request_id: Option<String>,
}

pub(super) async fn refuse(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(form): Form<RefuseForm>,
) -> Result<Response, ApiError> {
    let proposal = form.proposal_id;
    let reason = normalize(&form.reason);
    let fingerprint = serde_json::json!(["refuse", proposal, reason]);
    let draft = Draft::Refusal {
        reason: reason.clone(),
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
            "refused",
            "",
            Some(draft),
            move |tx, by, key, number| {
                let now = now_millis();
                idea_planning::refuse(tx, now, by, key, number, proposal, &reason).map(|_| ())
            },
        )
        .await
}

#[derive(Deserialize)]
pub(super) struct PlanAgainForm {
    request_id: Option<String>,
}

pub(super) async fn plan_again(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(form): Form<PlanAgainForm>,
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
            serde_json::json!(["plan-again"]),
            "plan-again",
            "",
            None,
            move |tx, by, key, number| {
                idea_planner::plan_again(tx, now_millis(), by, key, number).map(|_| ())
            },
        )
        .await
}

/// The ticked cards come as one `tasks` field each, so the form is read as
/// pairs.
pub(super) async fn open_tasks(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    let field = |name: &str| {
        pairs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    let choice = match field("choice") {
        Some("keep") => Some(OpenChoice::Keep),
        Some("park") => Some(OpenChoice::Park),
        Some("remove") => Some(OpenChoice::Remove),
        _ => None,
    };
    let tasks: Vec<i64> = pairs
        .iter()
        .filter(|(k, _)| k == "tasks")
        .filter_map(|(_, v)| v.parse().ok())
        .collect();
    let request_id = field("request_id").map(str::to_string);
    let fingerprint = serde_json::json!(["open-tasks", field("choice"), tasks]);
    let change = Change {
        store,
        principal,
        key,
        number,
        request_id,
    };
    change
        .run(
            fingerprint,
            "open-tasks",
            "",
            None,
            move |tx, by, key, number| {
                let choice = choice.ok_or_else(|| {
                    StoreError::from(Rejection::Invalid("choose keep, park or remove".into()))
                })?;
                if tasks.is_empty() {
                    return Err(Rejection::Invalid("tick at least one card".into()).into());
                }
                let wanted = OpenTasks {
                    choice,
                    tasks: Some(tasks),
                };
                idea_replanning::decide_open_tasks(tx, now_millis(), by, key, number, wanted)
                    .map(|_| ())
            },
        )
        .await
}

/// The verdicts come as `verdict-{requirement}` and `remark-{requirement}`
/// fields, one pair per requirement, so the form is read as pairs. A
/// requirement left at "not judged" gets no verdict.
pub(super) async fn evaluate(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(pairs): Form<Vec<(String, String)>>,
) -> Result<Response, ApiError> {
    let field = |name: &str| {
        pairs
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    };
    let note = normalize(field("note").unwrap_or_default());
    let outcomes: Vec<Outcome> = pairs
        .iter()
        .filter_map(|(k, v)| {
            let requirement_id = k.strip_prefix("verdict-")?.parse().ok()?;
            let verdict = Verdict::parse(v)?;
            let remark = normalize(field(&format!("remark-{requirement_id}")).unwrap_or_default());
            Some(Outcome {
                requirement_id,
                verdict,
                remark: remark.trim().to_string(),
            })
        })
        .collect();
    let request_id = field("request_id").map(str::to_string);
    let verdicts: Vec<_> = outcomes
        .iter()
        .map(|o| (o.requirement_id, o.verdict.as_str(), o.remark.clone()))
        .collect();
    let fingerprint = serde_json::json!(["evaluate", note, verdicts]);
    let draft = Draft::Evaluation { note: note.clone() };
    let change = Change {
        store,
        principal,
        key,
        number,
        request_id,
    };
    change
        .run(
            fingerprint,
            "evaluated",
            "#evaluation",
            Some(draft),
            move |tx, by, key, number| {
                let new = NewEvaluation { note, outcomes };
                idea_evaluation::write(tx, now_millis(), by, None, key, number, new).map(|_| ())
            },
        )
        .await
}

#[derive(Deserialize)]
pub(super) struct ConfirmEvaluationForm {
    evaluation_id: i64,
    request_id: Option<String>,
}

pub(super) async fn confirm_evaluation(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    Form(form): Form<ConfirmEvaluationForm>,
) -> Result<Response, ApiError> {
    let id = form.evaluation_id;
    let change = Change {
        store,
        principal,
        key,
        number,
        request_id: form.request_id,
    };
    change
        .run(
            serde_json::json!(["confirm-evaluation", id]),
            "evaluation-confirmed",
            "#evaluation",
            None,
            move |tx, by, key, number| {
                idea_evaluation::confirm(tx, now_millis(), by, key, number, id).map(|_| ())
            },
        )
        .await
}
