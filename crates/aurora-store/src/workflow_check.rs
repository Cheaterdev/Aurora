//! The engine's gate on a workflow's plan (see [`crate::workflow_plan`]). A
//! link that would hand out work while the plan has a version nobody validated
//! first starts a run of the validator node, on the card of that work. The
//! workflow's firings wait until the run has finished: `ok` records the version
//! it was given, anything else pauses the workflow.
//!
//! The run and the version are on the workflow row, written with the run in one
//! transaction. A run a restart interrupted is simply forgotten, so the next due
//! firing asks again.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};

use crate::StoreError;
use crate::comments::{self, NewComment};
use crate::events;
use crate::projects::emit_as;
use crate::runs::{self, RunStatus};
use crate::workflow_engine::{Mark, NodeStarter, StartNode};
use crate::workflow_plan::{self, PlanVerdict};
use crate::workflows::{self, Node, Workflow};

/// The `workflow_link` of a validator's run; no link has an empty key.
pub(crate) const CHECK_LINK: &str = "";

impl crate::workflow_engine::Mark<'_> {
    /// Whether the run only checks a workflow's plan.
    pub fn is_plan_check(&self) -> bool {
        self.link == CHECK_LINK
    }
}
/// The most of the reasons a pause, a comment and a notification repeat.
const REASON_CHARS: usize = 400;

/// A plan version that has to be validated before the workflow hands out work.
pub(crate) struct Needed {
    workflow: Workflow,
    node: Node,
    version: String,
    cards: Vec<String>,
}

/// `None` when the workflow has no validator or no plan, or the plan as it is
/// now is the validated one.
pub(crate) fn needed(
    conn: &Connection,
    project_id: i64,
    workflow: &Workflow,
) -> Result<Option<Needed>, StoreError> {
    let Some(node) = workflow.definition.nodes.iter().find(|n| n.validator) else {
        return Ok(None);
    };
    let Some(plan) = workflow_plan::read(conn, project_id, &workflow.definition)? else {
        return Ok(None);
    };
    let validated = workflow_plan::validated(conn, workflow.id)?;
    if validated.is_some_and(|v| v.version == plan.version) {
        return Ok(None);
    }
    Ok(Some(Needed {
        workflow: workflow.clone(),
        node: node.clone(),
        version: plan.version,
        cards: plan.cards,
    }))
}

/// Starts the validator's run on card `number` and notes that it is going.
pub(crate) fn start(
    tx: &Transaction<'_>,
    now: i64,
    starter: &dyn NodeStarter,
    project: &str,
    number: i64,
    needed: &Needed,
) -> Result<runs::Created, StoreError> {
    let Needed {
        workflow,
        node,
        version,
        cards,
    } = needed;
    let agent: Option<i64> = tx
        .query_row(
            "SELECT a.id FROM agent a JOIN user u ON u.id = a.user_id
             WHERE u.name = ?1 COLLATE NOCASE",
            [&node.agent],
            |r| r.get(0),
        )
        .optional()?;
    let Some(agent_id) = agent else {
        return Err(crate::projects::Rejection::Conflict(format!(
            "unknown agent {:?}",
            node.agent
        ))
        .into());
    };
    let message = format!(
        "{}\n\nCheck the plan of workflow \"{}\" before more work is handed out. Plan version: \
         {version}. Planning document: document {} of project {project}. Cards in the plan: {}.\n\
         Read the plan and the board as it is now. Look for a blocker closed or canceled, cards \
         added or removed, two cards that touch the same code, a card that no longer matches its \
         description and a dependency cycle. Do not change anything.\n\
         End your answer with one last line, either `{}` or `{} <the reasons, naming the \
         affected cards>`.",
        node.message,
        workflow.definition.name,
        workflow.definition.plan_document.unwrap_or_default(),
        if cards.is_empty() {
            "none".to_string()
        } else {
            cards.join(", ")
        },
        workflow_plan::OK_LINE,
        workflow_plan::REPLAN_MARKER,
    );
    let created = starter.start_node(
        tx,
        now,
        &StartNode {
            question: None,
            agent_id,
            project,
            number,
            // None: a repeated check must not count as the same start.
            trigger_event_id: None,
            actor: None,
            context_name: node.context.as_deref(),
            mark: Mark {
                workflow_id: workflow.id,
                version: workflow.version,
                node: Some(&node.key),
                link: CHECK_LINK,
                round: 0,
                message: message.trim_start(),
                plan_version: Some(version),
                batch: None,
            },
        },
    )?;
    tx.execute(
        "UPDATE workflow SET validating_run = ?1, validating_plan = ?2 WHERE id = ?3",
        params![created.run.id, version, workflow.id],
    )?;
    emit(
        tx,
        now,
        &created.run.project,
        workflow.id,
        "workflow.plan_check",
        &json!({
            "name": workflow.definition.name,
            "plan_version": version,
            "run_id": created.run.id,
        }),
    )?;
    Ok(created)
}

