//! Queues validation runs when the policy says so. A consumer, [`CONSUMER`],
//! reads the event log; its cursor moves in the transaction that queues, and a
//! trigger queues one run per definition, revision and tested commit, so a
//! repeated event adds nothing.
//!
//! | Trigger | Event | What is tested |
//! |---|---|---|
//! | `revision` | `change.revision_added` | that revision |
//! | `task_completion` | `issue.moved` into a completed column | the task's newest revision |
//! | `initiative_completion` | `initiative.completed` | see below |
//! | `manual` | none: [`run_manual`] | the task's newest revision |
//!
//! At an initiative's completion one batch tests the newest integration result
//! among its completed tasks and *covers* the tasks integrated into the same
//! branch up to then: their work is in that commit, which is not to say each
//! was proven. A task whose newest revision is not in it (never integrated) is
//! tested on its own revision instead, so its checks are not dropped.
//!
//! [Workflows](crate::workflow_checks) can require definitions too; a trigger
//! queues what either asks for.
//!
//! The policy, such workflows and the definitions are the owner's, which is what lets these
//! runs execute without the owner starting each one. When a project's queue is
//! full the run is not queued and the task gets a `validation_run.skipped`
//! event `{definition, revision_id, trigger}`.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;

use crate::StoreError;
use crate::areas;
use crate::auth::Principal;
use crate::events::{self, Event, EventFilter, Start};
use crate::projects::{Rejection, emit, get_project, invalid, not_found};
use crate::test_definitions;
use crate::validation_policy::{self, Trigger};
use crate::validation_runs::{self, Queued, ValidationRun};
use crate::workflow_checks;

pub const CONSUMER: &str = "validation";
/// The most events one pass handles.
const BATCH: i64 = 50;

/// Creates the cursor if it is missing, at the newest event: history is not
/// replayed. Writing a policy does this, so a server without one has no
/// consumer.
pub fn register_consumer(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    events::register_consumer(tx, now, CONSUMER, Start::Latest).map(|_| ())
}

/// Whether a policy was written and the consumer is missing, as in a database
/// from before the triggers.
pub fn unregistered(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM validation_policy)
             AND NOT EXISTS (SELECT 1 FROM consumer_cursor WHERE name = ?1)",
        [CONSUMER],
        |row| row.get(0),
    )?)
}

/// Whether there is an event the consumer has not handled.
pub fn pending(conn: &Connection) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM consumer_cursor
                        WHERE name = ?1
                          AND last_event_id < (SELECT COALESCE(MAX(id), 0) FROM event))",
        [CONSUMER],
        |row| row.get(0),
    )?)
}

/// What one [`step`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Step {
    /// There may be more events to handle.
    pub more: bool,
    /// Runs queued.
    pub queued: usize,
}

/// Handles the next events after the cursor and moves it past them.
pub fn step(tx: &Transaction<'_>, now: i64) -> Result<Step, StoreError> {
    let cursor = events::get_cursor(tx, CONSUMER)?;
    let next = events::read_events(
        tx,
        cursor.last_event_id,
        Some(BATCH),
        &EventFilter::default(),
    )?;
    let Some(last) = next.last() else {
        return Ok(Step::default());
    };
    let mut queued = 0;
    for event in &next {
        queued += handle(tx, now, event)?;
    }
    events::ack_background(tx, now, CONSUMER, last.id)?;
    Ok(Step { more: true, queued })
}

/// Queues what one event makes due; handling it again queues nothing more.
/// Returns the number of runs queued.
pub fn handle(tx: &Transaction<'_>, now: i64, event: &Event) -> Result<usize, StoreError> {
    if event.payload["origin"] == "imported" {
        return Ok(0);
    }
    let Some(project_id) = event.project_id else {
        return Ok(0);
    };
    let trigger = match event.kind.as_str() {
        "change.revision_added" => Trigger::Revision,
        "issue.moved" => Trigger::TaskCompletion,
        "initiative.completed" => Trigger::InitiativeCompletion,
        _ => return Ok(0),
    };
    if !can_run(tx, project_id)?
        && !(has_repository(tx, project_id)?
            && workflow_checks::any(tx, project_id, Some(event.id))?)
    {
        return Ok(0);
    }
    match trigger {
        Trigger::Revision => on_revision(tx, now, project_id, event),
        Trigger::TaskCompletion => on_move(tx, now, project_id, event),
        _ => on_initiative(tx, now, project_id, event),
    }
}

