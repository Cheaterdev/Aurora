//! The engine's own rules as execution gates (see [`crate::gates`]): a paused
//! workflow, round limits and budgets, and creation caps. They guard following
//! a link, and their subject is the firing.
//!
//! The engine asks each of them at the point where it always checked the rule,
//! with [`gates::evaluate_with`], so the order of the checks and the words a
//! person reads are as before. They are in [`gates::REGISTRY`] as well, so that
//! asking all gates about a firing explains everything that stops it.
//!
//! Budgets and caps count over the last day. The engine asks them at its own
//! `now`; the registered ones count up to the present moment.

use rusqlite::{Connection, OptionalExtension};

use super::{Body, cap_reached, limit_reached, wakes_agent};
use crate::StoreError;
use crate::events;
use crate::gates::{self, Block, Gate, Lasting, Lift, Operation, Owner, Subject, Verdict};
use crate::workflows::{self, Link, LinkAction, Workflow};

/// The names of the gates in decision events.
pub const PAUSE_GATE: &str = "workflow_pause";
pub const LIMITS_GATE: &str = "workflow_limits";
pub const CAPS_GATE: &str = "creation_caps";

/// The event of a saved definition, which is where limits, budgets and caps
/// are raised.
const WORKFLOW_CHANGED: &str = "workflow.updated";

/// The agent setting that lets an agent end an agent's pause.
const MANAGE_WORKFLOWS: &str = "manage_workflows";

/// A paused workflow follows no link: by a person, by an agent, or by itself
/// (a burst of people's changes, the plan document edited, a card in flight
/// taken away, a plan check that needs a person).
pub struct WorkflowPause;

impl Gate for WorkflowPause {
    fn name(&self) -> &'static str {
        PAUSE_GATE
    }

    fn guards(&self, operation: Operation) -> bool {
        operation == Operation::FollowLink
    }

    fn check(
        &self,
        conn: &Connection,
        _: Operation,
        subject: &Subject,
    ) -> Result<Verdict, StoreError> {
        let Subject::Firing { firing_id, .. } = *subject else {
            return Ok(Verdict::Allow);
        };
        let paused: Option<(String, String, bool)> = conn
            .query_row(
                "SELECT w.name, COALESCE(w.pause_reason, ''), COALESCE(u.kind = 'agent', 0)
                 FROM workflow_firing f JOIN workflow w ON w.id = f.workflow_id
                 LEFT JOIN user u ON u.id = w.paused_by
                 WHERE f.id = ?1 AND w.paused_at IS NOT NULL",
                [firing_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((name, why, by_agent)) = paused else {
            return Ok(Verdict::Allow);
        };
        let reason = if why.is_empty() {
            format!("workflow \"{name}\" is paused")
        } else {
            format!("workflow \"{name}\" is paused: {why}")
        };
        Ok(Verdict::Block(Block {
            reason,
            owner: Owner::Workflow,
            lasting: Lasting::Temporary,
            // As `workflows::resume`: an agent ends only a pause an agent made.
            lift: if by_agent {
                Lift::PersonOrAgentWith(MANAGE_WORKFLOWS.to_string())
            } else {
                Lift::Person
            },
        }))
    }
}

/// A link followed too often on one path, or a workflow over its run or cost
/// budget. The firing stops and the card waits for a person, who dismisses the
/// marker or raises the limit.
pub struct WorkflowLimit {
    at: Option<i64>,
    /// How many runs the firing starts, when that is known.
    runs: Option<i64>,
}

impl WorkflowLimit {
    /// Counting up to the present moment.
    pub const NOW: WorkflowLimit = WorkflowLimit {
        at: None,
        runs: None,
    };

    /// Counting up to `now`.
    pub fn at(now: i64) -> Self {
        WorkflowLimit {
            at: Some(now),
            runs: None,
        }
    }

    /// [`Self::at`] for a firing that starts `runs` runs.
    pub(super) fn covering(now: i64, runs: i64) -> Self {
        WorkflowLimit {
            at: Some(now),
            runs: Some(runs),
        }
    }
}

impl Gate for WorkflowLimit {
    fn name(&self) -> &'static str {
        LIMITS_GATE
    }

    fn guards(&self, operation: Operation) -> bool {
        operation == Operation::FollowLink
    }

    /// A person raised the limit or the budget.
    fn rechecked_on(&self) -> &'static [&'static str] {
        &[WORKFLOW_CHANGED]
    }

    fn check(
        &self,
        conn: &Connection,
        _: Operation,
        subject: &Subject,
    ) -> Result<Verdict, StoreError> {
        let Some(firing) = look(conn, subject)? else {
            return Ok(Verdict::Allow);
        };
        let action = &firing.body.link.action;
        // A link on a completed initiative makes a card and starts its node,
        // unless it is a block, which has none.
        let starts_run = matches!(action, LinkAction::StartNode | LinkAction::Delegate)
            || (firing.body.link.on == crate::initiatives::COMPLETED_KIND
                && !firing.body.link.is_block());
        // A mention or an assignment of an agent starts a run too.
        let found = events::read_events(conn, firing.event_id - 1, Some(1), &Default::default())?;
        let mut wakes = false;
        if let Some(event) = found.first() {
            let name = &firing.workflow.definition.name;
            for link in firing.body.segment() {
                wakes |= wakes_agent(conn, name, link, event)?;
            }
        }
        let reached = limit_reached(
            conn,
            self.at.unwrap_or_else(crate::now_millis),
            &firing.workflow,
            &firing.link_key,
            &firing.body.link,
            &firing.body.origin,
            self.runs.unwrap_or(i64::from(starts_run || wakes)),
        )?;
        Ok(verdict(reached))
    }
}

