//! Ideas and plans: a card in the idea state, or a card with subtasks and none
//! above it, seen with its whole tree. Also how a new idea is made.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::StoreError;
use crate::auth::{Principal, Role, Scope};
use crate::cycles::{self, CycleState};
use crate::issues::{self, IssueDetail, NewIssue};
use crate::projects::{self, Rejection, StateType, invalid};
use crate::runs::{self, UsageTotals};
use crate::{card_chats, inbox, parents, plan_approval, workflow_engine};

/// The names tried for the column made for a project's first idea.
const IDEA_COLUMNS: [&str; 2] = ["Idea", "Ideas"];
/// The same, for the column of proposals.
const PROPOSAL_COLUMNS: [&str; 2] = ["Proposal", "Proposals"];

/// How a task of a tree stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    NotStarted,
    /// A run is at work on it.
    Running,
    /// In a started column with no run.
    InProgress,
    /// It waits for a person, as the inbox says.
    Waits,
    Done,
}

/// A card under a top card. Archived and canceled cards, and what hangs under
/// them, are left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Task {
    pub number: i64,
    pub title: String,
    /// 1 for a direct subtask.
    pub depth: usize,
    pub state: TaskState,
    /// The open cards that block it.
    pub waits_for: Vec<i64>,
    /// In a proposal column: it waits for approval.
    pub proposed: bool,
    /// In the project's open cycle.
    pub in_cycle: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub project: String,
    pub project_id: i64,
    pub project_name: String,
    pub number: i64,
    pub title: String,
    pub column: String,
    pub state_type: StateType,
    pub created: i64,
    /// When it last changed column.
    pub moved: Option<i64>,
    /// The project's open cycle, when it holds the card or a task of it.
    pub cycle: Option<String>,
    /// Why the card itself waits for a person, in the inbox's words.
    pub waits: Option<String>,
    /// Depth first, by number.
    pub tasks: Vec<Task>,
    /// See [`check`].
    pub check: Option<TaskState>,
    /// Over the card and everything under it.
    pub cost: UsageTotals,
}

impl Plan {
    pub fn count(&self, state: TaskState) -> usize {
        self.tasks.iter().filter(|task| task.state == state).count()
    }
}

/// The viewer's chat with a planning team on an idea.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanChat {
    pub id: i64,
    /// When the newest message was said.
    pub said: Option<i64>,
    pub from_team: bool,
    pub answering: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Idea {
    pub card: Plan,
    pub chat: Option<PlanChat>,
    /// Who a new planning chat goes to; see [`card_chats::planning::planner`].
    pub planner: Option<i64>,
}

/// `(project key, number)` of every card that waits for a person, and why.
type Waiting = HashMap<(String, i64), String>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Overview {
    /// Ideas that are not approved yet.
    pub ideas: Vec<Idea>,
    /// Approved ideas that are not finished.
    pub plans: Vec<Plan>,
    /// Last finished first; only when one project is asked for.
    pub finished: Vec<Plan>,
    pub waiting: Waiting,
    /// The open cycles, one of a project at most.
    pub cycles: Vec<OpenCycle>,
}

/// An open cycle and how its cards stand; canceled and archived ones are not
/// counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenCycle {
    pub project: String,
    pub id: i64,
    pub name: String,
    pub objective: String,
    pub done: usize,
    pub running: usize,
    pub waits: usize,
    pub total: usize,
}

fn waiting(conn: &Connection, now: i64, viewer: i64) -> Result<Waiting, StoreError> {
    Ok(inbox::items(conn, now, None, Some(viewer))?
        .into_iter()
        .filter(|item| item.subject == inbox::SubjectKind::Card)
        .map(|item| ((item.project, item.number), item.reason))
        .collect())
}

fn open_cycles(
    conn: &Connection,
    project: Option<&str>,
    waiting: &Waiting,
) -> Result<Vec<OpenCycle>, StoreError> {
    let keys: Vec<String> = conn
        .prepare(
            "SELECT p.key FROM cycle y JOIN project p ON p.id = y.project_id
             WHERE y.state = 'open' AND (?1 IS NULL OR p.key = ?1) ORDER BY p.id",
        )?
        .query_map([project], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut open = Vec::new();
    for key in keys {
        for cycle in cycles::list_cycles(conn, &key, Some(CycleState::Open))? {
            let mut stands = OpenCycle {
                project: key.clone(),
                id: cycle.id,
                name: cycle.name,
                objective: cycle.objective,
                done: 0,
                running: 0,
                waits: 0,
                total: 0,
            };
            for card in cycles::cycle_cards(conn, cycle.id)? {
                if card.archived || card.state_type == StateType::Canceled {
                    continue;
                }
                stands.total += 1;
                if card.state_type == StateType::Completed {
                    stands.done += 1;
                } else if waiting.contains_key(&(key.clone(), card.number)) {
                    stands.waits += 1;
                } else if card.state_type == StateType::Started {
                    stands.running += 1;
                }
            }
            open.push(stands);
        }
    }
    Ok(open)
}

fn blockers(conn: &Connection, issue_id: i64) -> Result<Vec<i64>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT i.number FROM issue_link l JOIN issue i ON i.id = l.from_issue_id
         JOIN \"column\" c ON c.id = i.column_id
         WHERE l.to_issue_id = ?1 AND l.kind = 'blocks' AND i.archived = 0
           AND c.state_type NOT IN (?2, ?3)
         ORDER BY i.number",
    )?;
    let numbers = stmt
        .query_map(
            params![issue_id, StateType::Completed, StateType::Canceled],
            |row| row.get(0),
        )?
        .collect::<Result<_, _>>()?;
    Ok(numbers)
}

