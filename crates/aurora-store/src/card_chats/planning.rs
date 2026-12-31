//! Planning in a chat: who the planner is, and what the run of a planning chat
//! may change.

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::Chat;
use crate::StoreError;
use crate::agents::{self, AgentPatch, NewAgent};
use crate::auth::{Principal, Role, Scope};
use crate::issues::{self, IssueDetail, IssuePatch, NewIssue};
use crate::projects::{Rejection, StateType, get_project, invalid};
use crate::teams::{self, Duty};

/// The name of the planner Aurora makes, when it is free.
const PLANNER_NAME: &str = "planner";

/// Stands for "the planner, which is yet to be made or added to the project".
pub const NEW_PLANNER: i64 = 0;

/// The team a planning chat of the project goes to by default: an agent id, or
/// [`NEW_PLANNER`]. `None` when the built-in planner is switched off and no
/// other team may create cards here.
pub fn planner(conn: &Connection, project: &str) -> Result<Option<i64>, StoreError> {
    let working: Option<i64> = conn
        .query_row(
            "SELECT a.id FROM agent a
             JOIN agent_project ap ON ap.agent_id = a.id JOIN project p ON p.id = ap.project_id
             WHERE p.key = ?1 AND a.creates_tasks = 1 AND a.enabled = 1
             ORDER BY a.builtin_planner DESC, a.id LIMIT 1",
            [project],
            |row| row.get(0),
        )
        .optional()?;
    if working.is_some() {
        return Ok(working);
    }
    Ok(match builtin(conn)? {
        Some((_, false)) => None,
        _ => Some(NEW_PLANNER),
    })
}

/// The built-in planner, and whether it is on and still has the right: what the
/// owner took away is not given back.
fn builtin(conn: &Connection) -> Result<Option<(i64, bool)>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT id, enabled AND creates_tasks FROM agent
             WHERE builtin_planner = 1 ORDER BY id LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

/// The person's chat with the project's planner on the card. The planner is
/// made from `defaults` the first time, and added to the project when it does
/// not work there yet.
pub fn open_planner(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    number: i64,
    defaults: NewAgent,
) -> Result<Chat, StoreError> {
    super::people_only(tx, actor)?;
    // Making Aurora's own planner is part of starting a chat, whoever does it.
    let aurora = Principal {
        user_id: actor.user_id,
        role: Role::Owner,
        scope: Scope::Write,
    };
    let agent_id = match planner(tx, project)? {
        None => {
            return Err(invalid(
                "the planner cannot plan: under Settings > Teams, open it and check that it \
                 takes work (Overview) and may create tasks (Rights)",
            ));
        }
        Some(NEW_PLANNER) => match builtin(tx)? {
            Some((id, _)) => {
                let mut projects = agents::agent_config(tx, id)?.projects;
                projects.push(project.to_string());
                let patch = AgentPatch {
                    projects: Some(projects),
                    ..AgentPatch::default()
                };
                agents::update_agent(tx, now, &aurora, id, patch)?;
                id
            }
            None => make(tx, now, &aurora, project, defaults)?,
        },
        Some(id) => id,
    };
    super::open(tx, now, actor, project, number, agent_id)
}

/// What opening the planning of a new idea says in the person's name.
pub const FIRST_MESSAGE: &str = "Plan this idea. Ask me only what I have to decide, and when \
    nothing is open, add the tasks under this card for me to approve.";

/// Whether the chat is the planning of an idea that nobody has started to plan:
/// its team plans, and its card is in an idea column, has no subtasks and has
/// no message in any chat with a planning team.
pub fn is_unstarted(conn: &Connection, chat_id: i64) -> Result<bool, StoreError> {
    let issue: Option<i64> = conn
        .query_row(
            "SELECT i.id FROM card_chat ch JOIN issue i ON i.id = ch.issue_id
             JOIN \"column\" c ON c.id = i.column_id JOIN agent a ON a.id = ch.agent_id
             WHERE ch.id = ?1 AND a.creates_tasks = 1 AND c.state_type = ?2
               AND NOT EXISTS (SELECT 1 FROM card_chat other
                               JOIN agent oa ON oa.id = other.agent_id
                               JOIN chat_message m ON m.chat_id = other.id
                               WHERE other.issue_id = i.id AND oa.creates_tasks = 1)",
            params![chat_id, StateType::Idea],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match issue {
        Some(issue) => !crate::parents::has_subtasks(conn, issue)?,
        None => false,
    })
}

fn make(
    tx: &Transaction<'_>,
    now: i64,
    owner: &Principal,
    project: &str,
    defaults: NewAgent,
) -> Result<i64, StoreError> {
    get_project(tx, project)?;
    let new = NewAgent {
        user_id: None,
        name: Some(teams::free_name(tx, PLANNER_NAME, "")?),
        description: Some("Plans a card into subtasks, in a chat on it.".to_string()),
        on_assign: Some(false),
        projects: vec![project.to_string()],
        ..defaults
    };
    let team = teams::create_agent(tx, now, owner, new, Duty::Role, &[])?;
    let id = team.agent_id.ok_or(StoreError::Panicked)?;
    let patch = AgentPatch {
        creates_tasks: Some(true),
        ..AgentPatch::default()
    };
    agents::update_agent(tx, now, owner, id, patch)?;
    tx.execute("UPDATE agent SET builtin_planner = 1 WHERE id = ?1", [id])?;
    Ok(id)
}