/// A project without rules or without a repository has nothing the rules could
/// run.
pub(crate) fn can_run(conn: &Connection, project_id: i64) -> Result<bool, StoreError> {
    Ok(has_repository(conn, project_id)? && validation_policy::has_rules(conn, project_id)?)
}

pub(crate) fn has_repository(conn: &Connection, project_id: i64) -> Result<bool, StoreError> {
    Ok(conn
        .query_row(
            "SELECT repo_path IS NOT NULL FROM project WHERE id = ?1",
            [project_id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// One revision of a task's change and what it touched.
struct Work {
    issue_id: i64,
    change_id: i64,
    revision_id: i64,
    revision: String,
}

fn work_of(conn: &Connection, revision_id: i64) -> Result<Option<Work>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT c.issue_id, c.id, v.id, v.revision
             FROM change_revision v JOIN change c ON c.id = v.change_id WHERE v.id = ?1",
            [revision_id],
            |row| {
                Ok(Work {
                    issue_id: row.get(0)?,
                    change_id: row.get(1)?,
                    revision_id: row.get(2)?,
                    revision: row.get(3)?,
                })
            },
        )
        .optional()?)
}

fn newest_work(conn: &Connection, issue_id: i64) -> Result<Option<Work>, StoreError> {
    let id: Option<i64> = conn.query_row(
        "SELECT MAX(v.id) FROM change_revision v JOIN change c ON c.id = v.change_id
         WHERE c.issue_id = ?1 AND c.state <> 'abandoned'",
        [issue_id],
        |row| row.get(0),
    )?;
    match id {
        Some(id) => work_of(conn, id),
        None => Ok(None),
    }
}

/// The definitions due for the revisions matched by `column` = `id`: those of
/// the paths they changed, or of the task's declared areas when none are
/// recorded.
pub(crate) fn due_for(
    conn: &Connection,
    project_id: i64,
    issue_id: i64,
    column: &str,
    id: i64,
    trigger: Trigger,
) -> Result<Vec<i64>, StoreError> {
    due_with(conn, issue_id, column, id, |paths| {
        validation_policy::due(conn, project_id, issue_id, paths, trigger)
    })
}

/// What the rules ask for, and after them what the workflows that were on at
/// `event` require beyond that.
pub(crate) fn due_from_both(
    conn: &Connection,
    project_id: i64,
    issue_id: i64,
    column: &str,
    id: i64,
    trigger: Trigger,
    event: Option<i64>,
) -> Result<Vec<i64>, StoreError> {
    let mut due = due_for(conn, project_id, issue_id, column, id, trigger)?;
    if let Some(required) = workflow_checks::layers(conn, project_id, Some(issue_id), event)? {
        let more = due_with(conn, issue_id, column, id, |paths| {
            validation_policy::due_in(conn, project_id, &required.layers, paths, trigger)
        })?;
        for definition in more {
            if !due.contains(&definition) {
                due.push(definition);
            }
        }
    }
    Ok(due)
}

/// Asks `due` about the paths of the revisions matched by `column` = `id`.
fn due_with(
    conn: &Connection,
    issue_id: i64,
    column: &str,
    id: i64,
    ask: impl Fn(&[String]) -> Result<Vec<i64>, StoreError>,
) -> Result<Vec<i64>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT files, files_cut FROM change_revision WHERE {column} = ?1"
    ))?;
    let rows = stmt.query_map([id], |row| {
        Ok((row.get::<_, Option<String>>(0)?, row.get::<_, bool>(1)?))
    })?;
    let mut paths: Vec<String> = Vec::new();
    let mut partial = false;
    for row in rows {
        let (files, cut) = row?;
        let files: Vec<String> = files
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        partial |= cut || files.is_empty();
        paths.extend(files);
    }
    paths.sort();
    paths.dedup();
    // With part of the change unknown, what the task declares counts too.
    if partial {
        paths.extend(areas::effective_of_issue(conn, issue_id)?);
    }
    let mut due = ask(&paths)?;
    if partial && !paths.is_empty() {
        for more in ask(&[])? {
            if !due.contains(&more) {
                due.push(more);
            }
        }
    }
    Ok(due)
}

