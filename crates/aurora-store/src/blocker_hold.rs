//! The blocker hold: a run of a blocked card waits in the queue until the
//! blockers are done, and, in a project that allows integration, until their
//! changes are integrated, so it starts from a base branch that has their work.
//!
//! A blocker is done when it is in a completed column or archived; a canceled
//! one is not, as for the completion policy (see `docs/gates.md`). Nothing
//! about the wait is stored: the scheduler asks again on every pass, so it
//! survives a restart.

use rusqlite::{Connection, OptionalExtension, params};

use crate::StoreError;
use crate::gates::{Block, Gate, Lasting, Lift, Operation, Owner, Subject, Verdict};
use crate::links::blockers_above;

/// The name of [`BlockerHold`] in decision events.
pub const BLOCKER_HOLD_GATE: &str = "blockers";

/// The blocker `b` (in column `bc`) has a change that is not in the base branch
/// yet. A run still working on `b` counts too: its change is only recorded when
/// it ends, and a card can be moved to Done before that.
macro_rules! unintegrated {
    () => {
        "EXISTS (SELECT 1 FROM project bp WHERE bp.id = b.project_id AND bp.allow_integration <> 0
           AND (EXISTS (SELECT 1 FROM change ch
                        WHERE ch.issue_id = b.id AND ch.state IN ('open', 'published'))
                OR EXISTS (SELECT 1 FROM run br
                           WHERE br.issue_id = b.id AND br.status IN ('starting', 'running')
                             AND br.branch IS NOT NULL AND br.question_id IS NULL)))"
    };
}

/// A blocker `b` (in column `bc`) that still keeps the cards it blocks waiting.
macro_rules! holding {
    () => {
        concat!(
            "b.archived = 0 AND (bc.state_type <> 'completed' OR ",
            unintegrated!(),
            ")"
        )
    };
}

/// A condition on a run `q`: it is queued and waits for its card's blockers.
/// Mentions (a question or a review request) are answered at once, a restart
/// goes on with work that already began, and a released run stays released.
/// Workflow runs that look after the plan do not wait either: the plan check
/// (an empty link) holds every other step until it ends, and triage, removal
/// review and planning are about cards that have not been worked on.
pub(crate) const WAITS: &str = concat!(
    "(q.status = 'queued' AND q.area_override = 0 AND q.restart_of IS NULL
      AND q.reason <> 'mentioned' AND q.workflow_link IS NOT ''
      AND NOT EXISTS (
        SELECT 1 FROM workflow_firing f, json_each(f.body_json, '$.node.rights') j
        WHERE f.run_id = q.id AND j.value IN ('triage', 'removal_review', 'plan_ideas'))
      AND EXISTS (
        SELECT 1 FROM issue b
        JOIN \"column\" bc ON bc.id = b.column_id
        WHERE (b.id IN (SELECT l.from_issue_id FROM issue_link l
                        WHERE l.kind = 'blocks' AND l.to_issue_id = q.issue_id)
               OR b.id IN (",
    blockers_above!("q.issue_id"),
    ")) AND ",
    holding!(),
    "))"
);

/// Why the card's blockers hold a run back (`blocked by TRK-1, TRK-2`), or
/// `None` when none does.
fn reason_for_issue(conn: &Connection, issue_id: i64) -> Result<Option<String>, StoreError> {
    let mut stmt = conn.prepare(concat!(
        "SELECT p.key, b.number, bc.state_type
         FROM issue b
         JOIN project p ON p.id = b.project_id
         JOIN \"column\" bc ON bc.id = b.column_id
         WHERE (b.id IN (SELECT l.from_issue_id FROM issue_link l
                         WHERE l.kind = 'blocks' AND l.to_issue_id = ?1)
                OR b.id IN (",
        blockers_above!("?1"),
        ")) AND ",
        holding!(),
        " ORDER BY b.number"
    ))?;
    let names = stmt
        .query_map([issue_id], |row| {
            let key: String = row.get(0)?;
            let number: i64 = row.get(1)?;
            let state: String = row.get(2)?;
            let note = match state.as_str() {
                "completed" => " (change not integrated yet)",
                "canceled" => " (canceled)",
                _ => "",
            };
            Ok(format!("{key}-{number}{note}"))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok((!names.is_empty()).then(|| format!("blocked by {}", names.join(", "))))
}

/// Why this queued run waits for blockers, if it does.
fn queued_reason(conn: &Connection, run_id: i64) -> Result<Option<String>, StoreError> {
    let issue: Option<i64> = conn
        .query_row(
            &format!("SELECT q.issue_id FROM run q WHERE q.id = ?1 AND {WAITS}"),
            [run_id],
            |row| row.get(0),
        )
        .optional()?;
    match issue {
        Some(issue) => reason_for_issue(conn, issue),
        None => Ok(None),
    }
}

/// From when the queue-wait limit counts for a queued run; `None` while it
/// does not run out. Time spent waiting for blockers or for a cycle does not
/// count: the age starts again at the decision that followed the wait.
pub(crate) fn queue_age_from(
    conn: &Connection,
    run_id: i64,
    queued_at: i64,
) -> Result<Option<i64>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT e.time, EXISTS (SELECT 1 FROM json_each(e.payload_json, '$.blocks') j
                                WHERE json_extract(j.value, '$.gate') IN (?2, ?4))
         FROM event e
         WHERE e.entity_kind = 'run' AND e.entity_id = ?1 AND e.kind = ?3
         ORDER BY e.id DESC",
    )?;
    let decisions = stmt
        .query_map(
            params![
                run_id,
                BLOCKER_HOLD_GATE,
                crate::gates::DECIDED_EVENT,
                crate::cycles::CYCLE_HOLD_GATE
            ],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?)),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    // The newest decision still names a hold: either it holds the run, or it
    // has just cleared and this pass is about to write that down.
    Ok(match decisions.first() {
        Some(&(_, true)) => None,
        Some(&(at, false)) if decisions.iter().any(|d| d.1) => Some(at.max(queued_at)),
        _ => Some(queued_at),
    })
}

/// The hold as an execution gate, guarding the start of a run. Asked about a
/// card it says whether a new run of it would wait; which runs are exempt is
/// decided for the queued run (see [`WAITS`]). A person lifts it with "Run
/// anyway" ([`crate::areas::override_hold`]).
pub struct BlockerHold;

impl Gate for BlockerHold {
    fn name(&self) -> &'static str {
        BLOCKER_HOLD_GATE
    }

    fn guards(&self, operation: Operation) -> bool {
        operation == Operation::StartRun
    }

    fn rechecked_on(&self) -> &'static [&'static str] {
        &[
            "issue.moved",
            "issue.archived",
            "issue.updated",
            "link.removed",
            "change.state_changed",
            "run.finished",
            "project.updated",
        ]
    }

    fn check(
        &self,
        conn: &Connection,
        _: Operation,
        subject: &Subject,
    ) -> Result<Verdict, StoreError> {
        let reason = match *subject {
            Subject::Issue { issue_id, .. } => reason_for_issue(conn, issue_id)?,
            Subject::Run { run_id, .. } => queued_reason(conn, run_id)?,
            Subject::Firing { .. } | Subject::Move { .. } | Subject::Change { .. } => None,
        };
        Ok(match reason {
            None => Verdict::Allow,
            Some(reason) => Verdict::Block(Block {
                reason,
                owner: Owner::Runner,
                lasting: Lasting::Temporary,
                lift: Lift::Person,
            }),
        })
    }
}
