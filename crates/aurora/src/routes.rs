//! The REST API under `/api/v1`. Handlers only translate; the rules live in
//! `aurora_store::projects` and `aurora_store::issues`.
//!
//! Every API route is built in [`api_router`]. All of them sit behind the
//! authentication layer in [`crate::auth`] except `POST /setup` and
//! `POST /auth/sign-in`; `/health` lives outside the API.

use std::path::Path as FsPath;

use aurora_store::auth::{Principal, Role};
use aurora_store::comments::{self, NewComment};
use aurora_store::cycle_check;
use aurora_store::cycles::{self, CyclePatch, CycleState, NewCycle};
use aurora_store::documents::{self, DocumentMove, DocumentPatch, DocumentTarget, NewDocument};
use aurora_store::events::{self, EventFilter, Start};
use aurora_store::graph::{self, GraphFilter};
use aurora_store::ideas::{LinkKind as InitiativeLinkKind, NewRequirement, RequirementPatch};
use aurora_store::initiative_content;
use aurora_store::initiatives::{self, InitiativePatch, InitiativeStatus, NewInitiative};
use aurora_store::issues::{self, IssueFilter, IssuePatch, MoveTarget, NewIssue, ParentFilter};
use aurora_store::links::{self, LinkKind};
use aurora_store::plans;
use aurora_store::projects::{self, NewColumn, StateType};
use aurora_store::search::{self, Kind, SearchQuery};
use aurora_store::{Rejection, Store, StoreError, now_millis};
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequest, FromRequestParts, Path, Query, Request, State};
use axum::http::request::Parts;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, delete, get, patch, post, put};
use axum::{Extension, Json, Router, middleware};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::auth::Access;
use crate::completion::{self, Checks};
use crate::gitwork::{self, Git, Provider};
use crate::ideas;
use crate::teams::{self, Assigning};
use crate::{
    agents, areas, artifacts, auth, automations, chats, contexts, dashboards, extensions, idem,
    inbox, markdown, notes, prompts, runs, test_definitions, validation, validation_policy,
    webhooks, why_blocked, worker_runs, workers, workflows,
};

const DEFAULT_LABEL_COLOR: &str = "#808080";

/// One method of one route under `/api/v1`. `path` is relative to `/api/v1`.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct Endpoint {
    pub method: &'static str,
    pub path: &'static str,
    /// Reachable without credentials.
    pub public: bool,
}

/// A router that remembers what was registered on it, so the route table
/// that `GET /api/v1` serves and that the documentation test checks is the
/// registration itself. The `methods` of a route are checked against the real
/// router by `tests/api_routes.rs`, so they cannot drift from the handlers.
struct Table {
    router: Router<Store>,
    endpoints: Vec<Endpoint>,
    public: bool,
}

impl Table {
    fn new(public: bool) -> Self {
        Table {
            router: Router::new(),
            endpoints: Vec::new(),
            public,
        }
    }

    fn route(
        mut self,
        path: &'static str,
        methods: &'static [&'static str],
        handler: MethodRouter<Store>,
    ) -> Self {
        for &method in methods {
            self.endpoints.push(Endpoint {
                method,
                path,
                public: self.public,
            });
        }
        self.router = self.router.route(path, handler);
        self
    }
}