/// Queues one definition for a trigger. `None` when the queue is full.
#[allow(clippy::too_many_arguments)]
fn queue(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    definition_id: i64,
    revision_id: i64,
    trigger: Trigger,
    tested: Option<&str>,
) -> Result<Option<(i64, bool)>, StoreError> {
    let key: String = tx.query_row(
        "SELECT key FROM project WHERE id = ?1",
        [project_id],
        |row| row.get(0),
    )?;
    let definition = test_definitions::get(tx, &key, definition_id)?;
    let run = Queued {
        project_id,
        definition: &definition,
        revision_id,
        trigger: Some(trigger),
        tested,
    };
    if let Some(id) = validation_runs::queued_before(tx, &run)? {
        return Ok(Some((id, false)));
    }
    if validation_runs::full(tx, project_id)? {
        return Ok(None);
    }
    Ok(Some((validation_runs::insert(tx, now, actor, &run)?, true)))
}

/// The newest revision of a task's change that is not abandoned.
pub(crate) fn newest_revision(conn: &Connection, issue_id: i64) -> Result<Option<i64>, StoreError> {
    Ok(newest_work(conn, issue_id)?.map(|work| work.revision_id))
}

/// Queues a definition for a workflow's test block, or finds the run such a
/// block queued before for the same revision.
pub(crate) fn queue_for_workflow(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    definition_id: i64,
    revision_id: i64,
) -> Result<i64, StoreError> {
    let trigger = Trigger::Workflow;
    let found = queue(
        tx,
        now,
        actor,
        project_id,
        definition_id,
        revision_id,
        trigger,
        None,
    )?;
    Ok(found.ok_or_else(validation_runs::queue_full)?.0)
}

/// Queues `definitions` for an automatic trigger, covering `covers`.
#[allow(clippy::too_many_arguments)]
fn queue_all(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    definitions: &[i64],
    anchor: &Work,
    trigger: Trigger,
    tested: Option<&str>,
    covers: &[i64],
) -> Result<usize, StoreError> {
    if definitions.is_empty() {
        return Ok(0);
    }
    let actor = crate::automations::actor_principal(tx, now)?;
    let mut queued = 0;
    for &definition in definitions {
        let found = queue(
            tx,
            now,
            &actor,
            project_id,
            definition,
            anchor.revision_id,
            trigger,
            tested,
        )?;
        match found {
            Some((id, true)) => {
                for issue_id in covers {
                    tx.execute(
                        "INSERT INTO validation_run_covers (run_id, issue_id) VALUES (?1, ?2)",
                        params![id, issue_id],
                    )?;
                }
                queued += 1;
            }
            Some((_, false)) => {}
            None => {
                let name: String = tx.query_row(
                    "SELECT name FROM test_definition WHERE id = ?1",
                    [definition],
                    |row| row.get(0),
                )?;
                emit(
                    tx,
                    now,
                    &actor,
                    project_id,
                    "issue",
                    anchor.issue_id,
                    "validation_run.skipped",
                    &json!({
                        "definition": name,
                        "revision_id": anchor.revision_id,
                        "trigger": trigger,
                    }),
                )?;
            }
        }
    }
    Ok(queued)
}

fn on_revision(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    event: &Event,
) -> Result<usize, StoreError> {
    let Some(revision_id) = event.payload["revision_id"].as_i64() else {
        return Ok(0);
    };
    let Some(work) = work_of(tx, revision_id)? else {
        return Ok(0);
    };
    let due = due_from_both(
        tx,
        project_id,
        work.issue_id,
        "id",
        work.revision_id,
        Trigger::Revision,
        Some(event.id),
    )?;
    queue_all(
        tx,
        now,
        project_id,
        &due,
        &work,
        Trigger::Revision,
        None,
        &[],
    )
}

fn state_of(conn: &Connection, column: &serde_json::Value) -> Result<Option<String>, StoreError> {
    let Some(id) = column.as_i64() else {
        return Ok(None);
    };
    Ok(conn
        .query_row(
            "SELECT state_type FROM \"column\" WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .optional()?)
}

fn on_move(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    event: &Event,
) -> Result<usize, StoreError> {
    let completed = |side: &str| -> Result<bool, StoreError> {
        Ok(state_of(tx, &event.payload[side]["column_id"])?.as_deref() == Some("completed"))
    };
    if !completed("to")? || completed("from")? {
        return Ok(0);
    }
    let Some(work) = newest_work(tx, event.entity_id)? else {
        return Ok(0);
    };
    let trigger = Trigger::TaskCompletion;
    let due = due_from_both(
        tx,
        project_id,
        work.issue_id,
        "change_id",
        work.change_id,
        trigger,
        Some(event.id),
    )?;
    queue_all(tx, now, project_id, &due, &work, trigger, None, &[])
}

/// An integration that holds a task's newest revision.
struct Integrated {
    target: String,
    result: String,
    at: (i64, i64),
}

fn integrated(conn: &Connection, work: &Work) -> Result<Option<Integrated>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT target, result, updated, id FROM change_integration
             WHERE change_id = ?1 AND revision = ?2 AND state = 'integrated'
               AND result IS NOT NULL
             ORDER BY updated DESC, id DESC LIMIT 1",
            params![work.change_id, work.revision],
            |row| {
                Ok(Integrated {
                    target: row.get(0)?,
                    result: row.get(1)?,
                    at: (row.get(2)?, row.get(3)?),
                })
            },
        )
        .optional()?)
}