struct Child {
    id: i64,
    number: i64,
    title: String,
    state_type: StateType,
    running: bool,
    in_cycle: bool,
}

fn tasks_of(
    conn: &Connection,
    project: &str,
    top: i64,
    waiting: &Waiting,
) -> Result<Vec<Task>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "WITH RECURSIVE down (id, depth) AS (
             SELECT ?1, 0
             UNION ALL
             SELECT i.id, down.depth + 1 FROM down JOIN issue i ON i.parent_id = down.id
             JOIN \"column\" c ON c.id = i.column_id
             WHERE down.depth < 64 AND i.archived = 0 AND c.state_type <> ?2
         )
         SELECT i.parent_id, i.id, i.number, i.title, c.state_type,
                EXISTS (SELECT 1 FROM run r WHERE r.issue_id = i.id
                        AND r.status IN ('starting', 'running') AND r.question_id IS NULL),
                EXISTS (SELECT 1 FROM cycle_card m JOIN cycle y ON y.id = m.cycle_id
                        WHERE m.issue_id = i.id AND y.state = 'open')
         FROM down JOIN issue i ON i.id = down.id JOIN \"column\" c ON c.id = i.column_id
         WHERE down.depth > 0 ORDER BY i.number",
    )?;
    let mut children: HashMap<i64, Vec<Child>> = HashMap::new();
    let rows = stmt.query_map(params![top, StateType::Canceled], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            Child {
                id: row.get(1)?,
                number: row.get(2)?,
                title: row.get(3)?,
                state_type: row.get(4)?,
                running: row.get(5)?,
                in_cycle: row.get(6)?,
            },
        ))
    })?;
    for row in rows {
        let (parent, child) = row?;
        children.entry(parent).or_default().push(child);
    }

    let mut tasks = Vec::new();
    let mut open: Vec<(usize, Child)> = Vec::new();
    let push = |open: &mut Vec<(usize, Child)>, under: Vec<Child>, depth: usize| {
        open.extend(under.into_iter().rev().map(|child| (depth, child)));
    };
    push(&mut open, children.remove(&top).unwrap_or_default(), 1);
    while let Some((depth, child)) = open.pop() {
        push(
            &mut open,
            children.remove(&child.id).unwrap_or_default(),
            depth + 1,
        );
        let state = if child.state_type == StateType::Completed {
            TaskState::Done
        } else if child.running {
            TaskState::Running
        } else if waiting.contains_key(&(project.to_string(), child.number)) {
            TaskState::Waits
        } else if child.state_type == StateType::Started {
            TaskState::InProgress
        } else {
            TaskState::NotStarted
        };
        let waits_for = if state == TaskState::Done {
            Vec::new()
        } else {
            blockers(conn, child.id)?
        };
        tasks.push(Task {
            number: child.number,
            title: child.title,
            depth,
            state,
            waits_for,
            proposed: child.state_type == StateType::Proposal,
            in_cycle: child.in_cycle,
        });
    }
    Ok(tasks)
}

/// The tasks under one card.
pub fn tree(
    conn: &Connection,
    now: i64,
    viewer: i64,
    project: &str,
    number: i64,
) -> Result<Vec<Task>, StoreError> {
    let top: i64 = conn
        .query_row(
            "SELECT i.id FROM issue i JOIN project p ON p.id = i.project_id
             WHERE p.key = ?1 AND i.number = ?2",
            params![project, number],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| projects::not_found("issue"))?;
    tasks_of(conn, project, top, &waiting(conn, now, viewer)?)
}