fn api_tables() -> (Table, Table) {
    let public = Table::new(true)
        .route("/setup", &["POST"], post(auth::setup))
        .route("/auth/sign-in", &["POST"], post(auth::sign_in))
        .route("/worker/pair", &["POST"], post(workers::pair));
    let protected = Table::new(false)
        .route("/", &["GET"], get(api_index))
        .route("/auth/sign-out", &["POST"], post(auth::sign_out))
        .route("/auth/me", &["GET"], get(auth::me))
        .route(
            "/keys",
            &["GET", "POST"],
            get(auth::list_keys).post(auth::create_key),
        )
        .route("/keys/{id}", &["DELETE"], delete(auth::revoke_key))
        .route("/keys/{id}/rotate", &["POST"], post(auth::rotate_key))
        .route("/workers", &["GET"], get(workers::list))
        .route(
            "/workers/pairing-codes",
            &["POST"],
            post(workers::create_pairing_code),
        )
        .route("/workers/{id}/revoke", &["POST"], post(workers::revoke))
        .route("/worker/poll", &["POST"], post(worker_runs::poll))
        .route(
            "/worker/runs/{id}/started",
            &["POST"],
            post(worker_runs::started),
        )
        .route(
            "/worker/runs/{id}/finish",
            &["POST"],
            post(worker_runs::finish),
        )
        .route(
            "/worker/runs/{id}/output",
            &["POST"],
            post(crate::worker_output::output),
        )
        .route(
            "/worker/builds/{id}/started",
            &["POST"],
            post(crate::worker_builds::started),
        )
        .route(
            "/worker/builds/{id}/finish",
            &["POST"],
            post(crate::worker_builds::finish),
        )
        .route(
            "/worker/builds/{id}/output",
            &["POST"],
            post(crate::worker_builds::output),
        )
        .route(
            "/users",
            &["GET", "POST"],
            get(auth::list_users).post(auth::create_user),
        )
        .route(
            "/teams",
            &["GET", "POST"],
            get(teams::list_teams).post(teams::create_team),
        )
        .route(
            "/teams/{team}",
            &["GET", "PATCH"],
            get(teams::get_team).patch(teams::update_team),
        )
        .route(
            "/projects/{key}/teams/{team}/base",
            &["GET"],
            get(teams::get_base),
        )
        .route(
            "/projects/{key}/teams/{team}/base/message",
            &["GET"],
            get(teams::get_base_message),
        )
        .route(
            "/projects/{key}/teams/{team}/base/build",
            &["POST"],
            post(teams::build_base),
        )
        .route(
            "/projects/{key}/teams/{team}/base/build/{id}",
            &["GET"],
            get(teams::get_base_build),
        )
        .route(
            "/projects/{key}/teams/{team}/base/build/{id}/transcript",
            &["GET"],
            get(teams::get_base_build_transcript),
        )
        .route(
            "/projects/{key}/teams/{team}/base/build/{id}/cancel",
            &["POST"],
            post(teams::cancel_base_build),
        )
        .route(
            "/projects/{key}/teams/{team}/base/approve",
            &["POST"],
            post(teams::approve_base),
        )
        .route(
            "/projects/{key}/teams/{team}/base/{id}",
            &["DELETE"],
            delete(teams::drop_base),
        )
        .route(
            "/agents",
            &["GET", "POST"],
            get(agents::list_agents).post(agents::create_agent),
        )
        .route(
            "/agents/{id}",
            &["GET", "PATCH", "DELETE"],
            get(agents::get_agent)
                .patch(agents::update_agent)
                .delete(agents::delete_agent),
        )
        .route("/agents/{id}/enable", &["POST"], post(agents::enable_agent))
        .route("/agents/{id}/chat-rules", &["PUT"], put(chats::set_rules))
        .route(
            "/projects/{key}/issues/{number}/chats",
            &["POST"],
            post(chats::open),
        )
        .route("/chats/{id}", &["GET"], get(chats::get))
        .route("/chats/{id}/messages", &["POST"], post(chats::say))
        .route(
            "/agents/{id}/disable",
            &["POST"],
            post(agents::disable_agent),
        )
        .route(
            "/agents/{id}/templates",
            &["GET", "PUT"],
            get(prompts::list_templates).put(prompts::save_template),
        )
        .route(
            "/agents/{id}/templates/{template_id}",
            &["DELETE"],
            delete(prompts::delete_template),
        )
        .route(
            "/agents/{id}/prompt-preview",
            &["POST"],
            post(prompts::preview),
        )
        .route(
            "/agents/{id}/contexts",
            &["GET", "POST"],
            get(contexts::list_contexts).post(contexts::create_context),
        )
        .route(
            "/agents/{id}/context-rules",
            &["GET", "PUT"],
            get(contexts::get_rules).put(contexts::set_rules),
        )
        .route(
            "/contexts/{id}",
            &["GET", "PATCH", "DELETE"],
            get(contexts::get_context)
                .patch(contexts::update_context)
                .delete(contexts::delete_context),
        )
        .route(
            "/contexts/{id}/reset",
            &["POST"],
            post(contexts::reset_context),
        )
        .route(
            "/contexts/{id}/approve-instructions",
            &["POST"],
            post(contexts::approve_instructions),
        )
        .route(
            "/contexts/{id}/archive",
            &["POST"],
            post(contexts::archive_context),
        )
        .route(
            "/extensions",
            &["GET", "POST"],
            get(extensions::list).post(extensions::register),
        )
        .route(
            "/extensions/permissions",
            &["GET"],
            get(extensions::permissions),
        )
        .route("/extensions/self", &["GET"], get(extensions::describe))
        .route("/extensions/self/events", &["GET"], get(extensions::events))
        .route("/extensions/self/ack", &["POST"], post(extensions::ack))
        .route(
            "/extensions/{id}",
            &["GET", "PUT", "DELETE"],
            get(extensions::get)
                .put(extensions::update)
                .delete(extensions::delete),
        )
        .route(
            "/extensions/{id}/enable",
            &["POST"],
            post(extensions::enable),
        )
        .route(
            "/extensions/{id}/disable",
            &["POST"],
            post(extensions::disable),
        )
        .route(
            "/extensions/{id}/rotate-key",
            &["POST"],
            post(extensions::rotate_key),
        )
        .route("/agents/{id}/runs", &["POST"], post(runs::start_run))
        .route("/queue", &["GET"], get(runs::get_queue))
        .route("/usage", &["GET"], get(runs::get_usage))
        .route("/dashboard", &["GET"], get(runs::get_dashboard))
        .route("/inbox", &["GET"], get(inbox::get_inbox))
        .route(
            "/dashboards",
            &["GET", "POST"],
            get(dashboards::list).post(dashboards::create),
        )
        .route(
            "/dashboards/validate",
            &["POST"],
            post(dashboards::validate),
        )
        .route(
            "/dashboards/{name}",
            &["GET", "PUT", "DELETE"],
            get(dashboards::get)
                .put(dashboards::replace)
                .delete(dashboards::delete),
        )
        .route("/dashboards/{name}/data", &["GET"], get(dashboards::data))
        .route(
            "/admin/housekeeping",
            &["GET"],
            get(crate::housekeeping::get_report),
        )
        .route(
            "/admin/housekeeping/copies/{run}/remove",
            &["POST"],
            post(crate::housekeeping::remove_copy),
        )
        .route("/notifications", &["GET"], get(crate::notifications::list))
        .route(
            "/notifications/read",
            &["POST"],
            post(crate::notifications::mark_read),
        )
        .route("/runs", &["GET"], get(runs::list_runs))
        .route("/runs/{id}", &["GET"], get(runs::get_run))
        .route("/runs/{id}/cancel", &["POST"], post(runs::cancel_run))
        .route("/runs/{id}/start-now", &["POST"], post(runs::start_run_now))
        .route(
            "/runs/{id}/override-hold",
            &["POST"],
            post(areas::override_hold),
        )
        .route("/runs/{id}/blocks", &["GET"], get(why_blocked::for_run))
        .route("/runs/{id}/transcript", &["GET"], get(runs::get_transcript))
        .route(
            "/runs/{id}/transcript.txt",
            &["GET"],
            get(runs::get_transcript_text),
        )
        .route("/prompt/variables", &["GET"], get(prompts::variables))
        .route(
            "/projects",
            &["GET", "POST"],
            get(list_projects).post(create_project),
        )
        .route(
            "/projects/{key}",
            &["GET", "PATCH"],
            get(get_project).patch(update_project),
        )
        .route(
            "/projects/{key}/completion-policy",
            &["GET", "PATCH"],
            get(get_completion_policy).patch(update_completion_policy),
        )
        .route(
            "/projects/{key}/test-definitions",
            &["GET", "POST"],
            get(test_definitions::list).post(test_definitions::create),
        )
        .route(
            "/projects/{key}/test-definitions/{id}",
            &["GET", "PATCH", "DELETE"],
            get(test_definitions::get)
                .patch(test_definitions::update)
                .delete(test_definitions::delete),
        )
        .route(
            "/projects/{key}/validation-policy",
            &["GET"],
            get(validation_policy::get_project),
        )
        .route(
            "/projects/{key}/issues/{number}/validation-policy",
            &["GET"],
            get(validation_policy::get_task),
        )
        .route(
            "/projects/{key}/issues/{number}/validation-runs",
            &["POST"],
            post(validation::run_manual),
        )
        .route(
            "/projects/{key}/validation-runs",
            &["GET", "POST"],
            get(validation::list).post(validation::create),
        )
        .route(
            "/projects/{key}/validation-runs/{id}",
            &["GET"],
            get(validation::get),
        )
        .route(
            "/projects/{key}/intake",
            &["GET", "PATCH"],
            get(get_intake).patch(update_intake),
        )
        .route(
            "/projects/{key}/issues/{number}/readiness",
            &["PATCH"],
            patch(mark_readiness),
        )
        .route(
            "/projects/{key}/issues/{number}/blocks",
            &["GET"],
            get(why_blocked::for_issue),
        )
        .route(
            "/projects/{key}/issues/{number}/triage",
            &["POST"],
            post(triage_issue),
        )
        .route(
            "/projects/{key}/contexts",
            &["GET", "POST"],
            get(list_project_contexts).post(create_project_context),
        )
        .route(
            "/projects/{key}/contexts/import",
            &["POST"],
            post(import_project_context),
        )
        .route(
            "/projects/{key}/contexts/{id}",
            &["PUT"],
            put(update_project_context),
        )
        .route(
            "/projects/{key}/contexts/{id}/versions",
            &["GET"],
            get(list_area_versions),
        )
        .route(
            "/projects/{key}/contexts/{id}/approve",
            &["POST"],
            post(approve_area_instructions),
        )
        .route(
            "/projects/{key}/contexts/{id}/agents/{agent}",
            &["PUT"],
            put(link_project_context),
        )
        .route(
            "/projects/{key}/issues/{number}/removal",
            &["GET", "POST"],
            get(get_removal).post(step_removal),
        )
        .route(
            "/projects/{key}/automations",
            &["GET", "POST"],
            get(automations::list_rules).post(automations::create_rule),
        )
        .route(
            "/projects/{key}/automations/test",
            &["POST"],
            post(automations::test_rule),
        )
        .route(
            "/projects/{key}/automations/{id}",
            &["GET", "PATCH", "DELETE"],
            get(automations::get_rule)
                .patch(automations::update_rule)
                .delete(automations::delete_rule),
        )
        .route(
            "/projects/{key}/automations/{id}/enable",
            &["POST"],
            post(automations::enable_rule),
        )
        .route(
            "/projects/{key}/automations/{id}/disable",
            &["POST"],
            post(automations::disable_rule),
        )
        .route(
            "/projects/{key}/automation-firings",
            &["GET"],
            get(automations::list_firings),
        )
        .route(
            "/projects/{key}/workflows",
            &["GET", "POST"],
            get(workflows::list).post(workflows::create),
        )
        .route(
            "/projects/{key}/workflows/validate",
            &["POST"],
            post(workflows::validate),
        )
        .route(
            "/projects/{key}/workflow-dry-run",
            &["POST"],
            post(workflows::dry_run),
        )
        .route(
            "/projects/{key}/workflows/{name}",
            &["GET", "PUT", "DELETE"],
            get(workflows::get)
                .put(workflows::update)
                .delete(workflows::delete),
        )
        .route(
            "/projects/{key}/workflows/{name}/activity",
            &["GET"],
            get(workflows::activity),
        )
        .route(
            "/projects/{key}/workflows/{name}/template",
            &["GET"],
            get(workflows::export_template),
        )
        .route(
            "/projects/{key}/workflow-templates/import",
            &["POST"],
            post(workflows::import_template),
        )
        .route(
            "/projects/{key}/workflows/{name}/enable",
            &["POST"],
            post(workflows::enable),
        )
        .route(
            "/projects/{key}/workflows/{name}/disable",
            &["POST"],
            post(workflows::disable),
        )
        .route(
            "/projects/{key}/workflows/{name}/pause",
            &["POST"],
            post(workflows::pause),
        )
        .route(
            "/projects/{key}/workflows/{name}/resume",
            &["POST"],
            post(workflows::resume),
        )
        .route(
            "/projects/{key}/workflows/{name}/plan/accept",
            &["POST"],
            post(workflows::accept_plan),
        )
        .route(
            "/projects/{key}/workflows/firings/{id}/confirm",
            &["POST"],
            post(workflows::confirm_firing),
        )
        .route(
            "/projects/{key}/workflows/firings/{id}/reject",
            &["POST"],
            post(workflows::reject_firing),
        )
        .route(
            "/projects/{key}/workflows/firings/{id}/dismiss",
            &["POST"],
            post(workflows::dismiss_firing),
        )
        .route(
            "/projects/{key}/webhooks",
            &["GET", "POST"],
            get(webhooks::list).post(webhooks::create),
        )
        .route(
            "/projects/{key}/webhooks/{id}",
            &["GET", "PATCH", "DELETE"],
            get(webhooks::get)
                .patch(webhooks::update)
                .delete(webhooks::delete),
        )
        .route(
            "/projects/{key}/webhooks/{id}/enable",
            &["POST"],
            post(webhooks::enable),
        )
        .route(
            "/projects/{key}/webhooks/{id}/disable",
            &["POST"],
            post(webhooks::disable),
        )
        .route(
            "/projects/{key}/webhooks/{id}/rotate-secret",
            &["POST"],
            post(webhooks::rotate_secret),
        )
        .route(
            "/projects/{key}/webhooks/{id}/ping",
            &["POST"],
            post(webhooks::ping),
        )
        .route(
            "/projects/{key}/webhooks/{id}/deliveries",
            &["GET"],
            get(webhooks::list_deliveries),
        )
        .route(
            "/projects/{key}/webhooks/{id}/deliveries/{delivery}",
            &["GET"],
            get(webhooks::get_delivery),
        )
        .route(
            "/projects/{key}/webhooks/{id}/deliveries/{delivery}/redeliver",
            &["POST"],
            post(webhooks::redeliver),
        )
        .route(
            "/projects/{key}/columns",
            &["GET", "POST"],
            get(list_columns).post(create_column),
        )
        .route(
            "/projects/{key}/columns/order",
            &["PUT"],
            put(reorder_columns),
        )
        .route(
            "/projects/{key}/columns/{id}",
            &["PATCH", "DELETE"],
            patch(rename_column).delete(delete_column),
        )
        .route(
            "/projects/{key}/issue-types",
            &["GET", "POST"],
            get(list_issue_types).post(create_issue_type),
        )
        .route(
            "/projects/{key}/issue-types/{id}",
            &["PATCH", "DELETE"],
            patch(rename_issue_type).delete(delete_issue_type),
        )
        .route(
            "/projects/{key}/labels",
            &["GET", "POST"],
            get(list_labels).post(create_label),
        )
        .route(
            "/projects/{key}/labels/{id}",
            &["PATCH", "DELETE"],
            patch(update_label).delete(delete_label),
        )
        .route(
            "/projects/{key}/issues",
            &["GET", "POST"],
            get(list_issues).post(create_issue),
        )
        .route("/projects/{key}/idea-cards", &["POST"], post(add_idea))
        .route(
            "/projects/{key}/issues/{number}",
            &["GET", "PATCH"],
            get(get_issue).patch(update_issue),
        )
        .route(
            "/projects/{key}/issues/{number}/move",
            &["POST"],
            post(move_issue),
        )
        .route(
            "/projects/{key}/issues/{number}/confirmation",
            &["GET", "PUT"],
            get(get_confirmation).put(set_confirmation),
        )
        .route(
            "/projects/{key}/issues/{number}/confirmation/confirm",
            &["POST"],
            post(confirm_issue),
        )
        .route(
            "/projects/{key}/issues/{number}/confirmation/send-back",
            &["POST"],
            post(send_back_issue),
        )
        .route(
            "/projects/{key}/issues/{number}/archive",
            &["POST"],
            post(archive_issue),
        )
        .route(
            "/projects/{key}/issues/{number}/unarchive",
            &["POST"],
            post(unarchive_issue),
        )
        .route(
            "/projects/{key}/issues/{number}/events",
            &["GET"],
            get(issue_events),
        )
        .route(
            "/projects/{key}/issues/{number}/change",
            &["GET"],
            get(issue_change),
        )
        .route(
            "/projects/{key}/issues/{number}/change/files",
            &["GET"],
            get(issue_change_files),
        )
        .route(
            "/projects/{key}/issues/{number}/change/diff",
            &["GET"],
            get(issue_change_diff),
        )
        .route(
            "/projects/{key}/issues/{number}/change/integrate",
            &["POST"],
            post(integrate_change),
        )
        .route(
            "/projects/{key}/issues/{number}/change/reviews",
            &["GET", "POST"],
            get(list_reviews).post(open_review),
        )
        .route(
            "/projects/{key}/issues/{number}/change/reviews/{review}",
            &["GET"],
            get(get_review),
        )
        .route(
            "/projects/{key}/issues/{number}/change/reviews/{review}/reviewers",
            &["POST"],
            post(request_reviewer),
        )
        .route(
            "/projects/{key}/issues/{number}/change/reviews/{review}/decisions",
            &["POST"],
            post(decide_review),
        )
        .route(
            "/projects/{key}/issues/{number}/change/reviews/{review}/comments",
            &["GET", "POST"],
            get(list_review_comments).post(add_review_comment),
        )
        .route(
            "/projects/{key}/issues/{number}/change/reviews/{review}/comments/{comment}",
            &["PATCH"],
            patch(edit_review_comment),
        )
        .route(
            "/projects/{key}/issues/{number}/change/reviews/{review}/comments/{comment}/resolve",
            &["POST"],
            post(resolve_review_thread),
        )
        .route(
            "/projects/{key}/issues/{number}/change/reviews/{review}/comments/{comment}/reopen",
            &["POST"],
            post(reopen_review_thread),
        )
        .route(
            "/projects/{key}/integration",
            &["GET", "PUT"],
            get(get_integration_setting).put(put_integration_setting),
        )
        .route(
            "/projects/{key}/agent-approvals",
            &["GET", "PUT"],
            get(get_agent_approvals_setting).put(put_agent_approvals_setting),
        )
        .route(
            "/projects/{key}/review-requirement",
            &["GET", "PUT"],
            get(get_review_requirement).put(put_review_requirement),
        )
        .route(
            "/projects/{key}/issues/{number}/change/review-override",
            &["POST"],
            post(override_review),
        )
        .route(
            "/projects/{key}/cycle-requirement",
            &["GET", "PUT"],
            get(get_cycle_requirement).put(put_cycle_requirement),
        )
        .route(
            "/projects/{key}/validation-requirement",
            &["GET", "PUT"],
            get(get_validation_requirement).put(put_validation_requirement),
        )
        .route(
            "/projects/{key}/issues/{number}/change/validation-override",
            &["POST"],
            post(override_validation),
        )
        .route(
            "/projects/{key}/shared-paths",
            &["GET", "PUT"],
            get(get_shared_paths).put(put_shared_paths),
        )
        .route(
            "/projects/{key}/issues/{number}/change/paths-override",
            &["POST"],
            post(override_paths),
        )
        .route(
            "/projects/{key}/issues/{number}/links",
            &["GET", "POST"],
            get(list_links).post(add_link),
        )
        .route(
            "/projects/{key}/issues/{number}/follow-ups",
            &["POST"],
            post(create_follow_up),
        )
        .route(
            "/projects/{key}/issues/{number}/areas",
            &["GET", "PUT"],
            get(areas::get_areas).put(areas::put_areas),
        )
        .route(
            "/projects/{key}/issues/{number}/cycle",
            &["PUT"],
            put(set_card_cycle),
        )
        .route("/projects/{key}/areas", &["GET"], get(areas::get_map))
        .route(
            "/projects/{key}/coordinator",
            &["GET", "PUT"],
            get(crate::coordinator::get_coordinator).put(crate::coordinator::put_coordinator),
        )
        .route(
            "/projects/{key}/coordinator/calls",
            &["GET", "POST"],
            get(crate::coordinator_model::get_calls).post(crate::coordinator_model::post_call),
        )
        .route(
            "/projects/{key}/coordinator/proposals/{number}",
            &["PUT"],
            put(crate::coordinator_model::put_proposal),
        )
        .route(
            "/projects/{key}/notes",
            &["GET", "PUT", "DELETE"],
            get(notes::get_notes)
                .put(notes::put_notes)
                .delete(notes::delete_notes),
        )
        .route(
            "/projects/{key}/parallel",
            &["GET"],
            get(areas::get_parallel),
        )
        .route(
            "/projects/{key}/links/{id}",
            &["DELETE"],
            delete(remove_link),
        )
        .route(
            "/projects/{key}/dependency-graph",
            &["GET"],
            get(dependency_graph),
        )
        .route(
            "/projects/{key}/issues/{number}/comments",
            &["GET", "POST"],
            get(list_comments).post(add_comment),
        )
        .route(
            "/projects/{key}/issues/{number}/artifacts",
            &["GET", "POST"],
            get(artifacts::list).post(artifacts::upload),
        )
        .route(
            "/projects/{key}/artifacts/{id}",
            &["GET"],
            get(artifacts::get),
        )
        .route(
            "/projects/{key}/artifacts/{id}/revisions",
            &["POST"],
            post(artifacts::add_revision),
        )
        .route(
            "/projects/{key}/artifacts/{id}/revisions/{number}/content",
            &["GET"],
            get(artifacts::content),
        )
        .route(
            "/projects/{key}/artifacts/{id}/revisions/{number}/review",
            &["GET", "POST"],
            get(artifacts::get_review).post(artifacts::decide),
        )
        .route(
            "/projects/{key}/artifacts/{id}/revisions/{number}/comments",
            &["GET", "POST"],
            get(artifacts::list_comments).post(artifacts::add_comment),
        )
        .route(
            "/projects/{key}/artifacts/retention",
            &["GET", "PUT"],
            get(artifacts::get_retention).put(artifacts::put_retention),
        )
        .route(
            "/projects/{key}/artifacts/retention/run",
            &["POST"],
            post(artifacts::run_retention),
        )
        .route(
            "/settings/artifacts",
            &["GET", "PUT"],
            get(artifacts::get_settings).put(artifacts::put_settings),
        )
        .route(
            "/settings/threads",
            &["GET", "PUT"],
            get(crate::retention::get_thread_settings).put(crate::retention::put_thread_settings),
        )
        .route(
            "/settings/team-bases",
            &["GET", "PUT"],
            get(teams::get_base_settings).put(teams::put_base_settings),
        )
        .route(
            "/projects/{key}/mention-candidates",
            &["GET"],
            get(mention_candidates),
        )
        .route(
            "/projects/{key}/comments/{id}",
            &["GET", "PATCH", "DELETE"],
            get(get_comment).patch(edit_comment).delete(delete_comment),
        )
        .route(
            "/projects/{key}/cycles",
            &["GET", "POST"],
            get(list_cycles).post(create_cycle),
        )
        .route(
            "/projects/{key}/cycles/{id}",
            &["GET", "PATCH"],
            get(get_cycle).patch(update_cycle),
        )
        .route(
            "/projects/{key}/cycles/{id}/check",
            &["GET"],
            get(check_cycle),
        )
        .route(
            "/projects/{key}/cycles/{id}/state",
            &["POST"],
            post(set_cycle_state),
        )
        .route(
            "/projects/{key}/initiatives",
            &["GET", "POST"],
            get(list_initiatives).post(create_initiative),
        )
        .route(
            "/projects/{key}/initiatives/{id}",
            &["GET", "PATCH", "DELETE"],
            get(get_initiative)
                .patch(update_initiative)
                .delete(delete_initiative),
        )
        .route(
            "/projects/{key}/initiatives/{id}/approve",
            &["POST"],
            post(approve_initiative),
        )
        .route(
            "/projects/{key}/initiatives/{id}/requirements",
            &["POST"],
            post(add_initiative_requirement),
        )
        .route(
            "/projects/{key}/initiatives/{id}/requirements/{requirement}",
            &["PATCH", "DELETE"],
            patch(update_initiative_requirement).delete(remove_initiative_requirement),
        )
        .route(
            "/projects/{key}/initiatives/{id}/requirements/{requirement}/move",
            &["POST"],
            post(move_initiative_requirement),
        )
        .route(
            "/projects/{key}/initiatives/{id}/links",
            &["POST"],
            post(add_initiative_link),
        )
        .route(
            "/projects/{key}/initiatives/{id}/links/{link}",
            &["DELETE"],
            delete(remove_initiative_link),
        )
        .route(
            "/projects/{key}/initiatives/{id}/proposal",
            &["GET", "POST"],
            get(ideas::initiative_proposal).post(ideas::initiative_propose),
        )
        .route(
            "/projects/{key}/initiatives/{id}/proposal/accept",
            &["POST"],
            post(ideas::initiative_accept),
        )
        .route(
            "/projects/{key}/initiatives/{id}/proposal/refuse",
            &["POST"],
            post(ideas::initiative_refuse),
        )
        .route(
            "/projects/{key}/initiatives/{id}/questions",
            &["POST"],
            post(ideas::initiative_ask),
        )
        .route(
            "/projects/{key}/initiatives/{id}/discovery",
            &["GET", "POST"],
            get(ideas::initiative_discovery).post(ideas::initiative_record_discovery),
        )
        .route(
            "/projects/{key}/initiatives/{id}/plan-again",
            &["POST"],
            post(ideas::initiative_plan_again),
        )
        .route(
            "/projects/{key}/ideas",
            &["GET", "POST"],
            get(ideas::list).post(ideas::create),
        )
        .route(
            "/projects/{key}/ideas/{number}",
            &["GET", "PATCH"],
            get(ideas::read).patch(ideas::update),
        )
        .route(
            "/projects/{key}/ideas/{number}/stage",
            &["POST"],
            post(ideas::move_stage),
        )
        .route(
            "/projects/{key}/ideas/{number}/requirements",
            &["POST"],
            post(ideas::add_requirement),
        )
        .route(
            "/projects/{key}/ideas/{number}/requirements/{id}",
            &["PATCH", "DELETE"],
            patch(ideas::update_requirement).delete(ideas::remove_requirement),
        )
        .route(
            "/projects/{key}/ideas/{number}/links",
            &["POST"],
            post(ideas::add_link),
        )
        .route(
            "/projects/{key}/ideas/{number}/links/{id}",
            &["DELETE"],
            delete(ideas::remove_link),
        )
        .route(
            "/projects/{key}/ideas/{number}/documents",
            &["POST"],
            post(ideas::add_document),
        )
        .route(
            "/projects/{key}/ideas/{number}/documents/{id}",
            &["DELETE"],
            delete(ideas::remove_document),
        )
        .route(
            "/projects/{key}/ideas/{number}/open-tasks",
            &["POST"],
            post(ideas::open_tasks),
        )
        .route(
            "/projects/{key}/ideas/{number}/proposal",
            &["GET", "POST"],
            get(ideas::proposal).post(ideas::propose),
        )
        .route(
            "/projects/{key}/ideas/{number}/discovery",
            &["GET", "POST"],
            get(ideas::discovery).post(ideas::record_discovery),
        )
        .route(
            "/projects/{key}/ideas/{number}/evaluation",
            &["GET", "POST"],
            get(ideas::evaluations).post(ideas::evaluate),
        )
        .route(
            "/projects/{key}/ideas/{number}/evaluation/{id}/confirm",
            &["POST"],
            post(ideas::confirm_evaluation),
        )
        .route(
            "/projects/{key}/ideas/{number}/questions",
            &["POST"],
            post(ideas::ask),
        )
        .route(
            "/projects/{key}/ideas/{number}/proposal/accept",
            &["POST"],
            post(ideas::accept),
        )
        .route(
            "/projects/{key}/ideas/{number}/proposal/refuse",
            &["POST"],
            post(ideas::refuse),
        )
        .route(
            "/projects/{key}/ideas/{number}/plan-again",
            &["POST"],
            post(ideas::plan_again),
        )
        .route(
            "/projects/{key}/ideas/{number}/auto-accept",
            &["PUT", "DELETE"],
            put(ideas::auto_accept_on).delete(ideas::auto_accept_off),
        )
        .route("/projects/{key}/idea-links", &["GET"], get(ideas::links))
        .route(
            "/projects/{key}/idea-approvers",
            &["GET"],
            get(ideas::approvers),
        )
        .route(
            "/projects/{key}/idea-approvers/{user}",
            &["PUT", "DELETE"],
            put(ideas::add_approver).delete(ideas::remove_approver),
        )
        .route(
            "/projects/{key}/documents",
            &["GET", "POST"],
            get(list_documents).post(create_document),
        )
        .route(
            "/projects/{key}/documents/preview",
            &["POST"],
            post(preview_document),
        )
        .route(
            "/projects/{key}/documents/{id}",
            &["GET", "PATCH"],
            get(get_document).patch(update_document),
        )
        .route(
            "/projects/{key}/documents/{id}/move",
            &["POST"],
            post(move_document),
        )
        .route(
            "/projects/{key}/documents/{id}/archive",
            &["POST"],
            post(archive_document),
        )
        .route(
            "/projects/{key}/documents/{id}/unarchive",
            &["POST"],
            post(unarchive_document),
        )
        .route(
            "/projects/{key}/documents/{id}/revisions",
            &["GET"],
            get(list_revisions),
        )
        .route(
            "/projects/{key}/documents/{id}/revisions/{number}",
            &["GET"],
            get(get_revision),
        )
        .route(
            "/projects/{key}/documents/{id}/restore",
            &["POST"],
            post(restore_revision),
        )
        .route(
            "/projects/{key}/documents/{id}/links",
            &["POST"],
            post(add_document_link),
        )
        .route(
            "/projects/{key}/documents/{id}/links/{link_id}",
            &["DELETE"],
            delete(remove_document_link),
        )
        .route("/search", &["GET"], get(search_all))
        .route("/events", &["GET"], get(list_events))
        .route("/consumers", &["GET"], get(list_consumers))
        .route(
            "/consumers/{name}",
            &["PUT", "DELETE"],
            put(register_consumer).delete(delete_consumer),
        )
        .route("/consumers/{name}/events", &["GET"], get(poll_consumer))
        .route("/consumers/{name}/ack", &["POST"], post(ack_consumer));
    (public, protected)
}

