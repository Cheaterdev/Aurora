//! A card with subtasks is never built: its state follows theirs. When the last
//! subtask of a card that has no card above it is completed, an agent checks
//! the whole result, and only a passed check completes the card. A card whose
//! work is one task is completed with it: there is no whole beyond that task.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;

use crate::StoreError;
use crate::auth::{Principal, Role, Scope};
use crate::comments::{self, NewComment};
use crate::projects::{Rejection, StateType, emit_as};
use crate::runs::{self, Created, RunStatus};
use crate::workflow_plan::PlanVerdict;
use crate::{card_chats, issues};

/// The most of a failed check's reasons a comment repeats.
const REASON_CHARS: usize = 1000;

/// Starts the run that checks card `number`; the server renders and launches it.
pub trait CheckStarter {
    fn start_check(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        agent_id: i64,
        project: &str,
        number: i64,
        message: String,
    ) -> Result<Created, StoreError>;
}

/// Subtasks that are neither archived nor canceled.
pub(crate) fn has_subtasks(conn: &Connection, issue_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM issue s JOIN \"column\" c ON c.id = s.column_id
                        WHERE s.parent_id = ?1 AND s.archived = 0 AND c.state_type <> ?2)",
        params![issue_id, StateType::Canceled],
        |row| row.get(0),
    )?)
}

/// Whether all the card's work is one task, so that the review of that task
/// covered the whole: one subtask, not split into several itself.
pub(crate) fn one_task(conn: &Connection, issue_id: i64) -> Result<bool, StoreError> {
    let subtasks = conn
        .prepare(
            "SELECT s.id FROM issue s JOIN \"column\" c ON c.id = s.column_id
             WHERE s.parent_id = ?1 AND s.archived = 0 AND c.state_type <> ?2 LIMIT 2",
        )?
        .query_map(params![issue_id, StateType::Canceled], |row| row.get(0))?
        .collect::<Result<Vec<i64>, _>>()?;
    Ok(match subtasks[..] {
        [only] => !has_subtasks(conn, only)? || one_task(conn, only)?,
        _ => false,
    })
}

/// Whether the card's whole result is being checked right now.
pub(crate) fn is_checking(conn: &Connection, issue_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM whole_check WHERE issue_id = ?1 AND state = 'running')",
        [issue_id],
        |row| row.get(0),
    )?)
}

/// Why no run may build the card, if so.
pub(crate) fn refusal(conn: &Connection, issue_id: i64) -> Result<Option<String>, StoreError> {
    Ok(has_subtasks(conn, issue_id)?.then(|| {
        "a card with subtasks is not built itself: start its subtasks, and it follows them"
            .to_string()
    }))
}

struct Parent {
    project_id: i64,
    parent: Option<i64>,
    column_id: i64,
    state: StateType,
    archived: bool,
}

fn parent_row(conn: &Connection, id: i64) -> Result<Option<Parent>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT i.project_id, i.parent_id, i.column_id, c.state_type, i.archived
             FROM issue i JOIN \"column\" c ON c.id = i.column_id WHERE i.id = ?1",
            [id],
            |row| {
                Ok(Parent {
                    project_id: row.get(0)?,
                    parent: row.get(1)?,
                    column_id: row.get(2)?,
                    state: row.get(3)?,
                    archived: row.get(4)?,
                })
            },
        )
        .optional()?)
}

fn column_of(
    conn: &Connection,
    project_id: i64,
    state: StateType,
) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT id FROM \"column\" WHERE project_id = ?1 AND state_type = ?2
             ORDER BY position, id LIMIT 1",
            params![project_id, state],
            |row| row.get(0),
        )
        .optional()?)
}