/// A `create_card` link that would make more cards than the workflow's caps
/// allow, per pass of work or per day. The firing is refused.
pub struct CreationCap {
    at: Option<i64>,
}

impl CreationCap {
    /// Counting up to the present moment.
    pub const NOW: CreationCap = CreationCap { at: None };

    /// Counting up to `now`.
    pub fn at(now: i64) -> Self {
        CreationCap { at: Some(now) }
    }
}

impl Gate for CreationCap {
    fn name(&self) -> &'static str {
        CAPS_GATE
    }

    fn guards(&self, operation: Operation) -> bool {
        operation == Operation::FollowLink
    }

    /// A person raised the cap.
    fn rechecked_on(&self) -> &'static [&'static str] {
        &[WORKFLOW_CHANGED]
    }

    fn check(
        &self,
        conn: &Connection,
        _: Operation,
        subject: &Subject,
    ) -> Result<Verdict, StoreError> {
        let Some(firing) = look(conn, subject)? else {
            return Ok(Verdict::Allow);
        };
        let creates = |l: &Link| matches!(l.action, LinkAction::CreateCard { .. });
        if !firing.body.segment().any(creates) {
            return Ok(Verdict::Allow);
        }
        let reached = cap_reached(
            conn,
            self.at.unwrap_or_else(crate::now_millis),
            &firing.workflow,
            &firing.body.origin,
            firing.id,
        )?;
        Ok(verdict(reached))
    }
}

/// A limit's words and how long it lasts as a gate's answer. Only a person
/// lifts it: by dismissing the marker, or by raising the limit.
fn verdict(reached: Option<(String, Lasting)>) -> Verdict {
    match reached {
        None => Verdict::Allow,
        Some((reason, lasting)) => Verdict::Block(Block {
            reason,
            owner: Owner::Workflow,
            lasting,
            lift: Lift::Person,
        }),
    }
}

/// A firing with its link as it was when the event matched, and its workflow
/// as it is now.
struct Looked {
    id: i64,
    workflow: Workflow,
    link_key: String,
    body: Body,
    /// The newest event of the firing.
    event_id: i64,
}

/// The firing a subject names, if it is one and its workflow is on.
fn look(conn: &Connection, subject: &Subject) -> Result<Option<Looked>, StoreError> {
    let Subject::Firing { firing_id, .. } = *subject else {
        return Ok(None);
    };
    let exists: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM workflow_firing WHERE id = ?1)",
        [firing_id],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    // Not `load_due`: a firing on a completed initiative has no card to load.
    type Row = (String, i64, String, String, i64);
    let (project, workflow_id, link_key, body, event_id): Row = conn.query_row(
        "SELECT p.key, f.workflow_id, f.link_key, f.body_json, f.latest_event_id
         FROM workflow_firing f JOIN project p ON p.id = f.project_id WHERE f.id = ?1",
        [firing_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
    )?;
    let body: Body = serde_json::from_str(&body)?;
    let workflow = workflows::enabled_workflows(conn, &project)?
        .into_iter()
        .find(|w| w.id == workflow_id);
    // What acts as a rule has no round limit, budget or cap.
    let workflow = workflow.filter(|w| !(w.unbudgeted() && body.link.is_block()));
    Ok(workflow.map(|workflow| Looked {
        id: firing_id,
        workflow,
        link_key,
        body,
        event_id,
    }))
}

/// Whether the one gate `gate` lets `firing` go ahead, as the engine asks it.
pub(super) fn ask(
    conn: &Connection,
    gate: &dyn Gate,
    project_id: i64,
    firing_id: i64,
) -> Result<gates::Decision, StoreError> {
    gates::evaluate_with(
        &[gate],
        conn,
        Operation::FollowLink,
        Subject::Firing {
            project_id,
            firing_id,
        },
    )
}
