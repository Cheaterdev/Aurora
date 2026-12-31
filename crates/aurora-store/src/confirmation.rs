//! Human confirmation: a card whose result is a visual or manual judgment waits
//! for a person instead of being closed by an agent.
//!
//! A person marks a card as needing confirmation (`required`). When an agent
//! then tries to move it into a completed column, the move is refused and the
//! card becomes `ready`: the agent's note says exactly what to look at, and one
//! comment and one `issue.ready_for_confirmation` event record it (see
//! [`crate::completion::settle_move`]). The card stays in its column; Aurora
//! has no separate review column kind, so "ready" is this state, not a place.
//! Only a person can then [`confirm`] (which moves the card to a completed
//! column) or [`send_back`] (which asks for more work and makes it `required`
//! again). Agents can neither mark, unmark, confirm nor send back.
//!
//! A person who moves the card into a completed column by hand confirms it.
//!
//! A finished card that nothing can review becomes `ready` by itself, marked
//! or not; a marked one that is reviewed becomes `ready` once the review
//! passed (see [`crate::card_review`]).
//!
//! The rule is the execution gate [`NeedsPerson`]; the completion policy asks
//! it where it always checked the rule.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::json;

use crate::StoreError;
use crate::auth::{Principal, Role};
use crate::comments::{self, NewComment};
use crate::completion::Refusal;
use crate::gates::{self, Block, Gate, Lasting, Lift, Mover, Operation, Owner, Subject, Verdict};
use crate::issues::{self, IssueDetail, MoveTarget};
use crate::projects::{
    Rejection, StateType, conflict, emit, emit_as, get_project, invalid, not_found,
};

pub const MAX_NOTE_CHARS: usize = 4000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Not marked.
    None,
    Required,
    Ready,
    Confirmed,
}

impl State {
    fn parse(text: &str) -> State {
        match text {
            "required" => State::Required,
            "ready" => State::Ready,
            "confirmed" => State::Confirmed,
            _ => State::None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            State::None => "none",
            State::Required => "required",
            State::Ready => "ready",
            State::Confirmed => "confirmed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Confirmation {
    pub state: State,
    /// What to look at, as the agent wrote it when it finished.
    pub note: String,
    pub changed: Option<i64>,
}

fn person_only(actor: &Principal, what: &str) -> Result<(), StoreError> {
    if actor.role == Role::Agent {
        return Err(Rejection::Forbidden(format!("only a person can {what}")).into());
    }
    Ok(())
}

fn issue_id(conn: &Connection, project_id: i64, number: i64) -> Result<i64, StoreError> {
    conn.query_row(
        "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
        [project_id, number],
        |row| row.get(0),
    )
    .optional()?
    .ok_or_else(|| not_found("issue"))
}

fn row(conn: &Connection, issue_id: i64) -> Result<Option<Confirmation>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT state, note, changed FROM issue_confirmation WHERE issue_id = ?1",
            [issue_id],
            |row| {
                Ok(Confirmation {
                    state: State::parse(&row.get::<_, String>(0)?),
                    note: row.get(1)?,
                    changed: Some(row.get(2)?),
                })
            },
        )
        .optional()?)
}