/// Whether work on the card has started: it is in a started or closed column,
/// or has a run other than an answer to a question.
fn has_started(conn: &Connection, project: &str, number: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT c.state_type IN (?3, ?4, ?5)
             OR EXISTS (SELECT 1 FROM run r WHERE r.issue_id = i.id AND r.question_id IS NULL)
         FROM issue i JOIN project p ON p.id = i.project_id
         JOIN \"column\" c ON c.id = i.column_id
         WHERE p.key = ?1 AND i.number = ?2",
        params![
            project,
            number,
            StateType::Started,
            StateType::Completed,
            StateType::Canceled
        ],
        |row| row.get(0),
    )?)
}

/// What the run of a planning chat may change: the cards under the chat's card.
pub struct Planning {
    project: String,
    number: i64,
    /// The planning team, acting with the right to write for these changes only.
    actor: Principal,
}

/// `None` unless the run answers in the chat of a team that may create cards.
pub fn of_run(conn: &Connection, run_id: i64) -> Result<Option<Planning>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT p.key, i.number, a.user_id FROM run r
             JOIN card_chat ch ON ch.id = r.chat_id
             JOIN issue i ON i.id = ch.issue_id JOIN project p ON p.id = i.project_id
             JOIN agent a ON a.id = r.agent_id
             WHERE r.id = ?1 AND r.status IN ('starting', 'running') AND a.creates_tasks = 1",
            [run_id],
            |row| {
                Ok(Planning {
                    project: row.get(0)?,
                    number: row.get(1)?,
                    actor: Principal {
                        user_id: row.get(2)?,
                        role: Role::Agent,
                        scope: Scope::Write,
                    },
                })
            },
        )
        .optional()?)
}

impl Planning {
    pub fn actor(&self) -> Principal {
        self.actor
    }

    fn outside(&self) -> StoreError {
        Rejection::Forbidden(format!(
            "this chat plans only the subtasks of {}-{}; nothing outside it can be changed",
            self.project, self.number
        ))
        .into()
    }

    /// The card is under the chat's card; with `root`, it may be that card.
    fn check(
        &self,
        conn: &Connection,
        project: &str,
        number: i64,
        root: bool,
    ) -> Result<(), StoreError> {
        if project != self.project {
            return Err(self.outside());
        }
        if number == self.number {
            return if root { Ok(()) } else { Err(self.outside()) };
        }
        let under: bool = conn.query_row(
            "WITH RECURSIVE up (id, depth) AS (
                 SELECT i.parent_id, 1 FROM issue i JOIN project p ON p.id = i.project_id
                 WHERE p.key = ?1 AND i.number = ?2
                 UNION ALL
                 SELECT i.parent_id, up.depth + 1 FROM up JOIN issue i ON i.id = up.id
                 WHERE up.depth < 64
             )
             SELECT EXISTS (SELECT 1 FROM up JOIN issue i ON i.id = up.id
                            JOIN project p ON p.id = i.project_id
                            WHERE p.key = ?1 AND i.number = ?3)",
            params![project, number, self.number],
            |row| row.get(0),
        )?;
        if under { Ok(()) } else { Err(self.outside()) }
    }

    /// A new subtask. It starts nothing, also when it is given to a team.
    pub fn create(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        project: &str,
        new: NewIssue,
    ) -> Result<IssueDetail, StoreError> {
        let Some(parent) = new.parent else {
            return Err(self.outside());
        };
        self.check(tx, project, parent, true)?;
        if new.column_id.is_some() || new.initiative.is_some() {
            return Err(invalid("a planned subtask takes no column or initiative"));
        }
        issues::create_planned(tx, now, &self.actor, project, new)
    }

    /// Changes a subtask. Like [`Self::create`], it starts nothing, also when
    /// it gives the subtask to a team.
    pub fn update(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        project: &str,
        number: i64,
        patch: IssuePatch,
    ) -> Result<IssueDetail, StoreError> {
        self.check_update(tx, project, number, &patch)?;
        issues::update_planned(tx, now, &self.actor, project, number, patch)
    }

    /// Where a card stands is not the chat's to change, and who does it only
    /// until work on it has started.
    fn check_update(
        &self,
        conn: &Connection,
        project: &str,
        number: i64,
        patch: &IssuePatch,
    ) -> Result<(), StoreError> {
        self.check(conn, project, number, false)?;
        if patch.context_id.is_some() || patch.initiative.is_some() {
            return Err(invalid(
                "a planning chat changes a subtask's title, description, type, parent, priority, \
                 labels and team only",
            ));
        }
        if let Some(team) = patch.assignee_id {
            if team.is_none() {
                return Err(invalid(
                    "a planned subtask keeps a team: name another one instead of clearing it",
                ));
            }
            if has_started(conn, project, number)? {
                return Err(invalid(format!(
                    "work on {project}-{number} has started, so a planning chat no longer \
                     changes its team"
                )));
            }
        }
        match patch.parent {
            Some(Some(parent)) => self.check(conn, project, parent, true),
            Some(None) => Err(self.outside()),
            None => Ok(()),
        }
    }

    /// Both ends of a link between subtasks.
    pub fn check_link(
        &self,
        conn: &Connection,
        project: &str,
        from: i64,
        to: i64,
    ) -> Result<(), StoreError> {
        self.check(conn, project, from, false)?;
        self.check(conn, project, to, false)
    }

    pub fn check_unlink(
        &self,
        conn: &Connection,
        project: &str,
        link_id: i64,
    ) -> Result<(), StoreError> {
        let ends: Option<(i64, i64)> = conn
            .query_row(
                "SELECT f.number, t.number FROM issue_link l
                 JOIN issue f ON f.id = l.from_issue_id JOIN issue t ON t.id = l.to_issue_id
                 JOIN project p ON p.id = f.project_id AND p.id = t.project_id
                 WHERE l.id = ?1 AND p.key = ?2",
                params![link_id, project],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((from, to)) = ends else {
            return Err(self.outside());
        };
        self.check_link(conn, project, from, to)
    }
}