/// Every method of every route under `/api/v1`, in registration order.
pub fn api_endpoints() -> Vec<Endpoint> {
    let (public, protected) = api_tables();
    public
        .endpoints
        .into_iter()
        .chain(protected.endpoints)
        .collect()
}

/// `store` is only needed to build the authentication layer.
pub fn api_router(store: Store) -> Router<Store> {
    let (public, protected) = api_tables();
    // Layers added later run first: authentication, then the request id.
    let protected = protected
        .router
        .layer(middleware::from_fn(idem::layer))
        .layer(middleware::from_fn_with_state(store, auth::require_auth));
    public
        .router
        .merge(protected)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_REQUEST_BYTES))
}

/// The largest request body the API reads; a bigger one is answered 413. Above
/// the longest document body (200,000 characters, up to 4 bytes each is 800 KB)
/// with room for the JSON around it.
pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;

/// The route table, so a client can discover the API; see `docs/api.md`.
async fn api_index() -> Json<serde_json::Value> {
    Json(json!({
        "name": "aurora",
        "version": env!("CARGO_PKG_VERSION"),
        "docs": "docs/api.md",
        "mcp": "/mcp",
        "endpoints": api_endpoints(),
    }))
}

pub struct ApiError {
    status: StatusCode,
    message: String,
    /// Seconds for a `Retry-After` header (429).
    retry_after: Option<u64>,
    /// What a refused opening of a cycle found, sent beside the message.
    cycle: Option<Box<cycle_check::Check>>,
}