/// How the check of the whole stands on a card with no card above it: done
/// only when an agent's check passed. `None` for a card below another, for one
/// completed without the check, and for one that will get none because its work
/// is one task.
pub fn check(
    conn: &Connection,
    project: &str,
    number: i64,
) -> Result<Option<TaskState>, StoreError> {
    let found: Option<(i64, Option<String>, StateType)> = conn
        .query_row(
            "SELECT i.id, w.state, c.state_type FROM issue i JOIN project p ON p.id = i.project_id
             JOIN \"column\" c ON c.id = i.column_id
             LEFT JOIN whole_check w ON w.issue_id = i.id
             WHERE p.key = ?1 AND i.number = ?2 AND i.parent_id IS NULL",
            params![project, number],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let Some((id, check, state)) = found else {
        return Ok(None);
    };
    Ok(match check.as_deref() {
        Some("passed") => Some(TaskState::Done),
        _ if state == StateType::Completed => None,
        Some("running") => Some(TaskState::Running),
        Some("failed") => Some(TaskState::Waits),
        None if parents::one_task(conn, id)? => None,
        _ => Some(TaskState::NotStarted),
    })
}

fn cost(conn: &Connection, top: i64) -> Result<UsageTotals, StoreError> {
    Ok(conn.query_row(
        &format!(
            "WITH RECURSIVE down (id, depth) AS (
                 SELECT ?1, 0
                 UNION ALL
                 SELECT i.id, down.depth + 1 FROM down JOIN issue i ON i.parent_id = down.id
                 WHERE down.depth < 64
             )
             SELECT {} FROM down JOIN run r ON r.issue_id = down.id",
            runs::TOTALS_SELECT
        ),
        [top],
        |row| runs::totals_at(row, 0),
    )?)
}

fn cycle_of(conn: &Connection, top: i64) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "WITH RECURSIVE down (id, depth) AS (
                 SELECT ?1, 0
                 UNION ALL
                 SELECT i.id, down.depth + 1 FROM down JOIN issue i ON i.parent_id = down.id
                 WHERE down.depth < 64
             )
             SELECT y.name FROM down JOIN cycle_card m ON m.issue_id = down.id
             JOIN cycle y ON y.id = m.cycle_id
             WHERE y.state = 'open' LIMIT 1",
            [top],
            |row| row.get(0),
        )
        .optional()?)
}

/// The ideas and the plans of every project or of one, as `viewer` sees them,
/// newest first.
pub fn overview(
    conn: &Connection,
    now: i64,
    viewer: i64,
    project: Option<&str>,
) -> Result<Overview, StoreError> {
    let waiting = waiting(conn, now, viewer)?;
    // An idea under an idea belongs to the one above; a plan is a card with
    // subtasks and no card above it.
    let mut stmt = conn.prepare(
        "SELECT i.id, p.key, p.id, p.name, i.number, i.title, c.name, c.state_type, i.created,
                (SELECT MAX(e.time) FROM event e WHERE e.entity_kind = 'issue'
                   AND e.entity_id = i.id AND e.kind = 'issue.moved') AS moved
         FROM issue i JOIN project p ON p.id = i.project_id
         JOIN \"column\" c ON c.id = i.column_id
         WHERE i.archived = 0 AND (?4 IS NULL OR p.key = ?4) AND (
             (c.state_type IN (?1, ?3) AND NOT EXISTS (
                 SELECT 1 FROM issue u JOIN \"column\" uc ON uc.id = u.column_id
                 WHERE u.id = i.parent_id AND uc.state_type IN (?1, ?3)))
             OR (c.state_type NOT IN (?1, ?2, ?3) AND i.parent_id IS NULL AND EXISTS (
                 SELECT 1 FROM issue s JOIN \"column\" sc ON sc.id = s.column_id
                 WHERE s.parent_id = i.id AND s.archived = 0 AND sc.state_type <> ?2)))
         ORDER BY i.id DESC",
    )?;
    let cards = stmt
        .query_map(
            params![
                StateType::Idea,
                StateType::Canceled,
                StateType::Proposal,
                project
            ],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    Plan {
                        project: row.get(1)?,
                        project_id: row.get(2)?,
                        project_name: row.get(3)?,
                        number: row.get(4)?,
                        title: row.get(5)?,
                        column: row.get(6)?,
                        state_type: row.get(7)?,
                        created: row.get(8)?,
                        moved: row.get(9)?,
                        cycle: None,
                        waits: None,
                        tasks: Vec::new(),
                        check: None,
                        cost: UsageTotals::default(),
                    },
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;

    let mut overview = Overview {
        cycles: open_cycles(conn, project, &waiting)?,
        ..Overview::default()
    };
    let mut planners: HashMap<String, Option<i64>> = HashMap::new();
    for (id, mut card) in cards {
        let idea = card.state_type.is_held();
        let finished = card.state_type == StateType::Completed;
        // A task added to an approved plan is part of that plan, not an idea.
        let added = card.state_type == StateType::Proposal
            && plan_approval::approved_above(conn, id)?.is_some();
        if added || (finished && project.is_none()) {
            continue;
        }
        card.tasks = tasks_of(conn, &card.project, id, &waiting)?;
        card.check = check(conn, &card.project, card.number)?;
        card.cycle = cycle_of(conn, id)?;
        card.cost = cost(conn, id)?;
        card.waits = waiting.get(&(card.project.clone(), card.number)).cloned();
        if finished {
            overview.finished.push(card);
            continue;
        }
        if !idea {
            overview.plans.push(card);
            continue;
        }
        let planner = match planners.get(&card.project) {
            Some(planner) => *planner,
            None => {
                let planner = card_chats::planning::planner(conn, &card.project)?;
                planners.insert(card.project.clone(), planner);
                planner
            }
        };
        overview.ideas.push(Idea {
            chat: plan_chat(conn, id, viewer)?,
            card,
            planner,
        });
    }
    overview
        .finished
        .sort_by_key(|plan| std::cmp::Reverse(plan.moved.unwrap_or(plan.created)));
    overview.waiting = waiting;
    Ok(overview)
}

fn plan_chat(conn: &Connection, issue: i64, viewer: i64) -> Result<Option<PlanChat>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT ch.id, m.created, COALESCE(m.from_team, 0),
                    COALESCE((SELECT r.status IN ('queued', 'starting', 'running') FROM run r
                              WHERE r.chat_id = ch.id ORDER BY r.id DESC LIMIT 1), 0)
             FROM card_chat ch JOIN agent a ON a.id = ch.agent_id
             LEFT JOIN chat_message m
               ON m.id = (SELECT MAX(x.id) FROM chat_message x WHERE x.chat_id = ch.id)
             WHERE ch.issue_id = ?1 AND ch.person_id = ?2 AND a.creates_tasks = 1
             ORDER BY ch.id DESC LIMIT 1",
            params![issue, viewer],
            |row| {
                Ok(PlanChat {
                    id: row.get(0)?,
                    said: row.get(1)?,
                    from_team: row.get(2)?,
                    answering: row.get(3)?,
                })
            },
        )
        .optional()?)
}

