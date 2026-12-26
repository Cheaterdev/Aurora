//! Work that belongs to another context: a task made there which blocks the
//! task that needs it, in one transaction.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::StoreError;
use crate::auth::Principal;
use crate::issues::{self, IssueDetail, NewIssue, Priority};
use crate::links;
use crate::projects::{get_project, invalid};
use crate::teams::{self, Named};

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FollowUp {
    /// The team that is to do the work, by user id or name.
    pub team: Option<Named>,
    /// The context that is to do the work. Without `team` it is required; with
    /// one it picks among the areas the team owns here.
    pub context_id: Option<i64>,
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

/// The context the task for `team` gets: the area it owns in the project, if
/// any. `wanted` picks one when it owns several.
pub(crate) fn area_of(
    conn: &Connection,
    team: i64,
    project_id: i64,
    wanted: Option<i64>,
) -> Result<Option<i64>, StoreError> {
    let owned = conn
        .prepare(
            "SELECT id FROM project_context
             WHERE team_user_id = ?1 AND project_id = ?2 AND archived = 0 ORDER BY id",
        )?
        .query_map([team, project_id], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    match (wanted, owned.as_slice()) {
        (Some(id), _) if owned.contains(&id) => Ok(Some(id)),
        (Some(id), _) => Err(invalid(format!(
            "context {id} is not an area of that team in this project"
        ))),
        (None, []) => Ok(None),
        (None, [only]) => Ok(Some(*only)),
        (None, _) => Err(invalid(format!(
            "that team owns several areas here; say which with context_id, one of {owned:?}"
        ))),
    }
}

/// Asks a team, or the context `wanted.context_id`, for work that task `number`
/// waits on. Asking the same again with the same title returns the task already
/// made while it is open, so a repeat without a request id makes no second one.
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
    let team = wanted
        .team
        .as_ref()
        .map(|named| teams::find(tx, named))
        .transpose()?;
    let context = match (team, wanted.context_id) {
        (Some(team), context) => area_of(tx, team, project.id, context)?,
        (None, Some(context)) => {
            crate::project_contexts::check_tag(tx, project.id, context)?;
            Some(context)
        }
        (None, None) => return Err(invalid("say whom to ask: team or context_id")),
    };
    if context.is_some() && waiting.context_id == context {
        return Err(invalid(
            "that is this task's own context; a follow-up is for work in another one",
        ));
    }
    if context.is_none() && team == waiting.assignee_id {
        return Err(invalid(
            "that is this task's own team; a follow-up is for work of another one",
        ));
    }
    let open: Option<i64> = tx
        .query_row(
            "SELECT n.number FROM issue_link l
             JOIN issue n ON n.id = l.from_issue_id
             JOIN \"column\" c ON c.id = n.column_id
             WHERE l.to_issue_id = ?1 AND l.kind = 'blocks' AND n.context_id IS ?2
               AND (?4 IS NULL OR n.assignee_id = ?4)
               AND n.title = ?3 AND n.archived = 0
               AND c.state_type NOT IN ('completed', 'canceled')
             ORDER BY n.number LIMIT 1",
            params![waiting.id, context, wanted.title.trim(), team],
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
        context_id: context,
        assignee_id: team,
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
    own: Option<i64>,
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
           AND c.id IS NOT ?3
         ORDER BY c.name, c.id",
    )?;
    let others = stmt
        .query_map(params![project_id, number, own], |row| {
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