impl ApiError {
    pub(crate) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        ApiError {
            status,
            message: message.into(),
            retry_after: None,
            cycle: None,
        }
    }

    pub(crate) fn throttled(message: &str, wait: crate::shield::Throttled) -> Self {
        ApiError {
            status: StatusCode::TOO_MANY_REQUESTS,
            message: message.to_string(),
            retry_after: Some(wait.retry_after_secs),
            cycle: None,
        }
    }

    pub(crate) fn retry_after(&self) -> Option<u64> {
        self.retry_after
    }

    pub(crate) fn status(&self) -> StatusCode {
        self.status
    }

    pub(crate) fn message(&self) -> &str {
        &self.message
    }
}

impl From<StoreError> for ApiError {
    fn from(err: StoreError) -> Self {
        let (status, message) = match err {
            StoreError::Rejected(Rejection::CycleNotReady(check)) => {
                let message = Rejection::CycleNotReady(check.clone()).to_string();
                let mut refused = ApiError::new(StatusCode::CONFLICT, message);
                refused.cycle = Some(check);
                return refused;
            }
            StoreError::Rejected(Rejection::NotFound(what)) => {
                (StatusCode::NOT_FOUND, format!("{what} not found"))
            }
            StoreError::Rejected(Rejection::Conflict(reason)) => (StatusCode::CONFLICT, reason),
            StoreError::Rejected(Rejection::Invalid(reason)) => {
                (StatusCode::UNPROCESSABLE_ENTITY, reason)
            }
            StoreError::Rejected(Rejection::Unauthorized(reason)) => {
                (StatusCode::UNAUTHORIZED, reason)
            }
            StoreError::Rejected(Rejection::Forbidden(reason)) => (StatusCode::FORBIDDEN, reason),
            other if other.is_disk_full() => {
                tracing::error!(error = %other, "the disk is full");
                (
                    StatusCode::INSUFFICIENT_STORAGE,
                    "the disk is full; nothing was saved. Free some space and repeat the request"
                        .to_string(),
                )
            }
            other => {
                tracing::error!(error = %other, "store operation failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal server error".to_string(),
                )
            }
        };
        ApiError::new(status, message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let mut body = json!({ "error": self.message });
        if let Some(check) = &self.cycle {
            body["problems"] = json!(check.problems);
            body["proposals"] = json!(check.proposals);
        }
        let mut response = (self.status, Json(body)).into_response();
        if let Some(secs) = self.retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, header::HeaderValue::from(secs));
        }
        if self.status == StatusCode::UNAUTHORIZED {
            response.headers_mut().insert(
                header::WWW_AUTHENTICATE,
                header::HeaderValue::from_static("Bearer"),
            );
        }
        response
    }
}

pub(crate) type ApiResult<T> = Result<T, ApiError>;

/// `Json` whose rejections use the API's error body.
pub(crate) struct ApiJson<T>(pub(crate) T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for ApiJson<T> {
    type Rejection = ApiError;

    async fn from_request(req: Request, state: &S) -> Result<Self, ApiError> {
        match Json::<T>::from_request(req, state).await {
            Ok(Json(value)) => Ok(ApiJson(value)),
            Err(rejection @ JsonRejection::MissingJsonContentType(_)) => Err(ApiError::new(
                rejection.status(),
                "expected a JSON body (Content-Type: application/json)",
            )),
            Err(rejection) if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE => {
                Err(ApiError::new(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    format!("the request body is larger than {MAX_REQUEST_BYTES} bytes"),
                ))
            }
            Err(rejection) => Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("invalid JSON body: {}", rejection.body_text()),
            )),
        }
    }
}

/// `Query` whose rejections use the API's error body.
pub(crate) struct ApiQuery<T>(pub(crate) T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequestParts<S> for ApiQuery<T> {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, ApiError> {
        match Query::<T>::from_request_parts(parts, state).await {
            Ok(Query(value)) => Ok(ApiQuery(value)),
            Err(rejection) => Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                format!("invalid query: {}", rejection.body_text()),
            )),
        }
    }
}

fn invalid(reason: String) -> ApiError {
    StoreError::from(Rejection::Invalid(reason)).into()
}

fn parse_state_type(text: &str) -> Result<StateType, ApiError> {
    StateType::parse(text).ok_or_else(|| {
        invalid(format!(
            "unknown state_type {text}; use backlog, unstarted, started, completed or canceled"
        ))
    })
}

pub(crate) fn created<T: serde::Serialize>(value: T) -> Response {
    (StatusCode::CREATED, Json(value)).into_response()
}

pub(crate) fn no_content() -> Response {
    (
        StatusCode::NO_CONTENT,
        [(header::CONTENT_TYPE, "application/json")],
    )
        .into_response()
}

// ---- projects ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewProject {
    key: String,
    name: String,
    columns: Option<Vec<NewColumn>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NameBody {
    name: String,
}

/// A project as the caller may see it: people also get the repository
/// settings, an agent's key never does.
fn project_view(project: &projects::Project, reader: &Principal) -> serde_json::Value {
    if reader.role == Role::Agent {
        serde_json::to_value(project).unwrap_or(serde_json::Value::Null)
    } else {
        project.for_people()
    }
}

/// A restricted agent sees only the projects on its allow-list.
async fn list_projects(
    State(store): State<Store>,
    Extension(reader): Extension<Principal>,
    Extension(access): Extension<Access>,
) -> ApiResult<Response> {
    let mut projects = store.read(projects::list_projects).await?;
    projects.retain(|project| access.allows(&project.key));
    let views: Vec<serde_json::Value> = projects
        .iter()
        .map(|project| project_view(project, &reader))
        .collect();
    Ok(Json(views).into_response())
}

async fn create_project(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Extension(access): Extension<Access>,
    ApiJson(body): ApiJson<NewProject>,
) -> ApiResult<Response> {
    if !access.is_open() {
        return Err(StoreError::from(Rejection::Forbidden(
            "this agent may not create projects; it is limited to its allowed projects".into(),
        ))
        .into());
    }
    idem::json(&store, StatusCode::CREATED, move |tx| {
        projects::create_project(
            tx,
            now_millis(),
            &actor,
            &body.key,
            &body.name,
            body.columns.as_deref(),
        )
    })
    .await
}

async fn get_project(
    State(store): State<Store>,
    Extension(reader): Extension<Principal>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let project = store.read(move |c| projects::get_project(c, &key)).await?;
    Ok(Json(project_view(&project, &reader)).into_response())
}

/// Checks the repository settings of a patch against git, before anything is
/// written, and replaces a repository path by the repository's canonical top
/// level folder. The store rules (owner only, lengths) apply afterwards.
async fn check_repository_patch(
    store: &Store,
    key: &str,
    patch: &mut projects::ProjectPatch,
) -> ApiResult<()> {
    let git = Git::system();
    let project = {
        let key = key.to_string();
        store.read(move |c| projects::get_project(c, &key)).await?
    };
    let blank = |text: &Option<String>| text.as_deref().is_none_or(|t| t.trim().is_empty());
    if let Some(path) = &patch.repo_path
        && !blank(path)
    {
        let given = path.as_deref().unwrap_or_default().trim().to_string();
        let top = git
            .check_repository(&given, gitwork::TIMEOUT)
            .await
            .map_err(|err| invalid(err.message))?;
        // The provider refuses a top folder that is not UTF-8.
        patch.repo_path = Some(Some(top.to_string_lossy().into_owned()));
    }
    let repo = match &patch.repo_path {
        Some(path) if blank(path) => None,
        Some(path) => path.clone(),
        None => project.repo_path.clone(),
    };
    let base = match &patch.base_branch {
        Some(branch) if blank(branch) => None,
        Some(branch) => branch.as_deref().map(|b| b.trim().to_string()),
        None => project.base_branch.clone(),
    };
    let clone_url = match &patch.repo_url {
        Some(url) if blank(url) => None,
        Some(url) => url.clone(),
        None => project.repo_url.clone(),
    };
    let moved = patch.repo_path.is_some() || patch.base_branch.is_some();
    if let (true, Some(base)) = (moved, &base) {
        let Some(repo) = &repo else {
            // Only workers clone this project; a worker whose clone lacks
            // the branch says so when it makes a run's working copy.
            if clone_url.is_some() {
                return Ok(());
            }
            return Err(invalid(
                "set repo_path or repo_url before base_branch: there is no repository to take it from".into(),
            ));
        };
        git.check_base(FsPath::new(repo), base, gitwork::TIMEOUT)
            .await
            .map_err(|err| {
            let why = err.message;
            if patch.base_branch.is_some() {
                invalid(why)
            } else {
                invalid(format!(
                    "{why}; this repository does not have the project's base branch, change base_branch too"
                ))
            }
        })?;
    }
    Ok(())
}