/// [`workflow_plan::before_own_write`] for the workflow run `run_id` belongs to.
pub(crate) fn before_run_write(
    conn: &Connection,
    run_id: i64,
) -> Result<Option<workflow_plan::Own>, StoreError> {
    let workflow: Option<Option<i64>> = conn
        .query_row("SELECT workflow_id FROM run WHERE id = ?1", [run_id], |r| {
            r.get(0)
        })
        .optional()?;
    match workflow.flatten() {
        Some(workflow) => workflow_plan::before_own_write(conn, workflow),
        None => Ok(None),
    }
}

fn emit(
    tx: &Transaction<'_>,
    now: i64,
    project: &str,
    workflow_id: i64,
    kind: &str,
    payload: &Value,
) -> Result<(), StoreError> {
    let project_id: i64 =
        tx.query_row("SELECT id FROM project WHERE key = ?1", [project], |r| {
            r.get(0)
        })?;
    emit_as(
        tx,
        now,
        None,
        Some(project_id),
        "workflow",
        workflow_id,
        kind,
        payload,
    )
}

struct Finished {
    workflow_id: i64,
    project: String,
    run_id: i64,
    version: String,
    /// Absent when the run is gone.
    run: Option<Ran>,
}

struct Ran {
    status: RunStatus,
    detail: Option<String>,
    agent_user: i64,
    issue_id: i64,
}

/// Takes in one check whose run has finished. `false`: there is none.
pub(crate) fn settle(tx: &Transaction<'_>, now: i64) -> Result<bool, StoreError> {
    let found = tx
        .query_row(
            "SELECT w.id, p.key, w.validating_run, w.validating_plan, r.status,
                    r.outcome_detail, a.user_id, r.issue_id
             FROM workflow w JOIN project p ON p.id = w.project_id
             LEFT JOIN run r ON r.id = w.validating_run
             LEFT JOIN agent a ON a.id = r.agent_id
             WHERE w.validating_run IS NOT NULL
               AND (r.id IS NULL OR r.status NOT IN ('queued', 'starting', 'running'))
             ORDER BY w.id LIMIT 1",
            [],
            |r| {
                let status: Option<RunStatus> = r.get(4)?;
                Ok(Finished {
                    workflow_id: r.get(0)?,
                    project: r.get(1)?,
                    run_id: r.get(2)?,
                    version: r.get(3)?,
                    run: match status {
                        Some(status) => Some(Ran {
                            status,
                            detail: r.get(5)?,
                            agent_user: r.get(6)?,
                            issue_id: r.get(7)?,
                        }),
                        None => None,
                    },
                })
            },
        )
        .optional()?;
    let Some(finished) = found else {
        return Ok(false);
    };
    tx.execute(
        "UPDATE workflow SET validating_run = NULL, validating_plan = NULL WHERE id = ?1",
        [finished.workflow_id],
    )?;
    let Some(ran) = &finished.run else {
        return Ok(true);
    };
    let workflow = workflows::enabled_workflows(tx, &finished.project)?
        .into_iter()
        .find(|w| w.id == finished.workflow_id);
    let Some(workflow) = workflow else {
        return Ok(true);
    };
    // Interrupted by a restart, or canceled along with a pause: nothing was
    // judged, so the next due firing asks again.
    if ran.status == RunStatus::Interrupted
        || (ran.status == RunStatus::Canceled && workflow.paused.is_some())
    {
        return Ok(true);
    }
    let verdict = match (&ran.status, &ran.detail) {
        (RunStatus::Succeeded, Some(detail)) => {
            PlanVerdict::from_detail(&serde_json::from_str(detail)?)
        }
        _ => None,
    };
    let reasons = match verdict {
        Some(PlanVerdict::Ok) => {
            tx.execute(
                "UPDATE workflow SET validated_plan = ?1, validated_by = ?2, validated_at = ?3
                 WHERE id = ?4",
                params![finished.version, ran.agent_user, now, workflow.id],
            )?;
            emit(
                tx,
                now,
                &finished.project,
                workflow.id,
                "workflow.plan_validated",
                &json!({
                    "name": workflow.definition.name,
                    "plan_version": finished.version,
                    "run_id": finished.run_id,
                }),
            )?;
            return Ok(true);
        }
        Some(PlanVerdict::NeedsReplan(reasons)) => {
            format!("the plan needs replanning: {reasons}")
        }
        None => "the plan check gave no verdict".to_string(),
    };
    needs_replan(tx, now, &workflow, &finished, ran.issue_id, &reasons)?;
    Ok(true)
}

