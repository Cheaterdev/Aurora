//! The REST routes of ideas. Who may do what is decided by the store
//! (`aurora_store::ideas`); the project allow-list of an agent is checked by
//! the authentication layer.

use aurora_store::auth::Principal;
use aurora_store::idea_delivery::{self, IdeaCard};
use aurora_store::idea_discovery::{self, Report};
use aurora_store::idea_evaluation::{self, NewEvaluation};
use aurora_store::idea_planner;
use aurora_store::idea_planning::{
    self, Breakdown, CardChange, CardRemoval, Coverage, Proposal, Size, Task,
};
use aurora_store::idea_replanning::{self, OpenTasks};
use aurora_store::ideas::{
    self, IdeaPatch, LinkKind, NewIdea, NewRequirement, RequirementPatch, StageMove,
};
use aurora_store::rusqlite::Connection;
use aurora_store::{Store, StoreError, now_millis, workflow_limits};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::{Deserialize, Serialize};

use crate::idem;
use crate::routes::{ApiJson, ApiResult};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct LinkBody {
    kind: LinkKind,
    to: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DocumentBody {
    document_id: i64,
}

pub(crate) async fn list(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let list = store.read(move |c| ideas::list_ideas(c, &key)).await?;
    Ok(Json(list).into_response())
}

pub(crate) async fn create(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<NewIdea>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        ideas::create_idea(tx, now_millis(), &actor, &key, body)
    })
    .await
}

pub(crate) async fn read(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let idea = store
        .read(move |c| ideas::get_idea(c, &key, number))
        .await?;
    Ok(Json(idea).into_response())
}

pub(crate) async fn update(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<IdeaPatch>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        ideas::update_idea(tx, now_millis(), &actor, &key, number, body)
    })
    .await
}

pub(crate) async fn move_stage(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<StageMove>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        ideas::move_stage(tx, now_millis(), &actor, &key, number, body)
    })
    .await
}

pub(crate) async fn add_requirement(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<NewRequirement>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        ideas::add_requirement(tx, now_millis(), &actor, &key, number, body)
    })
    .await
}

pub(crate) async fn update_requirement(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
    ApiJson(body): ApiJson<RequirementPatch>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        ideas::update_requirement(tx, now_millis(), &actor, &key, number, id, body)
    })
    .await
}

pub(crate) async fn remove_requirement(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        ideas::remove_requirement(tx, now_millis(), &actor, &key, number, id)
    })
    .await
}

pub(crate) async fn open_tasks(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<OpenTasks>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        idea_replanning::decide_open_tasks(tx, now_millis(), &actor, &key, number, body)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QuestionsBody {
    /// The version of the idea the questions are about.
    pub(crate) version: i64,
    pub(crate) questions: Vec<String>,
}

/// A breakdown with the version of the idea it was made from.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ProposeBody {
    version: i64,
    #[serde(default)]
    tasks: Vec<Task>,
    #[serde(default)]
    coverage: Vec<Coverage>,
    #[serde(default)]
    changes: Vec<CardChange>,
    #[serde(default)]
    removals: Vec<CardRemoval>,
}

impl ProposeBody {
    pub(crate) fn split(self) -> (i64, Breakdown) {
        let breakdown = Breakdown {
            tasks: self.tasks,
            coverage: self.coverage,
            changes: self.changes,
            removals: self.removals,
        };
        (self.version, breakdown)
    }
}

pub(crate) async fn ask(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<QuestionsBody>,
) -> ApiResult<Response> {
    let run = workflow_limits::calling_run();
    idem::json(&store, StatusCode::CREATED, move |tx| {
        let (version, questions) = (body.version, &body.questions);
        let now = now_millis();
        idea_planner::ask(tx, now, &actor, run, &key, number, version, questions)
    })
    .await
}

pub(crate) async fn propose(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<ProposeBody>,
) -> ApiResult<Response> {
    let run = workflow_limits::calling_run();
    idem::json(&store, StatusCode::CREATED, move |tx| {
        let (version, breakdown) = body.split();
        let now = now_millis();
        idea_planner::propose(tx, now, &actor, run, &key, number, version, breakdown)
    })
    .await
}

