//! Asks the gates again when something happens that may lift a block (or
//! start one), so the recorded decisions follow the board without waiting for
//! the next time the operation itself is tried.
//!
//! One consumer, [`CONSUMER`], reads the event log. For an event whose kind a
//! registered gate lists in [`Gate::rechecked_on`](crate::gates::Gate::rechecked_on),
//! it evaluates every open subject of the operations that gate guards and
//! records the decision with [`gates::record`], caused by the event:
//!
//! - `start_run`: every queued run;
//! - `follow_link`: every workflow firing whose last recorded decision is a
//!   block.
//!
//! Moves of a card are never recorded (they are asked when the card is moved),
//! so there is nothing of theirs to ask again.
//!
//! Re-evaluating only records: a queued run is still started by the
//! scheduler, and a firing that stopped stays stopped. The decisions, the
//! cursor move and nothing else are one transaction. Recording is safe to
//! repeat, so an event delivered again writes nothing new.

use rusqlite::{Connection, Transaction, params};

use crate::StoreError;
use crate::events::{self, Event, EventFilter, Start};
use crate::gates::{self, DECIDED_EVENT, Operation, REGISTRY, Subject};

/// The name of the re-check's cursor.
pub const CONSUMER: &str = "gate-recheck";

/// Events read per transaction.
const BATCH: i64 = 100;

/// The operations whose decisions are recorded, and so can be asked again.
const RECORDED: [Operation; 2] = [Operation::StartRun, Operation::FollowLink];

pub fn register_consumer(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    events::register_consumer(tx, now, CONSUMER, Start::Latest).map(|_| ())
}

/// Reads the next events after the cursor, re-checks for each and moves the
/// cursor past them. Returns whether there may be more to read.
pub fn step(tx: &Transaction<'_>, now: i64) -> Result<bool, StoreError> {
    let cursor = events::get_cursor(tx, CONSUMER)?;
    let batch = events::read_events(
        tx,
        cursor.last_event_id,
        Some(BATCH),
        &EventFilter::default(),
    )?;
    let Some(last) = batch.last().map(|e| e.id) else {
        return Ok(false);
    };
    for event in &batch {
        recheck(tx, now, event)?;
    }
    events::ack_background(tx, now, CONSUMER, last)?;
    crate::failpoints::hit(crate::failpoints::Point::GateRecheckMidStep);
    Ok(batch.len() as i64 == BATCH)
}

/// Re-evaluates what `event` may have changed and records each decision that
/// is new. Returns how many decisions were written.
pub fn recheck(tx: &Transaction<'_>, now: i64, event: &Event) -> Result<usize, StoreError> {
    let mut written = 0;
    for operation in RECORDED {
        let wakes = REGISTRY.iter().any(|gate| {
            gate.guards(operation) && gate.rechecked_on().contains(&event.kind.as_str())
        });
        if !wakes {
            continue;
        }
        for subject in open_subjects(tx, operation, event.project_id)? {
            let decision = gates::evaluate(tx, operation, subject)?;
            if gates::record(tx, now, None, &decision, Some(event.id))? {
                written += 1;
            }
        }
    }
    Ok(written)
}

/// The subjects whose decision on `operation` may still change.
fn open_subjects(
    conn: &Connection,
    operation: Operation,
    project_id: Option<i64>,
) -> Result<Vec<Subject>, StoreError> {
    let subjects = match operation {
        // Every queued run: runs of other projects may share a repository.
        Operation::StartRun => {
            let mut stmt =
                conn.prepare("SELECT project_id, id FROM run WHERE status = 'queued' ORDER BY id")?;
            let rows = stmt.query_map([], |r| {
                Ok(Subject::Run {
                    project_id: r.get(0)?,
                    run_id: r.get(1)?,
                })
            })?;
            rows.collect::<Result<_, _>>()?
        }
        // A workflow belongs to one project, so only its firings.
        Operation::FollowLink => {
            let mut stmt = conn.prepare(
                "SELECT f.project_id, f.id FROM workflow_firing f
                 WHERE (?1 IS NULL OR f.project_id = ?1)
                   AND (SELECT json_extract(e.payload_json, '$.outcome') FROM event e
                        WHERE e.entity_kind = 'workflow_firing' AND e.entity_id = f.id
                          AND e.kind = ?2
                          AND json_extract(e.payload_json, '$.operation') = ?3
                        ORDER BY e.id DESC LIMIT 1) = 'blocked'
                 ORDER BY f.id",
            )?;
            let rows = stmt.query_map(
                params![project_id, DECIDED_EVENT, operation.as_str()],
                |r| {
                    Ok(Subject::Firing {
                        project_id: r.get(0)?,
                        firing_id: r.get(1)?,
                    })
                },
            )?;
            rows.collect::<Result<_, _>>()?
        }
        // Asked when they are tried, like a move; nothing waits on them.
        Operation::MoveCard | Operation::Integrate => Vec::new(),
    };
    Ok(subjects)
}