pub fn get_confirmation(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<Confirmation, StoreError> {
    let project = get_project(conn, project_key)?;
    let id = issue_id(conn, project.id, number)?;
    Ok(row(conn, id)?.unwrap_or(Confirmation {
        state: State::None,
        note: String::new(),
        changed: None,
    }))
}

/// Whether an agent's move of this card into a completed column has to wait
/// for a person.
pub(crate) fn awaits_person(conn: &Connection, issue_id: i64) -> Result<bool, StoreError> {
    Ok(row(conn, issue_id)?.is_some_and(|c| c.state != State::Confirmed))
}

/// Confirmation as an execution gate, guarding card moves: an agent's move of
/// a card that needs confirmation into a completed column waits for a person.
/// Only a person lifts it, by confirming the card or moving it there by hand.
pub struct NeedsPerson;

/// The name of [`NeedsPerson`] in decision events.
pub const CONFIRMATION_GATE: &str = "confirmation";

impl Gate for NeedsPerson {
    fn name(&self) -> &'static str {
        CONFIRMATION_GATE
    }

    fn guards(&self, operation: Operation) -> bool {
        operation == Operation::MoveCard
    }

    fn check(
        &self,
        conn: &Connection,
        _: Operation,
        subject: &Subject,
    ) -> Result<Verdict, StoreError> {
        let Subject::Move {
            issue_id,
            from_column,
            to_column,
            mover,
            ..
        } = *subject
        else {
            return Ok(Verdict::Allow);
        };
        if !mover.agent || !completed(conn, Some(to_column))? || completed(conn, from_column)? {
            return Ok(Verdict::Allow);
        }
        if !awaits_person(conn, issue_id)? {
            return Ok(Verdict::Allow);
        }
        Ok(Verdict::Block(Block {
            reason: Refusal::Confirmation {
                note: String::new(),
            }
            .message(),
            owner: Owner::Completion,
            lasting: Lasting::Permanent,
            lift: Lift::Person,
        }))
    }
}

/// Whether `column` is of the completed kind; `false` for no column.
fn completed(conn: &Connection, column: Option<i64>) -> Result<bool, StoreError> {
    let Some(column) = column else {
        return Ok(false);
    };
    let state: Option<StateType> = conn
        .query_row(
            "SELECT state_type FROM \"column\" WHERE id = ?1",
            [column],
            |row| row.get(0),
        )
        .optional()?;
    Ok(state == Some(StateType::Completed))
}

/// Whether the gate [`NeedsPerson`] stops `actor` moving the card from
/// `from_column` into `to_column`.
pub(crate) fn stops_move(
    conn: &Connection,
    actor: &Principal,
    project_id: i64,
    issue_id: i64,
    from_column: i64,
    to_column: i64,
) -> Result<bool, StoreError> {
    let decision = gates::evaluate_with(
        &[&NeedsPerson],
        conn,
        Operation::MoveCard,
        Subject::Move {
            project_id,
            issue_id,
            from_column: Some(from_column),
            to_column,
            mover: Mover::of(actor),
        },
    )?;
    Ok(!decision.allowed())
}

/// A person moved the card into a completed column: that confirms it. `true`
/// when there was something to confirm.
pub(crate) fn confirmed_by_move(
    conn: &Connection,
    now: i64,
    issue_id: i64,
) -> Result<bool, StoreError> {
    Ok(conn.execute(
        "UPDATE issue_confirmation SET state = 'confirmed', changed = ?1
         WHERE issue_id = ?2 AND state <> 'confirmed'",
        params![now, issue_id],
    )? > 0)
}

/// The note an agent gives when it finishes, checked.
pub(crate) fn clean_note(note: Option<&str>) -> Result<String, StoreError> {
    let note = note.map(str::trim).unwrap_or_default();
    if note.is_empty() {
        return Err(invalid(
            "this card needs a person to confirm it: give a note saying exactly what to look at",
        ));
    }
    if note.chars().count() > MAX_NOTE_CHARS {
        return Err(invalid(format!(
            "the note is at most {MAX_NOTE_CHARS} characters"
        )));
    }
    Ok(note.to_string())
}

pub(crate) fn mark_ready(
    conn: &Connection,
    now: i64,
    issue_id: i64,
    note: &str,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE issue_confirmation SET state = 'ready', note = ?1, changed = ?2
         WHERE issue_id = ?3",
        params![note, now, issue_id],
    )?;
    Ok(())
}

/// A card a run reports finished, and who reports it.
pub(crate) struct Built {
    pub issue_id: i64,
    pub agent: String,
}