/// Changes the name, the rules text, the repository settings, or any of them,
/// in one write. The repository settings are for the owner and are checked
/// against git first.
async fn update_project(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(mut patch): ApiJson<projects::ProjectPatch>,
) -> ApiResult<Response> {
    if patch.touches_repo() {
        if !actor.is_owner() {
            return Err(StoreError::from(Rejection::Forbidden(
                "only the owner can change the repository settings of a project".into(),
            ))
            .into());
        }
        check_repository_patch(&store, &key, &mut patch).await?;
    }
    idem::json(&store, StatusCode::OK, move |tx| {
        let project = projects::update_project(tx, now_millis(), &actor, &key, patch)?;
        Ok(project_view(&project, &actor))
    })
    .await
}

// ---- columns ----

#[derive(Deserialize)]
struct ColumnFilter {
    state_type: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewColumnBody {
    name: String,
    state_type: StateType,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OrderBody {
    ids: Vec<i64>,
}

async fn list_columns(
    State(store): State<Store>,
    Path(key): Path<String>,
    Query(filter): Query<ColumnFilter>,
) -> ApiResult<Response> {
    let state_type = filter
        .state_type
        .as_deref()
        .map(parse_state_type)
        .transpose()?;
    let columns = store
        .read(move |c| match state_type {
            Some(state_type) => projects::columns_by_state_type(c, &key, state_type),
            None => projects::list_columns(c, &key),
        })
        .await?;
    Ok(Json(columns).into_response())
}

async fn create_column(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<NewColumnBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        projects::create_column(tx, now_millis(), &actor, &key, &body.name, body.state_type)
    })
    .await
}

async fn rename_column(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<NameBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        projects::rename_column(tx, now_millis(), &actor, &key, id, &body.name)
    })
    .await
}

async fn reorder_columns(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<OrderBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        projects::reorder_columns(tx, now_millis(), &actor, &key, &body.ids)
    })
    .await
}

async fn delete_column(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        projects::delete_column(tx, now_millis(), &actor, &key, id)
    })
    .await
}

// ---- issue types ----

async fn list_issue_types(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let types = store
        .read(move |c| projects::list_issue_types(c, &key))
        .await?;
    Ok(Json(types).into_response())
}

async fn create_issue_type(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<NameBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        projects::create_issue_type(tx, now_millis(), &actor, &key, &body.name)
    })
    .await
}

async fn rename_issue_type(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<NameBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        projects::rename_issue_type(tx, now_millis(), &actor, &key, id, &body.name)
    })
    .await
}

async fn delete_issue_type(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        projects::delete_issue_type(tx, now_millis(), &actor, &key, id)
    })
    .await
}

// ---- labels ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewLabelBody {
    name: String,
    color: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LabelPatch {
    name: Option<String>,
    color: Option<String>,
}

async fn list_labels(State(store): State<Store>, Path(key): Path<String>) -> ApiResult<Response> {
    let labels = store.read(move |c| projects::list_labels(c, &key)).await?;
    Ok(Json(labels).into_response())
}

async fn create_label(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<NewLabelBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        let color = body.color.as_deref().unwrap_or(DEFAULT_LABEL_COLOR);
        projects::create_label(tx, now_millis(), &actor, &key, &body.name, color)
    })
    .await
}

async fn update_label(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<LabelPatch>,
) -> ApiResult<Response> {
    if body.name.is_none() && body.color.is_none() {
        return Err(
            StoreError::from(Rejection::Invalid("give a name, a color or both".into())).into(),
        );
    }
    // One transaction, so a bad color does not leave the rename behind.
    idem::json(&store, StatusCode::OK, move |tx| {
        let now = now_millis();
        let mut label = None;
        if let Some(name) = &body.name {
            label = Some(projects::rename_label(tx, now, &actor, &key, id, name)?);
        }
        if let Some(color) = &body.color {
            label = Some(projects::recolor_label(tx, now, &actor, &key, id, color)?);
        }
        label.ok_or_else(|| StoreError::from(Rejection::NotFound("label".into())))
    })
    .await
}

async fn delete_label(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        projects::delete_label(tx, now_millis(), &actor, &key, id)
    })
    .await
}

// ---- issues ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IssueQuery {
    column_id: Option<i64>,
    state_type: Option<String>,
    label_id: Option<i64>,
    assignee_id: Option<i64>,
    context_id: Option<i64>,
    /// An issue number, or `none` for top-level issues.
    parent: Option<String>,
    include_archived: Option<bool>,
    archived_only: Option<bool>,
    limit: Option<i64>,
    offset: Option<i64>,
}

impl IssueQuery {
    fn into_filter(self) -> Result<IssueFilter, ApiError> {
        let parent = match self.parent.as_deref() {
            None => None,
            Some("none") => Some(ParentFilter::None),
            Some(text) => Some(ParentFilter::Number(text.parse().map_err(|_| {
                invalid(format!(
                    "parent must be an issue number or none, not {text}"
                ))
            })?)),
        };
        Ok(IssueFilter {
            column_id: self.column_id,
            state_type: self
                .state_type
                .as_deref()
                .map(parse_state_type)
                .transpose()?,
            label_id: self.label_id,
            assignee_id: self.assignee_id,
            context_id: self.context_id,
            parent,
            include_archived: self.include_archived.unwrap_or(false),
            archived_only: self.archived_only.unwrap_or(false),
            limit: self.limit,
            offset: self.offset,
        })
    }
}

async fn list_issues(
    State(store): State<Store>,
    Path(key): Path<String>,
    ApiQuery(query): ApiQuery<IssueQuery>,
) -> ApiResult<Response> {
    let filter = query.into_filter()?;
    let list = store
        .read(move |c| issues::list_issues(c, &key, &filter))
        .await?;
    Ok(Json(list).into_response())
}

async fn list_project_contexts(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let contexts = store
        .read(move |c| aurora_store::project_contexts::list(c, &key))
        .await?;
    Ok(Json(contexts).into_response())
}

async fn create_project_context(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<aurora_store::project_contexts::ContextInput>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        aurora_store::project_contexts::save(tx, now_millis(), &actor, &key, None, body)
    })
    .await
}

async fn import_project_context(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<aurora_store::project_contexts::LegacyImport>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        aurora_store::project_contexts::import_legacy(tx, now_millis(), &actor, &key, body)
    })
    .await
}

async fn update_project_context(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<aurora_store::project_contexts::ContextInput>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::project_contexts::save(tx, now_millis(), &actor, &key, Some(id), body)
    })
    .await
}

async fn list_area_versions(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let versions = store
        .read(move |c| aurora_store::area_versions::list(c, &actor, &key, id))
        .await?;
    Ok(Json(versions).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ApproveArea {
    /// The version of the instructions the person read.
    version: i64,
}

async fn approve_area_instructions(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<ApproveArea>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::area_versions::approve(tx, now_millis(), &actor, &key, id, body.version)
    })
    .await
}

async fn link_project_context(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id, agent)): Path<(String, i64, i64)>,
    ApiJson(body): ApiJson<aurora_store::project_contexts::LinkInput>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::project_contexts::set_link(tx, now_millis(), &actor, &key, id, agent, body)?;
        Ok(json!({"context_id": id, "agent_id": agent}))
    })
    .await
}

async fn create_issue(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<Assigning<NewIssue>>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        let assignee = body.assignee_id(tx)?;
        let mut new = body.rest;
        if let Some(assignee) = assignee {
            new.assignee_id = assignee;
        }
        issues::create_issue(tx, now_millis(), &actor, &key, new)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IdeaBody {
    title: String,
    description: Option<String>,
}

async fn add_idea(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<IdeaBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        plans::add_idea(
            tx,
            now_millis(),
            &actor,
            &key,
            &body.title,
            body.description,
        )
    })
    .await
}

async fn create_follow_up(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<aurora_store::follow_up::FollowUp>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        aurora_store::follow_up::create(tx, now_millis(), &actor, &key, number, body)
    })
    .await
}

async fn get_issue(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let (issue, validation) = store
        .read(move |c| {
            Ok((
                issues::get_issue(c, &key, number)?,
                aurora_store::validation_gate::for_issue(c, &key, number)?,
            ))
        })
        .await?;
    let mut body = serde_json::to_value(issue).map_err(StoreError::from)?;
    body["validation"] = serde_json::to_value(validation).map_err(StoreError::from)?;
    Ok(Json(body).into_response())
}

async fn update_issue(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<Assigning<IssuePatch>>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let assignee = body.assignee_id(tx)?;
        let mut patch = body.rest;
        if assignee.is_some() {
            patch.assignee_id = assignee;
        }
        issues::update_issue(tx, now_millis(), &actor, &key, number, patch)
    })
    .await
}

/// The body of a move: where to put the card, and, for a card that needs a
/// person to confirm it, what that person should look at.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MoveBody {
    column_id: i64,
    before: Option<i64>,
    after: Option<i64>,
    position: Option<f64>,
    note: Option<String>,
    skip_reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequiredBody {
    required: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmBody {
    column_id: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SendBackBody {
    reason: String,
}

async fn get_confirmation(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let state = store
        .read(move |c| aurora_store::confirmation::get_confirmation(c, &key, number))
        .await?;
    Ok(Json(state).into_response())
}

async fn set_confirmation(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<RequiredBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::confirmation::set_required(
            tx,
            now_millis(),
            &actor,
            &key,
            number,
            body.required,
        )
    })
    .await
}

async fn confirm_issue(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<ConfirmBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::confirmation::confirm(tx, now_millis(), &actor, &key, number, body.column_id)
    })
    .await
}

async fn send_back_issue(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<SendBackBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::confirmation::send_back(tx, now_millis(), &actor, &key, number, &body.reason)
    })
    .await
}

async fn move_issue(
    State(store): State<Store>,
    Extension(checks): Extension<Checks>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<MoveBody>,
) -> ApiResult<Response> {
    let card = completion::Card {
        project: key,
        number,
        target: MoveTarget {
            column_id: body.column_id,
            before: body.before,
            after: body.after,
            position: body.position,
            skip_reason: body.skip_reason,
        },
        note: body.note,
    };
    let render = |detail: &issues::IssueDetail| Ok(serde_json::to_string(detail)?);
    let run =
        completion::move_issue(&store, &checks, actor, card, idem::request_key(), render).await?;
    aurora_store::failpoints::hit(aurora_store::failpoints::Point::AfterCommitBeforeResponse);
    Ok(idem::respond(run))
}

// ---- intake gate ----

async fn get_intake(State(store): State<Store>, Path(key): Path<String>) -> ApiResult<Response> {
    let settings = store
        .read(move |c| aurora_store::intake::get_settings(c, &key))
        .await?;
    Ok(Json(settings).into_response())
}

async fn update_intake(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<aurora_store::intake::SettingsPatch>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::intake::set_settings(tx, now_millis(), &actor, &key, body)
    })
    .await
}

async fn mark_readiness(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<aurora_store::intake::MarkPatch>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::intake::mark(tx, now_millis(), &actor, &key, number, body)
    })
    .await
}

async fn triage_issue(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<aurora_store::triage::Triage>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::triage::apply(tx, now_millis(), &actor, &key, number, body)
    })
    .await
}

// ---- removal gate ----

async fn get_removal(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let request = store
        .read(move |c| aurora_store::removal::get_request(c, &key, number))
        .await?;
    Ok(Json(json!({ "request": request })).into_response())
}

