//! Execution gates: one question asked before an operation goes ahead.
//!
//! A gate is plain code that looks at an operation (start a run, follow a
//! workflow link, move a card) and its subject (a card, a run, a firing, a
//! move) and answers
//! *allow*, or *block* with a reason for people, the part of Aurora that owns
//! the rule, whether the block clears by itself, and who may lift it.
//!
//! Gates are registered statically in [`REGISTRY`]; there is no loading of
//! gates at run time. [`evaluate`] asks every gate that guards the operation
//! and collects every block, so a person sees all reasons at once.
//!
//! A decision that matters is written as a `gate.decided` event with
//! [`record`], in the caller's transaction, so the decision and the change it
//! belongs to commit together or not at all. Recording is safe to repeat: an
//! event is written only when the decision differs from the last one recorded
//! for the same subject and operation, so a repeated delivery or a
//! re-evaluation that finds nothing new writes nothing. An *allow* is written
//! only when it lifts an earlier block.
//!
//! # Adding a gate
//!
//! Write a type that implements [`Gate`] and add one line to [`REGISTRY`]:
//!
//! ```ignore
//! struct WorkflowPaused;
//!
//! impl Gate for WorkflowPaused {
//!     fn name(&self) -> &'static str { "workflow_paused" }
//!     fn guards(&self, operation: Operation) -> bool { operation == Operation::FollowLink }
//!     fn check(&self, conn: &Connection, _: Operation, subject: &Subject)
//!         -> Result<Verdict, StoreError> {
//!         // ... read what the rule needs ...
//!         Ok(Verdict::Block(Block {
//!             reason: "the workflow is paused: automatic: 12 changes in 5 minutes".into(),
//!             owner: Owner::Workflow,
//!             lasting: Lasting::Temporary,
//!             lift: Lift::Person,
//!         }))
//!     }
//! }
//!
//! pub static REGISTRY: &[&dyn Gate] = &[&WorkflowPaused];
//! ```

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::{Value, json};

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::projects::emit_as;

/// The kind of the decision event.
pub const DECIDED_EVENT: &str = "gate.decided";

/// Every gate Aurora asks, in the order their blocks are reported.
pub static REGISTRY: &[&dyn Gate] = &[
    &crate::areas::AreaHold,
    &crate::workflow_engine::WorkflowPause,
    &crate::workflow_engine::WorkflowLimit::NOW,
    &crate::workflow_engine::CreationCap::NOW,
    &crate::intake::IntakeReadiness,
    &crate::confirmation::NeedsPerson,
];

/// What is about to happen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Operation {
    /// A run of an agent starts (or a queued run is promoted).
    StartRun,
    /// A workflow link acts on a card.
    FollowLink,
    /// A card enters a column: it is moved, or created in it.
    MoveCard,
}

impl Operation {
    pub fn as_str(self) -> &'static str {
        match self {
            Operation::StartRun => "start_run",
            Operation::FollowLink => "follow_link",
            Operation::MoveCard => "move_card",
        }
    }
}

/// What the operation is about. Every subject belongs to one project, which is
/// where its decision event is written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subject {
    Issue {
        project_id: i64,
        issue_id: i64,
    },
    Run {
        project_id: i64,
        run_id: i64,
    },
    Firing {
        project_id: i64,
        firing_id: i64,
    },
    /// A card about to enter `to_column` from `from_column` (`None` for a card
    /// being created), moved by `mover`. The rules of a move depend on who
    /// moves the card, so the mover is part of the subject.
    Move {
        project_id: i64,
        issue_id: i64,
        from_column: Option<i64>,
        to_column: i64,
        mover: Mover,
    },
}

/// Who moves a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mover {
    pub user_id: i64,
    pub agent: bool,
}

impl Mover {
    pub fn of(actor: &Principal) -> Self {
        Mover {
            user_id: actor.user_id,
            agent: actor.role == Role::Agent,
        }
    }
}

impl Subject {
    pub fn project_id(&self) -> i64 {
        match *self {
            Subject::Issue { project_id, .. }
            | Subject::Run { project_id, .. }
            | Subject::Firing { project_id, .. }
            | Subject::Move { project_id, .. } => project_id,
        }
    }

    /// The event entity the decision is written on.
    pub fn entity(&self) -> (&'static str, i64) {
        match *self {
            Subject::Issue { issue_id, .. } | Subject::Move { issue_id, .. } => ("issue", issue_id),
            Subject::Run { run_id, .. } => ("run", run_id),
            Subject::Firing { firing_id, .. } => ("workflow_firing", firing_id),
        }
    }
}

/// The part of Aurora that owns a rule, so a person knows where to look.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Owner {
    /// The run queue: machine and agent limits, one active run per card.
    Runner,
    /// Areas: a run that touches the same code as another waits.
    Areas,
    /// The workflow engine: limits, budgets, pauses, held cards, confirmation.
    Workflow,
    /// The intake readiness checks.
    Intake,
    /// The completion policy and confirmation by a person.
    Completion,
    /// The agent's own settings: enabled, projects, budgets, usage limits.
    Agent,
}