fn on_initiative(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    event: &Event,
) -> Result<usize, StoreError> {
    let trigger = Trigger::InitiativeCompletion;
    let mut tasks = Vec::new();
    for card in event.payload["cards"].as_array().into_iter().flatten() {
        if card["state_type"] != "completed" {
            continue;
        }
        let issue: Option<i64> = tx
            .query_row(
                "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
                params![project_id, card["number"].as_i64()],
                |row| row.get(0),
            )
            .optional()?;
        let Some(issue) = issue else { continue };
        if let Some(work) = newest_work(tx, issue)? {
            let merged = integrated(tx, &work)?;
            tasks.push((work, merged));
        }
    }
    let newest = tasks
        .iter()
        .filter_map(|(work, merged)| merged.as_ref().map(|m| (work, m)))
        .max_by_key(|(_, merged)| merged.at);

    let mut queued = 0;
    let mut covered = Vec::new();
    let mut batch = Vec::new();
    for (work, merged) in &tasks {
        let due = due_from_both(
            tx,
            project_id,
            work.issue_id,
            "change_id",
            work.change_id,
            trigger,
            Some(event.id),
        )?;
        let in_batch = newest
            .is_some_and(|(_, head)| merged.as_ref().is_some_and(|m| m.target == head.target));
        if in_batch {
            covered.push(work.issue_id);
            for definition in due {
                if !batch.contains(&definition) {
                    batch.push(definition);
                }
            }
        } else {
            let own = [work.issue_id];
            queued += queue_all(tx, now, project_id, &due, work, trigger, None, &own)?;
        }
    }
    if let Some((anchor, head)) = newest {
        queued += queue_all(
            tx,
            now,
            project_id,
            &batch,
            anchor,
            trigger,
            Some(&head.result),
            &covered,
        )?;
    }
    Ok(queued)
}

/// Queues one definition against a task's newest revision. Owner only.
pub fn run_on_newest(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    definition_id: i64,
) -> Result<ValidationRun, StoreError> {
    // Before the task is looked up, so that others learn nothing from a refusal.
    if !actor.is_owner() {
        return Err(
            Rejection::Forbidden("only the owner can start a validation run".into()).into(),
        );
    }
    let project = get_project(tx, project_key)?;
    let issue: i64 = tx
        .query_row(
            "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
            params![project.id, number],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| not_found("issue"))?;
    let work = newest_work(tx, issue)?.ok_or_else(|| invalid("the task has no revision"))?;
    let new = validation_runs::NewValidationRun {
        definition_id,
        revision_id: work.revision_id,
    };
    validation_runs::create(tx, now, actor, project_key, new)
}

/// Queues what the policy lists under `manual` for a task's newest revision,
/// and answers those runs, the ones queued before included. Owner only.
pub fn run_manual(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
) -> Result<Vec<ValidationRun>, StoreError> {
    if !actor.is_owner() {
        return Err(
            Rejection::Forbidden("only the owner can start a validation run".into()).into(),
        );
    }
    let project = get_project(tx, project_key)?;
    let issue: i64 = tx
        .query_row(
            "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
            params![project.id, number],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| not_found("issue"))?;
    if project.repo_path.is_none() {
        return Err(invalid(
            "the project has no repository to take the revision from",
        ));
    }
    let work = newest_work(tx, issue)?.ok_or_else(|| invalid("the task has no revision"))?;
    let due = due_from_both(
        tx,
        project.id,
        issue,
        "change_id",
        work.change_id,
        Trigger::Manual,
        None,
    )?;
    let mut runs = Vec::new();
    for definition in due {
        let (id, _) = queue(
            tx,
            now,
            actor,
            project.id,
            definition,
            work.revision_id,
            Trigger::Manual,
            None,
        )?
        .ok_or_else(validation_runs::queue_full)?;
        runs.push(validation_runs::by_id(tx, project.id, id)?);
    }
    Ok(runs)
}