async fn step_removal(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Extension(runner): Extension<Option<crate::runner::Runner>>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<aurora_store::removal::Step>,
) -> ApiResult<Response> {
    let stopped = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let found = stopped.clone();
    let user = actor.user_id;
    let response = idem::json(&store, StatusCode::OK, move |tx| {
        let request = aurora_store::removal::apply(tx, now_millis(), &actor, &key, number, body)?;
        *found
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = request.stopped_runs.clone();
        Ok(request)
    })
    .await?;
    let stopped = std::mem::take(&mut *stopped.lock().unwrap_or_else(|p| p.into_inner()));
    if let (Some(runner), false) = (runner, stopped.is_empty()) {
        // Canceled in the committed transaction; the processes end now.
        runner.wake();
        for run in stopped {
            runner.stop_process(run, Some(user)).await;
        }
    }
    Ok(response)
}

// ---- completion policy ----

async fn get_completion_policy(
    State(store): State<Store>,
    Extension(reader): Extension<Principal>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let policy = store
        .read(move |c| aurora_store::completion::get_policy(c, &key))
        .await?;
    Ok(if reader.role == Role::Agent {
        Json(policy.for_agents()).into_response()
    } else {
        Json(policy).into_response()
    })
}

async fn update_completion_policy(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<aurora_store::completion::PolicyPatch>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::completion::set_policy(tx, now_millis(), &actor, &key, body)
    })
    .await
}

async fn archive_issue(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        issues::archive_issue(tx, now_millis(), &actor, &key, number)
    })
    .await
}

async fn unarchive_issue(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        issues::unarchive_issue(tx, now_millis(), &actor, &key, number)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ActivityQuery {
    limit: Option<i64>,
}

/// The newest events about one issue, oldest first.
async fn issue_events(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
    ApiQuery(query): ApiQuery<ActivityQuery>,
) -> ApiResult<Response> {
    let list = store
        .read(move |c| {
            let detail = issues::get_issue(c, &key, number)?;
            events::entity_events(c, "issue", detail.issue.id, query.limit.unwrap_or(50))
        })
        .await?;
    Ok(Json(json!({ "events": list })).into_response())
}

/// The task's change with its revisions (`null` when it has none), the
/// newest attempt to integrate it (`null` when none) and whether the project
/// allows integration.
async fn issue_change(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let view = store.read(move |c| change_view(c, &key, number)).await?;
    Ok(Json(view).into_response())
}

/// `{change, integration, integration_allowed}`, as `GET .../change` and the
/// MCP tool `get_change` answer.
pub(crate) fn change_view(
    conn: &aurora_store::rusqlite::Connection,
    key: &str,
    number: i64,
) -> Result<serde_json::Value, StoreError> {
    use aurora_store::integration;
    let project = projects::get_project(conn, key)?;
    let change = aurora_store::changes::for_issue(conn, key, number)?;
    let latest = match &change {
        Some(change) => integration::latest(conn, change.id)?,
        None => None,
    };
    Ok(json!({
        "change": change,
        "integration": latest,
        "integration_allowed": integration::allowed(conn, project.id)?,
    }))
}

/// The answer to a request to integrate, as the API sends it: `200` with
/// `{integration}` once integrated or stopped at a conflict, `409` with
/// `{error, blocks}` when a gate blocks it (kept under the request id), `503`
/// with `{error, integration}` when the provider failed (not kept, so the
/// same request id tries again).
pub(crate) fn integration_reply(
    answer: &gitwork::integrate::Answer,
) -> Result<aurora_store::request_log::Reply, StoreError> {
    use aurora_store::integration::AttemptState;
    use aurora_store::request_log::Reply;
    use gitwork::integrate::Answer;
    Ok(match answer {
        Answer::Blocked(blocks) => {
            let reason = blocks
                .iter()
                .map(|b| b.block.reason.as_str())
                .collect::<Vec<_>>()
                .join("; ");
            Reply::kept(
                StatusCode::CONFLICT.as_u16(),
                json!({ "error": reason, "blocks": blocks }).to_string(),
            )
        }
        Answer::Recorded(attempt) if attempt.state == AttemptState::Failed => Reply::new(
            StatusCode::SERVICE_UNAVAILABLE.as_u16(),
            json!({
                "error": attempt.message.as_deref().unwrap_or("the integration failed"),
                "integration": attempt,
            })
            .to_string(),
        ),
        Answer::Recorded(attempt) => Reply::new(
            StatusCode::OK.as_u16(),
            json!({ "integration": attempt }).to_string(),
        ),
    })
}

/// Integrates the task's change into the project's base branch: for a person
/// or a coordinator agent, under a request id (`Idempotency-Key`, required).
async fn integrate_change(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let Some(request) = idem::request_key() else {
        return Err(invalid(
            "integrating needs a request id: send the Idempotency-Key header".into(),
        ));
    };
    let run = gitwork::integrate::integrate_logged(
        &store,
        &Git::system(),
        actor,
        &key,
        number,
        request,
        integration_reply,
    )
    .await?;
    aurora_store::failpoints::hit(aurora_store::failpoints::Point::AfterCommitBeforeResponse);
    Ok(idem::respond(run))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IntegrationSetting {
    allowed: bool,
}

/// Whether the project allows integration: `{allowed}`.
async fn get_integration_setting(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let allowed = store
        .read(move |c| {
            let project = projects::get_project(c, &key)?;
            aurora_store::integration::allowed(c, project.id)
        })
        .await?;
    Ok(Json(json!({ "allowed": allowed })).into_response())
}

/// Turns "allow integration" on or off (the owner only); answers `{allowed}`.
async fn put_integration_setting(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<IntegrationSetting>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::integration::set_allowed(tx, now_millis(), &actor, &key, body.allowed)?;
        Ok(json!({ "allowed": body.allowed }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CycleRequirement {
    required: bool,
}

/// Whether agents start only cards of the project's open cycle: `{required}`.
async fn get_cycle_requirement(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let required = store
        .read(move |c| {
            let project = projects::get_project(c, &key)?;
            aurora_store::cycles::required(c, project.id)
        })
        .await?;
    Ok(Json(json!({ "required": required })).into_response())
}

/// Turns that requirement on or off (the owner only); answers `{required}`.
async fn put_cycle_requirement(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<CycleRequirement>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::cycles::set_required(tx, now_millis(), &actor, &key, body.required)?;
        Ok(json!({ "required": body.required }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AgentApprovalsSetting {
    counts: bool,
}

/// Whether an agent's approval counts in the project: `{counts}`.
async fn get_agent_approvals_setting(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let counts = store
        .read(move |c| {
            let project = projects::get_project(c, &key)?;
            aurora_store::reviews::agent_approvals_count(c, project.id)
        })
        .await?;
    Ok(Json(json!({ "counts": counts })).into_response())
}

/// Turns "agent approvals count" on or off (the owner only); answers `{counts}`.
async fn put_agent_approvals_setting(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<AgentApprovalsSetting>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::reviews::set_agent_approvals_count(
            tx,
            now_millis(),
            &actor,
            &key,
            body.counts,
        )?;
        Ok(json!({ "counts": body.counts }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewRequirement {
    required: bool,
}

/// Whether integration needs an approved revision in the project: `{required}`.
async fn get_review_requirement(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let required = store
        .read(move |c| {
            let project = projects::get_project(c, &key)?;
            aurora_store::review_gate::required(c, project.id)
        })
        .await?;
    Ok(Json(json!({ "required": required })).into_response())
}

/// Turns "require review before integration" on or off (the owner only);
/// answers `{required}`.
async fn put_review_requirement(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<ReviewRequirement>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::review_gate::set_required(tx, now_millis(), &actor, &key, body.required)?;
        Ok(json!({ "required": body.required }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewOverride {
    reason: String,
}

/// The owner lets the change's newest revision be integrated without an
/// approval, with a reason: `{overridden}` (`false` when it was already).
async fn override_review(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<ReviewOverride>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let done = aurora_store::review_gate::override_review(
            tx,
            now_millis(),
            &actor,
            &key,
            number,
            &body.reason,
        )?;
        Ok(json!({ "overridden": done }))
    })
    .await
}

/// Whether integration needs passed validation in the project: `{required}`.
async fn get_validation_requirement(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let required = store
        .read(move |c| {
            let project = projects::get_project(c, &key)?;
            aurora_store::validation_gate::required(c, project.id)
        })
        .await?;
    Ok(Json(json!({ "required": required })).into_response())
}

/// Turns "validation required before integration" on or off (the owner only);
/// answers `{required}`.
async fn put_validation_requirement(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<ReviewRequirement>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        aurora_store::validation_gate::set_required(tx, now_millis(), &actor, &key, body.required)?;
        Ok(json!({ "required": body.required }))
    })
    .await
}

/// The owner lets the change's newest revision be integrated without passed
/// validation, with a reason: `{overridden}` (`false` when it was already).
async fn override_validation(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<ReviewOverride>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let done = aurora_store::validation_gate::override_validation(
            tx,
            now_millis(),
            &actor,
            &key,
            number,
            &body.reason,
        )?;
        Ok(json!({ "overridden": done }))
    })
    .await
}

/// The paths any context may change: `{paths}`.
async fn get_shared_paths(
    State(store): State<Store>,
    Path(key): Path<String>,
) -> ApiResult<Response> {
    let paths = store
        .read(move |c| {
            let project = projects::get_project(c, &key)?;
            aurora_store::write_limit::shared_paths(c, project.id)
        })
        .await?;
    Ok(Json(json!({ "paths": paths })).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SharedPaths {
    paths: Vec<String>,
}

/// Replaces the shared paths (the owner only); answers `{paths}`.
async fn put_shared_paths(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<SharedPaths>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let paths = aurora_store::write_limit::set_shared_paths(
            tx,
            now_millis(),
            &actor,
            &key,
            &body.paths,
        )?;
        Ok(json!({ "paths": paths }))
    })
    .await
}

/// The owner allows the newest revision despite files outside its context's
/// paths, with a reason: `{overridden}` (`false` when it was already).
async fn override_paths(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<ReviewOverride>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let done = aurora_store::write_limit::override_paths(
            tx,
            now_millis(),
            &actor,
            &key,
            number,
            &body.reason,
        )?;
        Ok(json!({ "overridden": done }))
    })
    .await
}

/// The reviews of the task's change, oldest first: `{reviews}`.
async fn list_reviews(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let reviews = store
        .read(move |c| aurora_store::reviews::for_issue(c, &key, number))
        .await?;
    Ok(Json(json!({ "reviews": reviews })).into_response())
}

/// One review of the task's change: `{review}`.
async fn get_review(
    State(store): State<Store>,
    Path((key, number, review)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    let review = store
        .read(move |c| aurora_store::reviews::get(c, &key, number, review))
        .await?;
    Ok(Json(json!({ "review": review })).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenReview {
    revision: Option<String>,
}

/// Opens the review of the newest revision of the task's change (or answers
/// the one it has): `{review}`.
async fn open_review(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<OpenReview>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let review = aurora_store::reviews::open(
            tx,
            now_millis(),
            &actor,
            &key,
            number,
            body.revision.as_deref(),
        )?;
        Ok(json!({ "review": review }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReviewerRequest {
    user_id: i64,
}

/// Asks a person or an agent to review: `{review}`.
async fn request_reviewer(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number, review)): Path<(String, i64, i64)>,
    ApiJson(body): ApiJson<ReviewerRequest>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let review = aurora_store::reviews::request_reviewer(
            tx,
            now_millis(),
            &actor,
            &key,
            number,
            review,
            body.user_id,
        )?;
        Ok(json!({ "review": review }))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionBody {
    decision: aurora_store::reviews::Verdict,
    note: Option<String>,
}

/// Records the caller's decision on a review: `{review, decision_id}`.
async fn decide_review(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number, review)): Path<(String, i64, i64)>,
    ApiJson(body): ApiJson<DecisionBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let (review, decision_id) = aurora_store::reviews::decide(
            tx,
            now_millis(),
            &actor,
            &key,
            number,
            review,
            body.decision,
            body.note.as_deref(),
        )?;
        Ok(json!({ "review": review, "decision_id": decision_id }))
    })
    .await
}

/// The threads of a review, oldest first, and how many are open:
/// `{threads, open}`.
async fn list_review_comments(
    State(store): State<Store>,
    Path((key, number, review)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    let threads = store
        .read(move |c| aurora_store::review_comments::threads(c, &key, number, review))
        .await?;
    let open = aurora_store::review_comments::open_count(&threads);
    Ok(Json(json!({ "threads": threads, "open": open })).into_response())
}

/// Adds a general or line comment to a review, or a reply: `{thread}`.
async fn add_review_comment(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number, review)): Path<(String, i64, i64)>,
    ApiJson(body): ApiJson<aurora_store::review_comments::NewReviewComment>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        let thread = aurora_store::review_comments::add(
            tx,
            now_millis(),
            &actor,
            &key,
            number,
            review,
            body,
        )?;
        Ok(json!({ "thread": thread }))
    })
    .await
}

/// Replaces the body of the caller's own comment on a review: `{thread}`.
async fn edit_review_comment(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number, review, comment)): Path<(String, i64, i64, i64)>,
    ApiJson(body): ApiJson<CommentBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let thread = aurora_store::review_comments::edit(
            tx,
            now_millis(),
            &actor,
            &key,
            number,
            review,
            comment,
            &body.body,
        )?;
        Ok(json!({ "thread": thread }))
    })
    .await
}