/// Brings card `id`, and the cards above it, in line with their subtasks. Asked
/// after a subtask of it changed; `None` is no card. A card in the idea state or
/// canceled keeps its column.
pub(crate) fn follow(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    id: Option<i64>,
) -> Result<(), StoreError> {
    let Some(id) = id else {
        return Ok(());
    };
    let Some(card) = parent_row(tx, id)? else {
        return Ok(());
    };
    if card.archived || card.state.is_held() || card.state == StateType::Canceled {
        return Ok(());
    }
    let (total, done, under_way): (i64, i64, i64) = tx.query_row(
        "SELECT COUNT(*), COALESCE(SUM(c.state_type = ?3), 0),
                COALESCE(SUM(c.state_type IN (?3, ?4)), 0)
         FROM issue s JOIN \"column\" c ON c.id = s.column_id
         WHERE s.parent_id = ?1 AND s.archived = 0 AND c.state_type <> ?2",
        params![
            id,
            StateType::Canceled,
            StateType::Completed,
            StateType::Started
        ],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let all = total > 0 && done == total;
    if !all {
        tx.execute("DELETE FROM whole_check WHERE issue_id = ?1", [id])?;
    }
    if total == 0 {
        return Ok(());
    }
    let wanted = if all {
        if card.state == StateType::Completed {
            return Ok(());
        }
        // A check already asked for stands, though only one task is left.
        let asked: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM whole_check WHERE issue_id = ?1)",
            [id],
            |row| row.get(0),
        )?;
        if card.parent.is_none() && (asked || !one_task(tx, id)?) {
            tx.execute(
                "INSERT OR IGNORE INTO whole_check (issue_id, state, updated)
                 VALUES (?1, 'due', ?2)",
                params![id, now],
            )?;
            StateType::Started
        } else {
            StateType::Completed
        }
    } else if under_way > 0 {
        StateType::Started
    } else if matches!(card.state, StateType::Started | StateType::Completed) && !working(tx, id)? {
        StateType::Unstarted
    } else {
        return Ok(());
    };
    if card.state == wanted {
        return Ok(());
    }
    let mut column = column_of(tx, card.project_id, wanted)?;
    if column.is_none() && wanted == StateType::Unstarted {
        column = column_of(tx, card.project_id, StateType::Backlog)?;
    }
    match column {
        Some(column) => move_to(tx, now, actor, id, &card, column),
        None => Ok(()),
    }
}

/// Whether a run is at work on the card.
fn working(conn: &Connection, issue_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE issue_id = ?1 AND question_id IS NULL
                        AND status IN ('queued', 'starting', 'running'))",
        [issue_id],
        |row| row.get(0),
    )?)
}

/// Moves a card as its subtasks say. No gate on a person's or an agent's moves
/// is asked.
fn move_to(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    id: i64,
    card: &Parent,
    column: i64,
) -> Result<(), StoreError> {
    let (from, to) = issues::place_at_end(tx, now, id, column)?;
    crate::intake::end_triaging(tx, id)?;
    emit_as(
        tx,
        now,
        actor,
        Some(card.project_id),
        "issue",
        id,
        "issue.moved",
        &json!({
            "from": { "column_id": card.column_id, "position": from },
            "to": { "column_id": column, "position": to },
            "follows_subtasks": true,
        }),
    )?;
    follow(tx, now, actor, card.parent)
}

/// Whether [`step`] has anything to do.
pub fn pending(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM whole_check w WHERE w.state = 'due'
                 AND NOT EXISTS (SELECT 1 FROM run r WHERE r.issue_id = w.issue_id
                     AND r.question_id IS NULL AND r.status IN ('queued', 'starting', 'running'))
             OR w.state = 'running'
                 AND NOT EXISTS (SELECT 1 FROM run r WHERE r.issue_id = w.issue_id
                     AND r.question_id IS NULL AND r.status IN ('queued', 'starting', 'running')))",
        [],
        |row| row.get(0),
    )?)
}

struct Check {
    issue_id: i64,
    state: String,
    run_id: Option<i64>,
    project: String,
    project_id: i64,
    number: i64,
}

