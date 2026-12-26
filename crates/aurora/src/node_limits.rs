//! What the key of a workflow node's run may call (see
//! `aurora_store::workflow_limits`). Every REST route and MCP tool is mapped to
//! the node rights it needs; whatever is not listed here is refused. The
//! agent's own permissions are checked as for any other of its keys, so this
//! only ever takes away.

use aurora_store::auth::Principal;
use aurora_store::workflow_limits::{self, RunLimits};
use aurora_store::{Store, StoreError, now_millis, workflow_engine};
use axum::http::Method;
use serde_json::Value;

/// What one call needs of the node.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Call {
    rights: Vec<&'static str>,
    /// The project the call names.
    project: Option<String>,
    reach: Reach,
    /// Written text: mentioning an agent in it starts a run, which is handing
    /// work on.
    texts: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Reach {
    /// Nothing about cards: a project's own set-up, or who the caller is.
    Setup,
    /// One card of the project.
    Card(i64),
    /// Anything that may show or change other cards.
    Wide,
}

impl Call {
    fn new(right: &'static str, project: Option<&str>, reach: Reach) -> Call {
        Call {
            rights: vec![right],
            project: project.map(str::to_string),
            reach,
            texts: Vec::new(),
        }
    }

    fn open() -> Call {
        Call {
            rights: Vec::new(),
            project: None,
            reach: Reach::Setup,
            texts: Vec::new(),
        }
    }

    fn and(mut self, right: &'static str) -> Call {
        if !self.rights.contains(&right) {
            self.rights.push(right);
        }
        self
    }

    fn writing(mut self, body: Option<&Value>, field: &str) -> Call {
        if let Some(text) = body.and_then(|b| b.get(field)).and_then(Value::as_str) {
            self.texts.push(text.to_string());
        }
        self
    }
}

fn given(body: Option<&Value>, field: &str) -> bool {
    body.and_then(|b| b.get(field))
        .is_some_and(|v| !v.is_null())
}

fn create_card(project: Option<&str>, body: Option<&Value>) -> Call {
    let call = Call::new("create_cards", project, Reach::Wide).writing(body, "description");
    // A follow-up asked of a `team` is assigned to it.
    if ["assignee_id", "assignee", "team"]
        .iter()
        .any(|field| given(body, field))
    {
        call.and("delegate")
    } else {
        call
    }
}

fn move_card(project: Option<&str>, number: i64, body: Option<&Value>) -> Call {
    let call = Call::new("move", project, Reach::Card(number)).writing(body, "note");
    if given(body, "note") {
        call.and("comment")
    } else {
        call
    }
}

/// Whether the body holds `allowed` fields only, and at least one of `needed`.
fn only(body: Option<&Value>, needed: &[&str], allowed: &[&str]) -> bool {
    body.and_then(Value::as_object).is_some_and(|fields| {
        fields
            .keys()
            .all(|k| needed.contains(&k.as_str()) || allowed.contains(&k.as_str()))
            && fields.keys().any(|k| needed.contains(&k.as_str()))
    })
}

/// `path` is percent-decoded and may carry the `/api/v1` prefix. `None`: no
/// node right allows the call.
pub(crate) fn rest_call(method: &Method, path: &str, body: Option<&Value>) -> Option<Call> {
    let path = path.strip_prefix("/api/v1").unwrap_or(path);
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let read = *method == Method::GET || *method == Method::HEAD;
    let post = *method == Method::POST;
    let patch = *method == Method::PATCH;
    let delete = *method == Method::DELETE;
    Some(match segments.as_slice() {
        ["auth", "me"] if read => Call::open(),
        ["projects"] if read => Call::new("read", None, Reach::Setup),
        ["projects", key] if read => Call::new("read", Some(key), Reach::Setup),
        ["projects", key, "columns" | "issue-types" | "labels"] if read => {
            Call::new("read", Some(key), Reach::Setup)
        }
        ["projects", key, "issues", n] if read => {
            Call::new("read", Some(key), Reach::Card(n.parse().ok()?))
        }
        ["projects", key, "issues", n, "comments"] if read => {
            Call::new("read", Some(key), Reach::Card(n.parse().ok()?))
        }
        ["projects", key, "automations" | "automation-firings", ..] => {
            Call::new("manage_automations", Some(key), Reach::Wide)
        }
        ["projects", key, "workflows" | "workflow-templates", ..] => {
            Call::new("manage_workflows", Some(key), Reach::Wide)
        }
        ["projects", _, "webhooks", ..] => return None,
        ["projects", key, ..] if read => Call::new("read", Some(key), Reach::Wide),
        [
            "search" | "events" | "runs" | "queue" | "usage" | "agents" | "teams" | "inbox",
            ..,
        ] if read => Call::new("read", None, Reach::Wide),
        ["contexts", ..] if read => Call::new("read", None, Reach::Wide),
        ["contexts", ..] => Call::new("manage_contexts", None, Reach::Wide),
        ["agents", _, "contexts" | "context-rules"] => {
            Call::new("manage_contexts", None, Reach::Wide)
        }
        ["projects", key, "issues"] | ["projects", key, "issues", _, "follow-ups"] if post => {
            create_card(Some(key), body)
        }
        ["projects", key, "issues", n, "move"] if post => {
            move_card(Some(key), n.parse().ok()?, body)
        }
        ["projects", key, "issues", n, "comments"] if post => {
            Call::new("comment", Some(key), Reach::Card(n.parse().ok()?)).writing(body, "body")
        }
        // It links and creates other cards, so a card or label scope refuses it.
        ["projects", key, "issues", _, "triage"] if post => {
            Call::new("triage", Some(key), Reach::Wide)
        }
        // A review only: no node right covers choosing, declining or restoring.
        ["projects", key, "issues", _, "removal"]
            if post && only(body, &["review", "cannot_assess"], &[]) =>
        {
            Call::new("removal_review", Some(key), Reach::Wide)
        }
        [
            "projects",
            key,
            "ideas",
            _,
            "questions" | "proposal" | "discovery" | "evaluation",
        ] if post => Call::new("plan_ideas", Some(key), Reach::Wide),
        [
            "projects",
            key,
            "initiatives",
            _,
            "questions" | "proposal" | "discovery",
        ] if post => Call::new("plan_ideas", Some(key), Reach::Wide),
        // Handing the card on is the only edit a right covers.
        ["projects", key, "issues", n]
            if patch && only(body, &["assignee_id", "assignee"], &[]) =>
        {
            Call::new("delegate", Some(key), Reach::Card(n.parse().ok()?))
        }
        ["projects", key, "comments", _] if patch || delete => {
            Call::new("comment", Some(key), Reach::Wide).writing(body, "body")
        }
        _ => return None,
    })
}