/// The card of the run `run_id`, when its work has begun (or the run made a
/// commit). `None` for a card the run did something else with, such as triage.
pub(crate) fn built_card(
    conn: &Connection,
    run_id: i64,
    committed: bool,
) -> Result<Option<Built>, StoreError> {
    let found: Option<(i64, StateType, String)> = conn
        .query_row(
            "SELECT i.id, c.state_type, u.name
             FROM run r
             JOIN issue i ON i.id = r.issue_id
             JOIN \"column\" c ON c.id = i.column_id
             JOIN agent a ON a.id = r.agent_id
             JOIN user u ON u.id = a.user_id
             WHERE r.id = ?1 AND i.archived = 0",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    Ok(found
        .filter(|(_, column, _)| {
            *column == StateType::Started || (*column == StateType::Unstarted && committed)
        })
        .map(|(issue_id, _, agent)| Built { issue_id, agent }))
}

/// Puts the card before a person, marked or not, with `note` on what to look
/// at. An earlier note that still waits stays.
pub(crate) fn hand_over(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    issue_id: i64,
    note: &str,
    run_id: Option<i64>,
) -> Result<(), StoreError> {
    let changed = tx.execute(
        "INSERT INTO issue_confirmation (issue_id, state, note, changed)
         VALUES (?1, 'ready', ?2, ?3)
         ON CONFLICT (issue_id) DO UPDATE SET
             state = 'ready', note = excluded.note, changed = excluded.changed
         WHERE issue_confirmation.state <> 'ready'",
        params![issue_id, note, now],
    )?;
    if changed > 0 {
        let project_id: i64 = tx.query_row(
            "SELECT project_id FROM issue WHERE id = ?1",
            [issue_id],
            |row| row.get(0),
        )?;
        emit_as(
            tx,
            now,
            actor,
            Some(project_id),
            "issue",
            issue_id,
            "issue.ready_for_confirmation",
            &json!({ "state": "ready_for_confirmation", "run_id": run_id }),
        )?;
    }
    Ok(())
}

/// A review comes first: a card that already waits for a person goes back to
/// only needing one, with its note kept.
pub(crate) fn hold_for_review(
    conn: &Connection,
    now: i64,
    issue_id: i64,
) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE issue_confirmation SET state = 'required', changed = ?1
         WHERE issue_id = ?2 AND state = 'ready'",
        params![now, issue_id],
    )?;
    Ok(())
}

/// The card's work goes back to its builder: nothing waits for a person now.
pub(crate) fn reopened(conn: &Connection, now: i64, issue_id: i64) -> Result<(), StoreError> {
    conn.execute(
        "UPDATE issue_confirmation SET state = 'required', note = '', changed = ?1
         WHERE issue_id = ?2 AND state = 'ready'",
        params![now, issue_id],
    )?;
    Ok(())
}

/// The review passed: a card marked as needing a person now waits for one.
pub(crate) fn review_passed(
    tx: &Transaction<'_>,
    now: i64,
    issue_id: i64,
) -> Result<(), StoreError> {
    let marked: Option<String> = tx
        .query_row(
            "SELECT note FROM issue_confirmation WHERE issue_id = ?1 AND state = 'required'",
            [issue_id],
            |row| row.get(0),
        )
        .optional()?;
    match marked {
        Some(note) if note.is_empty() => hand_over(
            tx,
            now,
            None,
            issue_id,
            "The review passed. This card needs a person to confirm it: look at the work.",
            None,
        ),
        Some(note) => hand_over(tx, now, None, issue_id, &note, None),
        None => Ok(()),
    }
}

/// A later run on the card says the task is not finished after all: there is
/// nothing to confirm until it is.
pub(crate) fn unfinished(tx: &Transaction<'_>, now: i64, run_id: i64) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE issue_confirmation SET state = 'required', note = '', changed = ?1
         WHERE state = 'ready' AND issue_id = (SELECT issue_id FROM run WHERE id = ?2)",
        params![now, run_id],
    )?;
    Ok(())
}