async fn set_thread_resolved(
    store: Store,
    actor: Principal,
    (key, number, review, comment): (String, i64, i64, i64),
    resolved: bool,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let thread = aurora_store::review_comments::set_resolved(
            tx,
            now_millis(),
            &actor,
            &key,
            number,
            review,
            comment,
            resolved,
        )?;
        Ok(json!({ "thread": thread }))
    })
    .await
}

/// Resolves the thread a comment of the review is in: `{thread}`.
async fn resolve_review_thread(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(path): Path<(String, i64, i64, i64)>,
) -> ApiResult<Response> {
    set_thread_resolved(store, actor, path, true).await
}

/// Reopens the thread a comment of the review is in: `{thread}`.
async fn reopen_review_thread(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(path): Path<(String, i64, i64, i64)>,
) -> ApiResult<Response> {
    set_thread_resolved(store, actor, path, false).await
}

impl From<gitwork::diff::DiffError> for ApiError {
    fn from(err: gitwork::diff::DiffError) -> Self {
        use gitwork::diff::DiffError;
        let err = match err {
            DiffError::Store(store) => return ApiError::from(store),
            other => other,
        };
        let status = match &err {
            DiffError::Store(_) => StatusCode::INTERNAL_SERVER_ERROR,
            DiffError::NoChange => StatusCode::NOT_FOUND,
            DiffError::UnknownRevision(_) => StatusCode::UNPROCESSABLE_ENTITY,
            DiffError::NoBase | DiffError::NoRepository | DiffError::Unavailable(_) => {
                StatusCode::CONFLICT
            }
            DiffError::Failed(_) => StatusCode::SERVICE_UNAVAILABLE,
        };
        ApiError::new(status, err.message())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeFilesQuery {
    revision: Option<String>,
}

/// The files a revision of the task's change changed against its run's
/// base (the newest revision when none is named), with lines added and
/// removed.
async fn issue_change_files(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
    ApiQuery(query): ApiQuery<ChangeFilesQuery>,
) -> ApiResult<Response> {
    let loaded = gitwork::diff::load(&store, &key, number).await?;
    let files = loaded.files(query.revision.as_deref()).await?;
    Ok(Json(json!({ "files": files })).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChangeDiffQuery {
    from: Option<String>,
    to: Option<String>,
}

/// The diff between two revisions of the task's change: `from` a revision
/// or `base` (the default, the base of `to`'s run), `to` a revision (the
/// newest by default).
async fn issue_change_diff(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
    ApiQuery(query): ApiQuery<ChangeDiffQuery>,
) -> ApiResult<Response> {
    let loaded = gitwork::diff::load(&store, &key, number).await?;
    let diff = loaded
        .between(query.from.as_deref(), query.to.as_deref())
        .await?;
    Ok(Json(json!({ "diff": diff })).into_response())
}

// ---- links ----

/// The other issue: a number in this project, or `KEY-n` (which must name this project).
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum LinkTarget {
    Number(i64),
    Identifier(String),
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum LinkDirection {
    /// This issue blocks `to`.
    Blocks,
    /// `to` blocks this issue.
    BlockedBy,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewLinkBody {
    kind: LinkKind,
    to: LinkTarget,
    direction: Option<LinkDirection>,
}

impl LinkTarget {
    pub(crate) fn number_in(self, key: &str) -> Result<i64, ApiError> {
        match self {
            LinkTarget::Number(number) => Ok(number),
            LinkTarget::Identifier(text) => {
                let (other, number) = text
                    .rsplit_once('-')
                    .and_then(|(k, n)| Some((k, n.parse::<i64>().ok()?)))
                    .ok_or_else(|| {
                        invalid(format!("to must be an issue number or KEY-n, not {text}"))
                    })?;
                if other == key {
                    Ok(number)
                } else {
                    Err(invalid(format!(
                        "links must connect issues of the same project; {text} is not in {key}"
                    )))
                }
            }
        }
    }
}

async fn list_links(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let found = store
        .read(move |c| links::list_links(c, &key, number))
        .await?;
    Ok(Json(found).into_response())
}

async fn add_link(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<NewLinkBody>,
) -> ApiResult<Response> {
    let to = body.to.number_in(&key)?;
    let blocked_by = matches!(body.direction, Some(LinkDirection::BlockedBy));
    if blocked_by && body.kind != LinkKind::Blocks {
        return Err(invalid(
            "direction blocked_by only applies to kind blocks".into(),
        ));
    }
    idem::json(&store, StatusCode::CREATED, move |tx| {
        let now = now_millis();
        if blocked_by {
            links::add_blocker(tx, now, &actor, &key, number, to)
        } else {
            links::add_link(tx, now, &actor, &key, number, to, body.kind)
        }
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GraphQuery {
    initiative: Option<i64>,
    open: Option<bool>,
    q: Option<String>,
}

async fn dependency_graph(
    State(store): State<Store>,
    Path(key): Path<String>,
    ApiQuery(query): ApiQuery<GraphQuery>,
) -> ApiResult<Response> {
    let filter = GraphFilter {
        initiative: query.initiative,
        open_only: query.open.unwrap_or(false),
        text: query.q.filter(|text| !text.trim().is_empty()),
    };
    let graph = store
        .read(move |c| graph::dependency_graph(c, &key, &filter))
        .await?;
    Ok(Json(graph).into_response())
}

async fn remove_link(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        links::remove_link(tx, now_millis(), &actor, &key, id)
    })
    .await
}

// ---- comments ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CommentBody {
    body: String,
}

async fn list_comments(
    State(store): State<Store>,
    Path((key, number)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let found = store
        .read(move |c| comments::list_comments(c, &key, number))
        .await?;
    Ok(Json(found).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CandidateQuery {
    #[serde(default)]
    q: String,
}

/// For the suggestion list of the pages, so only a signed-in person gets it:
/// no key of any kind learns names here.
async fn mention_candidates(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Extension(via): Extension<auth::Via>,
    Path(key): Path<String>,
    ApiQuery(query): ApiQuery<CandidateQuery>,
) -> ApiResult<Response> {
    if via != auth::Via::Session || actor.role == Role::Agent {
        return Err(
            StoreError::from(Rejection::Forbidden("only a signed-in person".into())).into(),
        );
    }
    let found = store
        .read(move |c| comments::mention_candidates(c, &key, &query.q))
        .await?;
    Ok(Json(found).into_response())
}

async fn add_comment(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<NewComment>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        comments::add_comment(tx, now_millis(), &actor, &key, number, body)
    })
    .await
}

async fn get_comment(
    State(store): State<Store>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let comment = store
        .read(move |c| comments::get_comment(c, &key, id))
        .await?;
    Ok(Json(comment).into_response())
}

async fn edit_comment(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<CommentBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        comments::edit_comment(tx, now_millis(), &actor, &key, id, &body.body)
    })
    .await
}

async fn delete_comment(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        comments::delete_comment(tx, now_millis(), &actor, &key, id)
    })
    .await
}

// ---- cycles ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CycleQuery {
    state: Option<String>,
}

async fn list_cycles(
    State(store): State<Store>,
    Path(key): Path<String>,
    ApiQuery(query): ApiQuery<CycleQuery>,
) -> ApiResult<Response> {
    let state = query
        .state
        .as_deref()
        .map(|text| {
            CycleState::parse(text).ok_or_else(|| {
                invalid(format!(
                    "unknown state {text}; use planned, open, paused or closed"
                ))
            })
        })
        .transpose()?;
    let list = store
        .read(move |c| cycles::list_cycles(c, &key, state))
        .await?;
    Ok(Json(list).into_response())
}

async fn create_cycle(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<NewCycle>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        cycles::create_cycle(tx, now_millis(), &actor, &key, body)
    })
    .await
}

async fn get_cycle(
    State(store): State<Store>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let cycle = store.read(move |c| cycles::get_cycle(c, &key, id)).await?;
    Ok(Json(cycle).into_response())
}

async fn update_cycle(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<CyclePatch>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        cycles::update_cycle(tx, now_millis(), &actor, &key, id, body)
    })
    .await
}

/// What keeps the cycle from opening, without opening it.
async fn check_cycle(
    State(store): State<Store>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let check = store.read(move |c| cycle_check::check(c, &key, id)).await?;
    Ok(Json(check).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CycleStateBody {
    state: CycleState,
}

async fn set_cycle_state(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<CycleStateBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        cycles::set_cycle_state(tx, now_millis(), &actor, &key, id, body.state)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CardCycleBody {
    // Required, so an empty body does not take the card out.
    #[serde(deserialize_with = "Option::deserialize")]
    cycle_id: Option<i64>,
}

async fn set_card_cycle(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, number)): Path<(String, i64)>,
    ApiJson(body): ApiJson<CardCycleBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        cycles::set_card_cycle(tx, now_millis(), &actor, &key, number, body.cycle_id)
    })
    .await
}

// ---- initiatives ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InitiativeQuery {
    status: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InitiativeIssuesQuery {
    limit: Option<i64>,
    offset: Option<i64>,
}

async fn list_initiatives(
    State(store): State<Store>,
    Path(key): Path<String>,
    ApiQuery(query): ApiQuery<InitiativeQuery>,
) -> ApiResult<Response> {
    let status = query
        .status
        .as_deref()
        .map(|text| {
            InitiativeStatus::parse(text).ok_or_else(|| {
                invalid(format!(
                    "unknown status {text}; use proposed, planned, active, paused, completed or \
                     canceled"
                ))
            })
        })
        .transpose()?;
    let list = store
        .read(move |c| initiatives::list_initiatives(c, now_millis(), &key, status))
        .await?;
    Ok(Json(list).into_response())
}

