//! Work that belongs to another context: a task made there which blocks the
//! task that needs it, in one transaction.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::StoreError;
use crate::auth::Principal;
use crate::issues::{self, IssueDetail, NewIssue, Priority};
use crate::links;
use crate::projects::{get_project, invalid};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FollowUp {
    /// The context that is to do the work.
    pub context_id: i64,
    pub title: String,
    pub description: Option<String>,
    /// Defaults to the waiting task's type.
    pub type_id: Option<i64>,
    pub priority: Option<Priority>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Made {
    /// `false`: the open task asked for before is returned.
    pub created: bool,
    pub issue: IssueDetail,
}

/// Asks `wanted.context_id` for work that task `number` waits on. Asking again
/// with the same context and title returns the task already made while it is
/// open, so a repeat without a request id makes no second one.
pub fn create(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    number: i64,
    wanted: FollowUp,
) -> Result<Made, StoreError> {
    let waiting = issues::get_issue(tx, key, number)?.issue;
    let project = get_project(tx, key)?;
    crate::project_contexts::check_tag(tx, project.id, wanted.context_id)?;
    if waiting.context_id == Some(wanted.context_id) {
        return Err(invalid(
            "that is this task's own context; a follow-up is for work in another one",
        ));
    }
    let open: Option<i64> = tx
        .query_row(
            "SELECT n.number FROM issue_link l
             JOIN issue n ON n.id = l.from_issue_id
             JOIN \"column\" c ON c.id = n.column_id
             WHERE l.to_issue_id = ?1 AND l.kind = 'blocks' AND n.context_id = ?2
               AND n.title = ?3 AND n.archived = 0
               AND c.state_type NOT IN ('completed', 'canceled')
             ORDER BY n.number LIMIT 1",
            params![waiting.id, wanted.context_id, wanted.title.trim()],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(found) = open {
        return Ok(Made {
            created: false,
            issue: issues::get_issue(tx, key, found)?,
        });
    }
    let new = NewIssue {
        title: wanted.title,
        description: wanted.description,
        type_id: wanted.type_id.or(Some(waiting.type_id)),
        context_id: Some(wanted.context_id),
        priority: wanted.priority,
        ..NewIssue::default()
    };
    let made = issues::create_issue(tx, now, actor, key, new)?.issue.number;
    links::add_blocker(tx, now, actor, key, number, made)?;
    Ok(Made {
        created: true,
        issue: issues::get_issue(tx, key, made)?,
    })
}

/// What the first message of a run on the task says about asking other
/// contexts for work; `None` when the task has no context or there is no other.
pub(crate) fn statement(
    conn: &Connection,
    project_id: i64,
    number: i64,
) -> Result<Option<String>, StoreError> {
    let task: Option<String> = conn
        .query_row(
            "SELECT p.key || '-' || i.number FROM issue i
             JOIN project p ON p.id = i.project_id
             JOIN project_context c ON c.id = i.context_id AND c.archived = 0
             WHERE i.project_id = ?1 AND i.number = ?2",
            [project_id, number],
            |row| row.get(0),
        )
        .optional()?;
    let Some(task) = task else {
        return Ok(None);
    };
    let mut stmt = conn.prepare(
        "SELECT c.name, c.id, c.owns FROM project_context c
         JOIN issue i ON i.project_id = c.project_id
         WHERE i.project_id = ?1 AND i.number = ?2 AND c.archived = 0 AND c.id <> i.context_id
         ORDER BY c.name, c.id",
    )?;
    let others = stmt
        .query_map([project_id, number], |row| {
            let owns: String = row.get(2)?;
            let owns = if owns.is_empty() {
                owns
            } else {
                format!(": {owns}")
            };
            Ok(format!(
                "- {} (context_id {}){owns}",
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    if others.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "## Work in other contexts\nThe other contexts of this project:\n{}\n\
         If {task} needs a change that belongs to one of them, ask for it: call \
         `create_follow_up` with issue {task}, that context_id, a title and what is needed and \
         why. It makes the task there and {task} waits on it. Say so in a comment and finish \
         what you can without it.",
        others.join("\n")
    )))
}