/// A discovery report with the version of the idea it is about.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DiscoveryBody {
    version: i64,
    existing: String,
    feasibility: String,
    #[serde(default)]
    dependencies: Vec<String>,
    #[serde(default)]
    alternatives: Vec<String>,
    #[serde(default)]
    risks: Vec<String>,
    #[serde(default)]
    open_questions: Vec<String>,
    size: Size,
}

impl DiscoveryBody {
    pub(crate) fn split(self) -> (i64, Report) {
        let report = Report {
            existing: self.existing,
            feasibility: self.feasibility,
            dependencies: self.dependencies,
            alternatives: self.alternatives,
            risks: self.risks,
            open_questions: self.open_questions,
            size: self.size,
        };
        (self.version, report)
    }
}

pub(crate) async fn discovery(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let list = store
        .read(move |c| idea_discovery::list(c, &key, number))
        .await?;
    Ok(Json(list).into_response())
}

pub(crate) async fn record_discovery(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<DiscoveryBody>,
) -> ApiResult<Response> {
    let run = workflow_limits::calling_run();
    idem::json(&store, StatusCode::CREATED, move |tx| {
        let (version, report) = body.split();
        let now = now_millis();
        idea_discovery::record(tx, now, &actor, run, &key, number, version, report)
    })
    .await
}

pub(crate) async fn evaluations(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let list = store
        .read(move |c| idea_evaluation::list(c, &key, number))
        .await?;
    Ok(Json(list).into_response())
}

pub(crate) async fn evaluate(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<NewEvaluation>,
) -> ApiResult<Response> {
    let run = workflow_limits::calling_run();
    idem::json(&store, StatusCode::CREATED, move |tx| {
        idea_evaluation::write(tx, now_millis(), &actor, run, &key, number, body)
    })
    .await
}

pub(crate) async fn confirm_evaluation(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        idea_evaluation::confirm(tx, now_millis(), &actor, &key, number, id)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AcceptBody {
    proposal_id: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RefuseBody {
    proposal_id: i64,
    reason: String,
}

#[derive(Serialize)]
pub(crate) struct Planned {
    proposal: Option<Proposal>,
    auto_accept: bool,
    cards: Vec<IdeaCard>,
}

/// What planning has made of an idea so far.
pub(crate) fn planned(c: &Connection, key: &str, number: i64) -> Result<Planned, StoreError> {
    Ok(Planned {
        proposal: idea_planning::current_proposal(c, key, number)?,
        auto_accept: idea_planning::auto_accept(c, key, number)?,
        cards: idea_delivery::cards(c, key, number)?,
    })
}

pub(crate) async fn proposal(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let planned = store.read(move |c| planned(c, &key, number)).await?;
    Ok(Json(planned).into_response())
}

pub(crate) async fn accept(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<AcceptBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        idea_delivery::accept(tx, now_millis(), &actor, &key, number, body.proposal_id)
    })
    .await
}

pub(crate) async fn refuse(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<RefuseBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let (id, reason) = (body.proposal_id, &body.reason);
        idea_planning::refuse(tx, now_millis(), &actor, &key, number, id, reason)
    })
    .await
}

pub(crate) async fn plan_again(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        idea_planner::plan_again(tx, now_millis(), &actor, &key, number)
    })
    .await
}

// ---- planning addressed by initiative ----
//
// The same calls as above, for the initiative that an idea is.

/// What planning has made of an initiative, and where it stands.
#[derive(Serialize)]
pub(crate) struct InitiativePlanning {
    number: i64,
    stage: ideas::Stage,
    version: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    planner_attention: Option<idea_planner::PlannerAttention>,
    #[serde(flatten)]
    planned: Planned,
}

pub(crate) fn initiative_planning(
    c: &Connection,
    key: &str,
    id: i64,
) -> Result<InitiativePlanning, StoreError> {
    let number = idea_planner::number_of(c, key, id)?;
    let idea = ideas::get_idea(c, key, number)?.idea;
    Ok(InitiativePlanning {
        number,
        stage: idea.stage,
        version: idea.version,
        planner_attention: idea.planner_attention,
        planned: planned(c, key, number)?,
    })
}

pub(crate) async fn initiative_proposal(
    State(store): State<Store>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let found = store
        .read(move |c| initiative_planning(c, &key, id))
        .await?;
    Ok(Json(found).into_response())
}