/// The project's idea column, made as its first column when it has none.
pub(crate) fn idea_column(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
) -> Result<i64, StoreError> {
    held_column(tx, now, actor, project, StateType::Idea, IDEA_COLUMNS)
}

/// The project's proposal column, made after the idea columns when it has none.
pub(crate) fn proposal_column(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
) -> Result<i64, StoreError> {
    held_column(
        tx,
        now,
        actor,
        project,
        StateType::Proposal,
        PROPOSAL_COLUMNS,
    )
}

fn held_column(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    state: StateType,
    names: [&str; 2],
) -> Result<i64, StoreError> {
    let columns = projects::list_columns(tx, project)?;
    if let Some(column) = columns.iter().find(|c| c.state_type == state) {
        return Ok(column.id);
    }
    let name = names
        .iter()
        .find(|name| !columns.iter().any(|c| c.name.eq_ignore_ascii_case(name)))
        .ok_or_else(|| {
            invalid(format!(
                "add a column of the {} kind in the project's settings",
                state.as_str()
            ))
        })?;
    let made = projects::create_column(tx, now, actor, project, name, state)?;
    let at = match state {
        StateType::Proposal => columns
            .iter()
            .rposition(|c| c.state_type == StateType::Idea)
            .map_or(0, |last| last + 1),
        _ => 0,
    };
    let mut order: Vec<i64> = columns.iter().map(|c| c.id).collect();
    order.insert(at, made.id);
    projects::reorder_columns(tx, now, actor, project, &order)?;
    Ok(made.id)
}

/// A person's new idea: a card in the project's idea column.
pub fn add_idea(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    title: &str,
    description: Option<String>,
) -> Result<IssueDetail, StoreError> {
    if actor.role == Role::Agent
        || actor.scope != Scope::Write
        || !workflow_engine::is_person(tx, actor.user_id)?
    {
        return Err(Rejection::Forbidden("only a person can add an idea".into()).into());
    }
    let column = idea_column(tx, now, actor, project)?;
    let kind: i64 = tx
        .query_row(
            "SELECT t.id FROM issue_type t JOIN project p ON p.id = t.project_id
             WHERE p.key = ?1 ORDER BY t.id LIMIT 1",
            [project],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| {
            invalid(format!(
                "{project} has no card types yet; add one in the project's settings"
            ))
        })?;
    let new = NewIssue {
        title: title.to_string(),
        description,
        type_id: Some(kind),
        column_id: Some(column),
        ..NewIssue::default()
    };
    issues::create_issue(tx, now, actor, project, new)
}