async fn create_initiative(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<NewInitiative>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        initiatives::create_initiative(tx, now_millis(), &actor, &key, body)
    })
    .await
}

async fn get_initiative(
    State(store): State<Store>,
    Path((key, id)): Path<(String, i64)>,
    ApiQuery(query): ApiQuery<InitiativeIssuesQuery>,
) -> ApiResult<Response> {
    let detail = store
        .read(move |c| {
            initiatives::get_initiative(c, now_millis(), &key, id, query.limit, query.offset)
        })
        .await?;
    Ok(Json(detail).into_response())
}

async fn update_initiative(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<InitiativePatch>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        initiatives::update_initiative(tx, now_millis(), &actor, &key, id, body)
    })
    .await
}

async fn delete_initiative(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        initiatives::delete_initiative(tx, now_millis(), &actor, &key, id)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InitiativeApproval {
    version: Option<i64>,
}

async fn approve_initiative(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<InitiativeApproval>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let now = now_millis();
        initiative_content::approve_initiative(tx, now, &actor, &key, id, body.version)
    })
    .await
}

async fn add_initiative_requirement(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<NewRequirement>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        initiative_content::add_requirement(tx, now_millis(), &actor, &key, id, body)
    })
    .await
}

async fn update_initiative_requirement(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id, requirement)): Path<(String, i64, i64)>,
    ApiJson(body): ApiJson<RequirementPatch>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let now = now_millis();
        initiative_content::update_requirement(tx, now, &actor, &key, id, requirement, body)
    })
    .await
}

async fn remove_initiative_requirement(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id, requirement)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        initiative_content::remove_requirement(tx, now_millis(), &actor, &key, id, requirement)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RequirementMove {
    direction: MoveDirection,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MoveDirection {
    Up,
    Down,
}

async fn move_initiative_requirement(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id, requirement)): Path<(String, i64, i64)>,
    ApiJson(body): ApiJson<RequirementMove>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        let now = now_millis();
        let up = matches!(body.direction, MoveDirection::Up);
        initiative_content::move_requirement(tx, now, &actor, &key, id, requirement, up)
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewInitiativeLink {
    kind: InitiativeLinkKind,
    to: i64,
}

async fn add_initiative_link(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<NewInitiativeLink>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        let now = now_millis();
        initiative_content::add_link(tx, now, &actor, &key, id, body.kind, body.to)
    })
    .await
}

async fn remove_initiative_link(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id, link)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        initiative_content::remove_link(tx, now_millis(), &actor, &key, id, link)
    })
    .await
}

// ---- documents ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentQuery {
    include_archived: Option<bool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RestoreBody {
    revision: i64,
    base_revision: Option<i64>,
}

/// Exactly one of the two.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DocumentLinkBody {
    issue: Option<i64>,
    initiative: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewBody {
    body: String,
}

async fn list_documents(
    State(store): State<Store>,
    Path(key): Path<String>,
    ApiQuery(query): ApiQuery<DocumentQuery>,
) -> ApiResult<Response> {
    let include_archived = query.include_archived.unwrap_or(false);
    let list = store
        .read(move |c| documents::list_documents(c, &key, include_archived))
        .await?;
    Ok(Json(list).into_response())
}

async fn create_document(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<NewDocument>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::CREATED, move |tx| {
        documents::create_document(tx, now_millis(), &actor, &key, body)
    })
    .await
}

async fn get_document(
    State(store): State<Store>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let document = store
        .read(move |c| documents::get_document(c, &key, id))
        .await?;
    Ok(Json(document).into_response())
}

async fn update_document(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<DocumentPatch>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        documents::update_document(tx, now_millis(), &actor, &key, id, body)
    })
    .await
}

async fn move_document(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<DocumentMove>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        documents::move_document(tx, now_millis(), &actor, &key, id, body)
    })
    .await
}

async fn archive_document(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        documents::archive_document(tx, now_millis(), &actor, &key, id)
    })
    .await
}

async fn unarchive_document(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        documents::unarchive_document(tx, now_millis(), &actor, &key, id)
    })
    .await
}

async fn list_revisions(
    State(store): State<Store>,
    Path((key, id)): Path<(String, i64)>,
) -> ApiResult<Response> {
    let list = store
        .read(move |c| documents::list_revisions(c, &key, id))
        .await?;
    Ok(Json(list).into_response())
}

async fn get_revision(
    State(store): State<Store>,
    Path((key, id, number)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    let revision = store
        .read(move |c| documents::get_revision(c, &key, id, number))
        .await?;
    Ok(Json(revision).into_response())
}

async fn restore_revision(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<RestoreBody>,
) -> ApiResult<Response> {
    idem::json(&store, StatusCode::OK, move |tx| {
        documents::restore_revision(
            tx,
            now_millis(),
            &actor,
            &key,
            id,
            body.revision,
            body.base_revision,
        )
    })
    .await
}

async fn add_document_link(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id)): Path<(String, i64)>,
    ApiJson(body): ApiJson<DocumentLinkBody>,
) -> ApiResult<Response> {
    let target = match (body.issue, body.initiative) {
        (Some(number), None) => DocumentTarget::Issue(number),
        (None, Some(initiative)) => DocumentTarget::Initiative(initiative),
        _ => return Err(invalid("give exactly one of issue and initiative".into())),
    };
    idem::json(&store, StatusCode::CREATED, move |tx| {
        documents::add_link(tx, now_millis(), &actor, &key, id, target)
    })
    .await
}

async fn remove_document_link(
    State(store): State<Store>,
    Extension(actor): Extension<Principal>,
    Path((key, id, link_id)): Path<(String, i64, i64)>,
) -> ApiResult<Response> {
    idem::empty(&store, move |tx| {
        documents::remove_link(tx, now_millis(), &actor, &key, id, link_id)
    })
    .await
}

/// The server-rendered HTML of a draft body, for the editor's Preview button;
/// the same renderer as the document page, so what is previewed is what is shown.
async fn preview_document(
    State(store): State<Store>,
    Path(key): Path<String>,
    ApiJson(body): ApiJson<PreviewBody>,
) -> ApiResult<Response> {
    store.read(move |c| projects::get_project(c, &key)).await?;
    if body.body.chars().count() > documents::MAX_BODY_CHARS {
        return Err(invalid(format!(
            "body must be at most {} characters",
            documents::MAX_BODY_CHARS
        )));
    }
    let html = markdown::render(&body.body).into_string();
    Ok(Json(json!({ "html": html })).into_response())
}

// ---- events and consumers ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EventQuery {
    after: Option<i64>,
    limit: Option<i64>,
    project: Option<String>,
    entity_kind: Option<String>,
    kind_prefix: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PollQuery {
    limit: Option<i64>,
    project: Option<String>,
    entity_kind: Option<String>,
    kind_prefix: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StartBody {
    start: StartAt,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum StartAt {
    Beginning,
    Latest,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AckBody {
    up_to: i64,
}

fn event_filter(
    project: Option<String>,
    entity_kind: Option<String>,
    kind_prefix: Option<String>,
) -> EventFilter {
    EventFilter {
        project,
        entity_kind,
        kind_prefix,
    }
}

async fn list_events(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    ApiQuery(query): ApiQuery<EventQuery>,
) -> ApiResult<Response> {
    if let Some(key) = &query.project {
        access.check_project(key)?;
    }
    let allowed: Option<Vec<String>> = access.allowed().map(<[String]>::to_vec);
    let filter = event_filter(query.project, query.entity_kind, query.kind_prefix);
    let list = store
        .read(move |c| {
            events::read_events_in(
                c,
                query.after.unwrap_or(0),
                query.limit,
                &filter,
                allowed.as_deref(),
            )
        })
        .await?;
    Ok(Json(json!({ "events": list })).into_response())
}

// ---- search ----

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchParams {
    q: Option<String>,
    project: Option<String>,
    /// Comma separated: `issue`, `comment`, `document`.
    kind: Option<String>,
    include_archived: Option<bool>,
    limit: Option<i64>,
    offset: Option<i64>,
}

async fn search_all(
    State(store): State<Store>,
    Extension(access): Extension<Access>,
    ApiQuery(params): ApiQuery<SearchParams>,
) -> ApiResult<Response> {
    if let Some(key) = &params.project {
        access.check_project(key)?;
    }
    let allowed: Option<Vec<String>> = access.allowed().map(<[String]>::to_vec);
    let kinds = params.kind.as_deref().map(Kind::parse_list).transpose()?;
    let query = SearchQuery {
        q: params.q.unwrap_or_default(),
        project: params.project,
        kinds,
        include_archived: params.include_archived.unwrap_or(false),
        limit: params.limit,
        offset: params.offset,
    };
    let echo = query.q.clone();
    let limit = query.limit.unwrap_or(search::DEFAULT_LIMIT);
    let offset = query.offset.unwrap_or(0);
    let results = store
        .read(move |c| search::search_in(c, &query, allowed.as_deref()))
        .await?;
    Ok(Json(json!({
        "query": echo,
        "total": results.total,
        "total_capped": results.total_capped,
        "limit": limit,
        "offset": offset,
        "hits": results.hits,
    }))
    .into_response())
}

async fn list_consumers(State(store): State<Store>) -> ApiResult<Response> {
    let consumers = store.read(events::list_consumers).await?;
    Ok(Json(consumers).into_response())
}

async fn register_consumer(
    State(store): State<Store>,
    Path(name): Path<String>,
    ApiJson(body): ApiJson<StartBody>,
) -> ApiResult<Response> {
    let start = match body.start {
        StartAt::Beginning => Start::Beginning,
        StartAt::Latest => Start::Latest,
    };
    idem::json_status(&store, move |tx| {
        let (cursor, is_new) = events::register_consumer(tx, now_millis(), &name, start)?;
        let status = if is_new {
            StatusCode::CREATED
        } else {
            StatusCode::OK
        };
        Ok((status, cursor))
    })
    .await
}

async fn delete_consumer(
    State(store): State<Store>,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    events::validate_name(&name)?;
    idem::empty(&store, move |tx| events::delete_consumer(tx, &name)).await
}

async fn poll_consumer(
    State(store): State<Store>,
    Path(name): Path<String>,
    ApiQuery(query): ApiQuery<PollQuery>,
) -> ApiResult<Response> {
    events::validate_name(&name)?;
    let filter = event_filter(query.project, query.entity_kind, query.kind_prefix);
    let (cursor, list) = store
        .read(move |c| {
            let cursor = events::get_cursor(c, &name)?;
            let list = events::read_events(c, cursor.last_event_id, query.limit, &filter)?;
            Ok((cursor, list))
        })
        .await?;
    if !list.is_empty() {
        aurora_store::failpoints::hit(aurora_store::failpoints::Point::BeforeEventDelivery);
    }
    Ok(Json(json!({ "consumer": cursor, "events": list })).into_response())
}

async fn ack_consumer(
    State(store): State<Store>,
    Path(name): Path<String>,
    ApiJson(body): ApiJson<AckBody>,
) -> ApiResult<Response> {
    events::validate_name(&name)?;
    idem::json(&store, StatusCode::OK, move |tx| {
        events::ack(tx, now_millis(), &name, body.up_to)
    })
    .await
}