pub(crate) async fn initiative_ask(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<QuestionsBody>,
) -> ApiResult<Response> {
    let run = workflow_limits::calling_run();
    idem::json(&store, StatusCode::CREATED, move |tx| {
        let number = idea_planner::number_of(tx, &key, id)?;
        let (version, questions) = (body.version, &body.questions);
        let now = now_millis();
        idea_planner::ask(tx, now, &actor, run, &key, number, version, questions)
    })
    .await
}

pub(crate) async fn initiative_propose(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<ProposeBody>,
) -> ApiResult<Response> {
    let run = workflow_limits::calling_run();
    idem::json(&store, StatusCode::CREATED, move |tx| {
        let number = idea_planner::number_of(tx, &key, id)?;
        let (version, breakdown) = body.split();
        let now = now_millis();
        idea_planner::propose(tx, now, &actor, run, &key, number, version, breakdown)
    })
    .await
}

pub(crate) async fn initiative_discovery(
    State(store): State<Store>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let list = store
        .read(move |c| {
            let number = idea_planner::number_of(c, &key, id)?;
            idea_discovery::list(c, &key, number)
        })
        .await?;
    Ok(Json(list).into_response())
}

pub(crate) async fn initiative_record_discovery(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<DiscoveryBody>,
) -> ApiResult<Response> {
    let run = workflow_limits::calling_run();
    idem::json(&store, StatusCode::CREATED, move |tx| {
        let number = idea_planner::number_of(tx, &key, id)?;
        let (version, report) = body.split();
        let now = now_millis();
        idea_discovery::record(tx, now, &actor, run, &key, number, version, report)
    })
    .await
}

pub(crate) async fn initiative_accept(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<AcceptBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let number = idea_planner::number_of(tx, &key, id)?;
        idea_delivery::accept(tx, now_millis(), &actor, &key, number, body.proposal_id)
    })
    .await
}

pub(crate) async fn initiative_refuse(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<RefuseBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let number = idea_planner::number_of(tx, &key, id)?;
        let (proposal, reason) = (body.proposal_id, &body.reason);
        idea_planning::refuse(tx, now_millis(), &actor, &key, number, proposal, reason)
    })
    .await
}

pub(crate) async fn initiative_plan_again(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        idea_planner::plan_initiative_again(tx, now_millis(), &actor, &key, id)
    })
    .await
}

async fn set_auto_accept(
    store: Store,
    actor: Principal,
    key: String,
    number: i64,
    enabled: bool,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let now = now_millis();
        let set = idea_planning::set_auto_accept(tx, now, &actor, &key, number, enabled)?;
        Ok(serde_json::json!({ "auto_accept": set }))
    })
    .await
}

pub(crate) async fn auto_accept_on(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    set_auto_accept(store, actor, key, number, true).await
}

pub(crate) async fn auto_accept_off(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    set_auto_accept(store, actor, key, number, false).await
}

/// Every link between the ideas of a project: the idea graph.
pub(crate) async fn links(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let links = store.read(move |c| ideas::list_links(c, &key)).await?;
    Ok(Json(links).into_response())
}

pub(crate) async fn add_link(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<LinkBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        ideas::add_link(tx, now_millis(), &actor, &key, number, body.kind, body.to)
    })
    .await
}

pub(crate) async fn remove_link(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        ideas::remove_link(tx, now_millis(), &actor, &key, number, id)
    })
    .await
}

pub(crate) async fn add_document(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<DocumentBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        ideas::add_document(tx, now_millis(), &actor, &key, number, body.document_id)
    })
    .await
}

pub(crate) async fn remove_document(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number, id)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        ideas::remove_document(tx, now_millis(), &actor, &key, number, id)
    })
    .await
}

pub(crate) async fn approvers(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let list = store.read(move |c| ideas::list_approvers(c, &key)).await?;
    Ok(Json(list).into_response())
}

pub(crate) async fn add_approver(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, user)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        ideas::set_approver(tx, now_millis(), &actor, &key, user, true)
    })
    .await
}

pub(crate) async fn remove_approver(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, user)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        ideas::set_approver(tx, now_millis(), &actor, &key, user, false)
    })
    .await
}