/// Whether a block clears by itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Lasting {
    /// It clears when something changes (a run ends, a day passes, a pause ends).
    Temporary,
    /// It stays until a person changes a setting or the card.
    Permanent,
}

/// Who may let the operation go ahead despite the block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "by", content = "right")]
pub enum Lift {
    /// Nobody: the cause itself must change.
    Nobody,
    /// A person who may edit the subject.
    Person,
    /// A person, or an agent that holds this right in the project.
    PersonOrAgentWith(String),
}

/// Why an operation may not go ahead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Block {
    /// Plain language, for the person looking at the card or run.
    pub reason: String,
    pub owner: Owner,
    pub lasting: Lasting,
    pub lift: Lift,
}

/// One gate's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Allow,
    Block(Block),
}

/// A rule asked before an operation goes ahead. A gate only reads; it never
/// writes and never changes what it guards.
pub trait Gate: Sync {
    /// Stable name, written in decision events.
    fn name(&self) -> &'static str;
    /// Whether this gate has a say in `operation`.
    fn guards(&self, operation: Operation) -> bool;
    fn check(
        &self,
        conn: &Connection,
        operation: Operation,
        subject: &Subject,
    ) -> Result<Verdict, StoreError>;
}

/// A block and the gate that gave it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Blocked {
    pub gate: &'static str,
    #[serde(flatten)]
    pub block: Block,
}

/// What all gates together said about one operation on one subject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub operation: Operation,
    pub subject: Subject,
    /// Empty when the operation may go ahead.
    pub blocks: Vec<Blocked>,
}

impl Decision {
    pub fn allowed(&self) -> bool {
        self.blocks.is_empty()
    }

    /// The reasons of all blocks as one text for people; `None` when allowed.
    pub fn reason(&self) -> Option<String> {
        if self.allowed() {
            return None;
        }
        let reasons: Vec<&str> = self
            .blocks
            .iter()
            .map(|b| b.block.reason.as_str())
            .collect();
        Some(reasons.join("; "))
    }
}

/// Asks every registered gate that guards `operation`.
pub fn evaluate(
    conn: &Connection,
    operation: Operation,
    subject: Subject,
) -> Result<Decision, StoreError> {
    evaluate_with(REGISTRY, conn, operation, subject)
}

/// [`evaluate`] over a given list of gates.
pub fn evaluate_with(
    gates: &[&dyn Gate],
    conn: &Connection,
    operation: Operation,
    subject: Subject,
) -> Result<Decision, StoreError> {
    let mut blocks = Vec::new();
    for gate in gates.iter().filter(|g| g.guards(operation)) {
        if let Verdict::Block(block) = gate.check(conn, operation, &subject)? {
            blocks.push(Blocked {
                gate: gate.name(),
                block,
            });
        }
    }
    Ok(Decision {
        operation,
        subject,
        blocks,
    })
}

fn outcome(decision: &Decision) -> &'static str {
    if decision.allowed() {
        "allowed"
    } else {
        "blocked"
    }
}

/// The last decision recorded for this subject and operation: its outcome and
/// blocks as written.
fn last_recorded(
    conn: &Connection,
    operation: Operation,
    subject: &Subject,
) -> Result<Option<Value>, StoreError> {
    let (entity_kind, entity_id) = subject.entity();
    let text: Option<String> = conn
        .query_row(
            "SELECT payload_json FROM event
             WHERE entity_kind = ?1 AND entity_id = ?2 AND kind = ?3
               AND json_extract(payload_json, '$.operation') = ?4
             ORDER BY id DESC LIMIT 1",
            params![entity_kind, entity_id, DECIDED_EVENT, operation.as_str()],
            |r| r.get(0),
        )
        .optional()?;
    Ok(text.map(|t| serde_json::from_str(&t)).transpose()?)
}

/// Writes `decision` as a `gate.decided` event in the caller's transaction,
/// unless it says nothing new: the same outcome and blocks as the last decision
/// recorded for the subject and operation, or an allow with no earlier block to
/// lift. `cause` is the id of the event that led to the evaluation, if any.
/// Returns whether an event was written.
pub fn record(
    tx: &Transaction<'_>,
    now: i64,
    actor_id: Option<i64>,
    decision: &Decision,
    cause: Option<i64>,
) -> Result<bool, StoreError> {
    let blocks = serde_json::to_value(&decision.blocks)?;
    let previous = last_recorded(tx, decision.operation, &decision.subject)?;
    let unchanged = match &previous {
        Some(last) => last["outcome"] == outcome(decision) && last["blocks"] == blocks,
        None => decision.allowed(),
    };
    if unchanged {
        return Ok(false);
    }
    let (entity_kind, entity_id) = decision.subject.entity();
    emit_as(
        tx,
        now,
        actor_id,
        Some(decision.subject.project_id()),
        entity_kind,
        entity_id,
        DECIDED_EVENT,
        &json!({
            "operation": decision.operation.as_str(),
            "outcome": outcome(decision),
            "blocks": blocks,
            "cause_event_id": cause,
        }),
    )?;
    Ok(true)
}