/// The same for an MCP tool and its arguments.
pub(crate) fn tool_call(tool: &str, arguments: &Value) -> Option<Call> {
    let args = Some(arguments);
    let text = |field: &str| arguments.get(field).and_then(Value::as_str);
    let issue = text("issue").and_then(|t| t.trim().rsplit_once('-'));
    let project = issue.map(|(key, _)| key).or_else(|| text("project"));
    let number = issue
        .and_then(|(_, n)| n.parse::<i64>().ok())
        .or_else(|| arguments.get("number").and_then(Value::as_i64));
    Some(match tool {
        "get_current_user" => Call::open(),
        "list_projects" => Call::new("read", None, Reach::Setup),
        "get_project" => Call::new("read", project, Reach::Setup),
        "get_issue" | "list_comments" | "get_brief" => {
            Call::new("read", project, Reach::Card(number?))
        }
        "list_issues"
        | "search"
        | "list_documents"
        | "get_document"
        | "list_cycles"
        | "get_cycle"
        | "check_cycle"
        | "list_initiatives"
        | "get_initiative"
        | "list_ideas"
        | "get_idea"
        | "get_idea_proposal"
        | "get_idea_discovery"
        | "get_idea_evaluation"
        | "list_idea_approvers"
        | "list_agents"
        | "list_teams"
        | "get_team"
        | "get_usage"
        | "list_runs"
        | "get_run"
        | "list_contexts"
        | "get_context_rules"
        | "get_issue_areas"
        | "get_change"
        | "get_change_files"
        | "get_change_diff"
        | "get_blocks"
        | "get_inbox"
        | "get_area_map"
        | "get_coordinator_notes" => Call::new("read", project, Reach::Wide),
        "create_issue" | "create_follow_up" => create_card(project, args),
        "move_issue" => move_card(project, number?, args),
        "triage_issue" => Call::new("triage", project, Reach::Wide),
        "review_removal" => Call::new("removal_review", project, Reach::Wide),
        "ask_idea_questions"
        | "propose_idea_breakdown"
        | "record_idea_discovery"
        | "evaluate_idea" => Call::new("plan_ideas", project, Reach::Wide),
        "add_comment" => Call::new("comment", project, Reach::Card(number?)).writing(args, "body"),
        "edit_comment" | "delete_comment" => {
            Call::new("comment", project, Reach::Wide).writing(args, "body")
        }
        "update_issue"
            if only(
                args,
                &["assignee", "assignee_id"],
                &["issue", "project", "number", "request_id"],
            ) =>
        {
            Call::new("delegate", project, Reach::Card(number?))
        }
        "list_automations"
        | "get_automation"
        | "create_automation"
        | "update_automation"
        | "enable_automation"
        | "disable_automation"
        | "delete_automation"
        | "list_automation_firings" => Call::new("manage_automations", project, Reach::Wide),
        "list_workflows"
        | "get_workflow"
        | "list_workflow_activity"
        | "validate_workflow"
        | "create_workflow"
        | "export_workflow_template"
        | "import_workflow_template"
        | "update_workflow"
        | "enable_workflow"
        | "disable_workflow"
        | "pause_workflow"
        | "resume_workflow"
        | "delete_workflow" => Call::new("manage_workflows", project, Reach::Wide),
        "set_context_rules"
        | "create_context"
        | "update_context"
        | "reset_context"
        | "archive_context"
        | "approve_context_instructions" => Call::new("manage_contexts", project, Reach::Wide),
        _ => return None,
    })
}