/// A person marks the card as needing confirmation, or removes the mark.
/// Repeating the same request changes nothing and writes no event.
pub fn set_required(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    required: bool,
) -> Result<Confirmation, StoreError> {
    person_only(actor, "mark a card as needing confirmation")?;
    let project = get_project(tx, project_key)?;
    let id = issue_id(tx, project.id, number)?;
    let current = row(tx, id)?;
    let changed = if required {
        match current.as_ref().map(|c| c.state) {
            Some(State::Required | State::Ready) => false,
            _ => {
                tx.execute(
                    "INSERT INTO issue_confirmation (issue_id, state, note, changed)
                     VALUES (?1, 'required', '', ?2)
                     ON CONFLICT (issue_id) DO UPDATE SET
                         state = 'required', note = '', changed = excluded.changed",
                    params![id, now],
                )?;
                true
            }
        }
    } else {
        tx.execute("DELETE FROM issue_confirmation WHERE issue_id = ?1", [id])? > 0
    };
    if changed {
        emit(
            tx,
            now,
            actor,
            project.id,
            "issue",
            id,
            "issue.confirmation_required",
            &json!({ "required": required }),
        )?;
    }
    get_confirmation(tx, project_key, number)
}

/// A person accepts what the agent finished: the card becomes confirmed and
/// moves into a completed column (`column_id`, else the first one).
pub fn confirm(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    column_id: Option<i64>,
) -> Result<IssueDetail, StoreError> {
    person_only(actor, "confirm a card")?;
    let project = get_project(tx, project_key)?;
    let id = issue_id(tx, project.id, number)?;
    if row(tx, id)?.map(|c| c.state) != Some(State::Ready) {
        return Err(conflict(
            "nothing is waiting for confirmation on this card: an agent has to finish it first",
        ));
    }
    let completed = |column: i64| -> Result<bool, StoreError> {
        Ok(tx
            .query_row(
                "SELECT 1 FROM \"column\"
                 WHERE id = ?1 AND project_id = ?2 AND state_type = 'completed'",
                [column, project.id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    };
    let target = match column_id {
        Some(column) if completed(column)? => column,
        Some(_) => {
            return Err(invalid(
                "column_id is not a completed column of this project",
            ));
        }
        None => tx
            .query_row(
                "SELECT id FROM \"column\" WHERE project_id = ?1 AND state_type = 'completed'
                 ORDER BY position, id LIMIT 1",
                [project.id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(|| invalid("the project has no completed column"))?,
    };
    let current: i64 = tx.query_row("SELECT column_id FROM issue WHERE id = ?1", [id], |row| {
        row.get(0)
    })?;
    confirmed_by_move(tx, now, id)?;
    if !completed(current)? {
        issues::move_issue(
            tx,
            now,
            actor,
            project_key,
            number,
            MoveTarget {
                column_id: target,
                ..MoveTarget::default()
            },
        )?;
    }
    emit(
        tx,
        now,
        actor,
        project.id,
        "issue",
        id,
        "issue.confirmed",
        &json!({ "column_id": target }),
    )?;
    issues::get_issue(tx, project_key, number)
}

/// A person is not satisfied: the reason becomes a comment, the card is
/// `required` again and stays where it is for the agent to continue.
pub fn send_back(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    reason: &str,
) -> Result<Confirmation, StoreError> {
    person_only(actor, "send a card back")?;
    let project = get_project(tx, project_key)?;
    let id = issue_id(tx, project.id, number)?;
    if row(tx, id)?.map(|c| c.state) != Some(State::Ready) {
        return Err(conflict(
            "nothing is waiting for confirmation on this card: an agent has to finish it first",
        ));
    }
    comments::add_comment(
        tx,
        now,
        actor,
        project_key,
        number,
        NewComment {
            body: reason.to_string(),
            parent: None,
        },
    )?;
    tx.execute(
        "UPDATE issue_confirmation SET state = 'required', note = '', changed = ?1
         WHERE issue_id = ?2",
        params![now, id],
    )?;
    emit(
        tx,
        now,
        actor,
        project.id,
        "issue",
        id,
        "issue.sent_back",
        &json!({ "state": State::Required.as_str() }),
    )?;
    get_confirmation(tx, project_key, number)
}