/// Pauses the workflow, comments the reasons on the cards they name (else on the
/// card the check ran on) and tells the people who can resume it.
fn needs_replan(
    tx: &Transaction<'_>,
    now: i64,
    workflow: &Workflow,
    finished: &Finished,
    checked_on: i64,
    reasons: &str,
) -> Result<(), StoreError> {
    // Without '@' the agent's words mention nobody, so they start no run.
    let reasons: String = runs::redact_keys(&reasons.replace('@', ""))
        .chars()
        .take(REASON_CHARS)
        .collect();
    let name = &workflow.definition.name;
    let run = finished.run_id;
    let reason = format!("automatic: run {run}: {reasons}");
    let document = workflow.definition.plan_document.unwrap_or_default();
    let project_id: i64 = tx.query_row(
        "SELECT id FROM project WHERE key = ?1",
        [&finished.project],
        |r| r.get(0),
    )?;
    // A person's pause, or an automatic one, keeps its author and reason.
    let newly = !crate::workflow_auto_pause::kept_for_people(tx, workflow.id)?;
    if newly {
        tx.execute(
            "UPDATE workflow
             SET paused_at = ?1, paused_by = NULL, pause_reason = ?2,
                 paused_after = CASE WHEN paused_at IS NULL THEN ?3 ELSE paused_after END
             WHERE id = ?4",
            params![now, reason, events::latest_event_id(tx)?, workflow.id],
        )?;
    }
    emit_as(
        tx,
        now,
        None,
        Some(project_id),
        "workflow",
        workflow.id,
        if newly {
            "workflow.paused"
        } else {
            "workflow.replan_needed"
        },
        &json!({
            "name": name,
            "reason": reason,
            "automatic": "plan_check",
            "changes": [],
            "stopped_runs": [],
            "plan_version": finished.version,
            "plan_document": document,
            "run_id": run,
        }),
    )?;
    let paused = events::latest_event_id(tx)?;
    crate::notifications::add_for_pause(
        tx,
        now,
        paused,
        Some(checked_on),
        &format!("workflow \"{name}\" paused, plan document {document}: {reason}"),
    )?;

    let named: Vec<&str> = reasons
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
        .map(|word| word.trim_matches('-'))
        .collect();
    let plan = workflow_plan::read(tx, project_id, &workflow.definition)?;
    let prefix = format!("{}-", finished.project);
    let mut numbers: Vec<i64> = plan
        .iter()
        .flat_map(|p| &p.cards)
        .filter(|key| named.contains(&key.as_str()))
        .filter_map(|key| key.strip_prefix(&prefix)?.parse().ok())
        .collect();
    if numbers.is_empty() {
        numbers.push(tx.query_row(
            "SELECT number FROM issue WHERE id = ?1",
            [checked_on],
            |r| r.get(0),
        )?);
    }
    let actor = crate::automations::actor_principal(tx, now)?;
    for number in numbers {
        let body = format!(
            "Waiting for a person: workflow \"{name}\" is paused after the check of its plan \
             (document {document}, run {run}): {reasons}"
        );
        let comment = comments::add_comment(
            tx,
            now,
            &actor,
            &finished.project,
            number,
            NewComment { body, parent: None },
        )?;
        tx.execute(
            "INSERT INTO workflow_plan_comment (comment_id) VALUES (?1)",
            [comment.id],
        )?;
    }
    Ok(())
}