/// Starts the checks that are due and takes the verdicts of those that ended.
pub fn step(
    tx: &Transaction<'_>,
    now: i64,
    starter: &dyn CheckStarter,
) -> Result<Vec<Created>, StoreError> {
    let checks = tx
        .prepare(
            "SELECT w.issue_id, w.state, w.run_id, p.key, p.id, i.number
             FROM whole_check w JOIN issue i ON i.id = w.issue_id
             JOIN project p ON p.id = i.project_id
             WHERE w.state IN ('due', 'running') ORDER BY w.updated, w.issue_id",
        )?
        .query_map([], |row| {
            Ok(Check {
                issue_id: row.get(0)?,
                state: row.get(1)?,
                run_id: row.get(2)?,
                project: row.get(3)?,
                project_id: row.get(4)?,
                number: row.get(5)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut started = Vec::new();
    for check in checks {
        let Some(card) = parent_row(tx, check.issue_id)? else {
            continue;
        };
        // A person who finished, shelved or dropped the card has the last word.
        if card.archived || !matches!(card.state, StateType::Started | StateType::Unstarted) {
            tx.execute(
                "DELETE FROM whole_check WHERE issue_id = ?1",
                [check.issue_id],
            )?;
        } else if check.state == "running" {
            judge(tx, now, &check, &card)?;
        } else if !working(tx, check.issue_id)? {
            started.extend(begin(tx, now, starter, &check)?);
        }
    }
    Ok(started)
}

/// The team that checks: the project's planner, else whoever built last under
/// the card.
fn checker(conn: &Connection, check: &Check) -> Result<Option<i64>, StoreError> {
    let usable = |agent: i64| -> Result<bool, StoreError> {
        Ok(conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM agent a JOIN user u ON u.id = a.user_id
                 JOIN agent_project ap ON ap.agent_id = a.id
                 WHERE a.id = ?1 AND a.enabled = 1 AND u.disabled = 0 AND ap.project_id = ?2)",
            [agent, check.project_id],
            |row| row.get(0),
        )?)
    };
    if let Some(planner) = card_chats::planning::planner(conn, &check.project)?
        && usable(planner)?
    {
        return Ok(Some(planner));
    }
    let builder: Option<i64> = conn
        .query_row(
            "WITH RECURSIVE down (id, depth) AS (
                 SELECT ?1, 0
                 UNION ALL
                 SELECT i.id, down.depth + 1 FROM down JOIN issue i ON i.parent_id = down.id
                 WHERE down.depth < 64
             )
             SELECT r.agent_id FROM down JOIN run r ON r.issue_id = down.id
             WHERE r.status = 'succeeded' AND r.question_id IS NULL
             ORDER BY r.id DESC LIMIT 1",
            [check.issue_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match builder {
        Some(agent) if usable(agent)? => Some(agent),
        _ => None,
    })
}

fn message(check: &Check) -> String {
    let card = format!("{}-{}", check.project, check.number);
    format!(
        "Every subtask of {card} is completed. Check the whole result: read {card} and its \
         subtasks, then check that together they do what {card} asks, running the project's \
         checks as its instructions say. Do not change files and do not move any card.\n\n\
         Say in one comment on {card} what you checked and what you saw. End your answer with \
         a last line that is exactly `{}` if the whole result is right, or `{} <what is wrong>` \
         if it is not.",
        crate::workflow_plan::OK_LINE,
        crate::workflow_plan::REPLAN_MARKER,
    )
}

fn begin(
    tx: &Transaction<'_>,
    now: i64,
    starter: &dyn CheckStarter,
    check: &Check,
) -> Result<Option<Created>, StoreError> {
    let Some(agent) = checker(tx, check)? else {
        fail(tx, now, check, "no team in this project can check it")?;
        return Ok(None);
    };
    // Set first: the run is let onto a card with subtasks only while checking.
    set(tx, now, check.issue_id, "running", None)?;
    tx.execute_batch("SAVEPOINT whole_check")?;
    match starter.start_check(tx, now, agent, &check.project, check.number, message(check)) {
        Ok(created) => {
            tx.execute_batch("RELEASE whole_check")?;
            set(tx, now, check.issue_id, "running", Some(created.run.id))?;
            Ok(Some(created))
        }
        Err(StoreError::Rejected(why)) => {
            tx.execute_batch("ROLLBACK TO whole_check; RELEASE whole_check")?;
            fail(tx, now, check, &format!("it could not be started: {why}"))?;
            Ok(None)
        }
        Err(other) => Err(other),
    }
}

fn set(
    tx: &Transaction<'_>,
    now: i64,
    issue_id: i64,
    state: &str,
    run_id: Option<i64>,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE whole_check SET state = ?2, run_id = ?3, updated = ?4 WHERE issue_id = ?1",
        params![issue_id, state, run_id, now],
    )?;
    Ok(())
}

/// Reads how the check's run, or the restart that took its place, ended.
fn judge(tx: &Transaction<'_>, now: i64, check: &Check, card: &Parent) -> Result<(), StoreError> {
    let Some(mut run) = check.run_id else {
        return set(tx, now, check.issue_id, "due", None);
    };
    while let Some(next) = tx
        .query_row("SELECT id FROM run WHERE restart_of = ?1", [run], |row| {
            row.get(0)
        })
        .optional()?
    {
        run = next;
    }
    let found: Option<(RunStatus, Option<String>, i64)> = tx
        .query_row(
            "SELECT r.status, r.outcome_detail, a.user_id
             FROM run r JOIN agent a ON a.id = r.agent_id WHERE r.id = ?1",
            [run],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((status, detail, agent_user)) = found else {
        return set(tx, now, check.issue_id, "due", None);
    };
    if status.is_active() {
        return Ok(());
    }
    // A restart of the server judged nothing.
    if status == RunStatus::Interrupted {
        return set(tx, now, check.issue_id, "due", None);
    }
    let verdict = match (status, detail) {
        (RunStatus::Succeeded, Some(detail)) => {
            PlanVerdict::from_detail(&serde_json::from_str(&detail)?)
        }
        _ => None,
    };
    match verdict {
        Some(PlanVerdict::Ok) => {
            set(tx, now, check.issue_id, "passed", Some(run))?;
            match column_of(tx, card.project_id, StateType::Completed)? {
                Some(column) => move_to(tx, now, Some(agent_user), check.issue_id, card, column),
                None => Ok(()),
            }
        }
        Some(PlanVerdict::NeedsReplan(reasons)) => fail(tx, now, check, &reasons),
        None => fail(tx, now, check, &format!("run {run} gave no verdict")),
    }
}

/// Keeps the card open and tells the people.
fn fail(tx: &Transaction<'_>, now: i64, check: &Check, why: &str) -> Result<(), StoreError> {
    set(tx, now, check.issue_id, "failed", check.run_id)?;
    // Without '@' an agent's words mention nobody, so they start no run.
    let why: String = runs::redact_keys(&why.replace('@', ""))
        .chars()
        .take(REASON_CHARS)
        .collect();
    let body = format!(
        "[Aurora] The check of the whole feature did not pass: {why}. Add a task for what is \
         missing, or move the card to a completed column yourself."
    );
    emit_as(
        tx,
        now,
        None,
        Some(check.project_id),
        "issue",
        check.issue_id,
        "issue.check_failed",
        &json!({ "number": check.number }),
    )?;
    let event = crate::events::latest_event_id(tx)?;
    crate::notifications::add_for_pause(tx, now, event, Some(check.issue_id), &body)?;
    let owner: Option<i64> = tx
        .query_row(
            "SELECT id FROM user WHERE role = 'owner' AND disabled = 0 ORDER BY id LIMIT 1",
            [],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(user_id) = owner {
        let actor = Principal {
            user_id,
            role: Role::Owner,
            scope: Scope::Write,
        };
        comments::add_comment(
            tx,
            now,
            &actor,
            &check.project,
            check.number,
            NewComment { body, parent: None },
        )?;
    }
    Ok(())
}

/// An agent does not complete a card that has subtasks.
pub(crate) fn check_move(
    conn: &Connection,
    actor: &Principal,
    issue_id: i64,
    to_column: i64,
) -> Result<(), StoreError> {
    if actor.role != Role::Agent {
        return Ok(());
    }
    let to: StateType = conn.query_row(
        "SELECT state_type FROM \"column\" WHERE id = ?1",
        [to_column],
        |row| row.get(0),
    )?;
    if to == StateType::Completed && has_subtasks(conn, issue_id)? {
        return Err(Rejection::Forbidden(
            "a card with subtasks is completed by its subtasks and the check of the whole".into(),
        )
        .into());
    }
    Ok(())
}