/// Whether the node allows the call; a refusal is recorded on the run and comes
/// back in words. `Ok(true)`: the answer must not show other cards. `own` are
/// the agent's own projects.
pub(crate) async fn check(
    store: &Store,
    principal: &Principal,
    limits: &RunLimits,
    own: &[String],
    what: &str,
    call: Option<Call>,
) -> Result<Result<bool, String>, StoreError> {
    let checked = limits.clone();
    let own = own.to_vec();
    let verdict = store
        .read(move |c| {
            let Some(mut call) = call else {
                return Ok(Err("no node right allows this call".to_string()));
            };
            for text in &call.texts {
                if workflow_engine::mentions_agent(c, text)? {
                    call = call.and("delegate");
                    break;
                }
            }
            if let Some(right) = call.rights.iter().find(|r| !checked.has(r)) {
                return Ok(Err(format!("the node does not have the right \"{right}\"")));
            }
            if let Some(project) = &call.project
                && own.contains(project)
                && !checked.narrow_projects(&own).contains(project)
            {
                return Ok(Err(format!(
                    "project {project} is outside the node's scope"
                )));
            }
            let narrow = checked.narrows_cards();
            match (&call.reach, &call.project) {
                (Reach::Card(number), Some(project)) => {
                    if !checked.covers_card(c, project, *number)? {
                        return Ok(Err(format!(
                            "card {project}-{number} is outside the node's scope"
                        )));
                    }
                }
                (Reach::Setup, _) => {}
                _ if narrow => {
                    return Ok(Err("the node's scope names cards or labels, so only \
                                   calls on one card of it are allowed"
                        .to_string()));
                }
                _ => {}
            }
            Ok(Ok(narrow))
        })
        .await?;
    let reason = match verdict {
        Ok(narrow) => return Ok(Ok(narrow)),
        Err(reason) => reason,
    };
    let message = format!(
        "workflow \"{}\", node \"{}\": {reason}",
        limits.workflow, limits.node
    );
    let (limits, user, what) = (limits.clone(), principal.user_id, what.to_string());
    store
        .write(move |tx| {
            workflow_limits::record_refusal(tx, now_millis(), user, &limits, &what, &reason)
        })
        .await?;
    Ok(Err(message))
}

/// Takes the parts that name other cards out of an answer about one card.
pub(crate) fn hide_other_cards(value: &mut Value) {
    if let Some(fields) = value.as_object_mut() {
        for name in ["children", "links", "documents", "parent"] {
            fields.remove(name);
        }
        if let Some(inner) = fields.get_mut("issue") {
            hide_other_cards(inner);
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rights(call: Option<Call>) -> Vec<&'static str> {
        call.expect("allowed by some right").rights
    }

    #[test]
    fn what_no_right_names_is_refused() {
        for (method, path) in [
            (Method::POST, "/api/v1/keys"),
            (Method::POST, "/api/v1/keys/1/rotate"),
            (Method::GET, "/api/v1/keys"),
            (Method::POST, "/api/v1/agents"),
            (Method::POST, "/api/v1/agents/1/runs"),
            (Method::POST, "/api/v1/projects"),
            (Method::POST, "/api/v1/projects/TRK/issues/1/archive"),
            (Method::POST, "/api/v1/projects/TRK/issues/1/links"),
            (Method::POST, "/api/v1/projects/TRK/documents"),
            (Method::GET, "/api/v1/projects/TRK/webhooks"),
            (Method::GET, "/events/stream/x"),
        ] {
            let call = rest_call(&method, path, None);
            let allowed = call.is_some_and(|c| c.rights != ["read"]);
            assert!(!allowed, "{method} {path}");
        }
        let patch = |body: Value| rest_call(&Method::PATCH, "/projects/TRK/issues/1", Some(&body));
        assert_eq!(rights(patch(json!({"assignee_id": 2}))), ["delegate"]);
        assert!(patch(json!({"assignee_id": 2, "title": "x"})).is_none());
        assert!(patch(json!({})).is_none());
        assert!(tool_call("link_issues", &json!({})).is_none());
        assert!(tool_call("no_such_tool", &json!({})).is_none());
    }

    #[test]
    fn a_call_that_does_two_things_needs_both_rights() {
        let note = json!({"issue": "TRK-1", "column_id": 2, "note": "done"});
        assert_eq!(rights(tool_call("move_issue", &note)), ["move", "comment"]);
        let assigned = json!({"title": "x", "assignee_id": 2});
        assert_eq!(
            rights(rest_call(
                &Method::POST,
                "/projects/TRK/issues",
                Some(&assigned)
            )),
            ["create_cards", "delegate"]
        );
    }
}
