//! The coordinator's rules: which ready cards start, with no model involved.
//!
//! It takes two kinds of card ([`SCOPED`]). The subtasks of an approved plan
//! start by themselves, with no cycle and no switch. The other cards of the
//! open cycle start when the owner has switched the coordinator on, per
//! project. A pause stops both.
//!
//! A card without a team gets the one that owns its area.
//!
//! A card is ready when it is still in a backlog or unstarted column, its
//! initiative (if any) is approved and open, nothing blocks it, it has no open
//! question, it meets the rules of the open cycle if it is in it, a team can be
//! given to it, no run in progress touches the same areas and the day's limit
//! (UTC) is not used up. Ready cards are taken by priority, then board order:
//! each is given its team, moved to the first unstarted column and started, in
//! one transaction.
//!
//! [`step`] is the event consumer: one batch of events becomes at most one pass
//! per project. A pass repeated finds nothing new to do. Runs it started wait
//! while it is paused, and those of a cycle also while it is off
//! ([`CoordinatorHold`]).
//!
//! A card that stopped gets one more start, within the same day's limit, and
//! then one question ([`coordinator_watch`](crate::coordinator_watch)). When
//! the owner has named a model, it decides first
//! ([`coordinator_model`](crate::coordinator_model)).
//!
//! Events: `coordinator.updated` `{state, daily_limit}` and `coordinator.queued`,
//! `coordinator.retried`, `coordinator.asked` `{issue_id, number, run_id}`,
//! entity kind `coordinator`.

use std::collections::{BTreeSet, HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::auth::{self, Principal, Role, Scope};
use crate::coordinator_model;
use crate::coordinator_watch::{self as watch, At, Next, Stopped};
use crate::events::{self, EventFilter, Start};
use crate::gates::{self, Block, Gate, Lasting, Lift, Mover, Operation, Owner, Subject, Verdict};
use crate::issues::{self, IssuePatch, MoveTarget};
use crate::projects::{Project, Rejection, StateType, emit, get_project, invalid, list_columns};
use crate::runs;

pub const CONSUMER: &str = "coordinator";
pub const DEFAULT_DAILY_LIMIT: i64 = 10;
pub const MAX_DAILY_LIMIT: i64 = 1000;
pub const COORDINATOR_GATE: &str = "coordinator";
const USER_NAME: &str = "Coordinator";
const DAY_MILLIS: i64 = 86_400_000;
const BATCH: i64 = 200;

/// `scoped (issue_id, cycle_id)`: the cards of project `?1` that the
/// coordinator looks after. Those under an approved plan have no `cycle_id`,
/// whether or not they are also in a cycle; the others are the open cycle's. A
/// plan counts only while nothing at or above its card is held, canceled or
/// archived.
pub(crate) const SCOPED: &str = "WITH RECURSIVE
    plan (id) AS (
        SELECT a.issue_id FROM plan_approval a JOIN issue p ON p.id = a.issue_id
        WHERE p.project_id = ?1 AND NOT EXISTS (
            WITH RECURSIVE up (id) AS (
                SELECT a.issue_id
                UNION
                SELECT i.parent_id FROM up JOIN issue i ON i.id = up.id
                WHERE i.parent_id IS NOT NULL
            )
            SELECT 1 FROM up JOIN issue i ON i.id = up.id
            JOIN \"column\" c ON c.id = i.column_id
            WHERE i.archived = 1 OR c.state_type IN ('idea', 'proposal', 'canceled'))
    ),
    under (id) AS (
        SELECT i.id FROM plan JOIN issue i ON i.parent_id = plan.id
        JOIN \"column\" c ON c.id = i.column_id
        WHERE i.archived = 0 AND c.state_type NOT IN ('idea', 'proposal', 'canceled')
        UNION
        SELECT i.id FROM under JOIN issue i ON i.parent_id = under.id
        JOIN \"column\" c ON c.id = i.column_id
        WHERE i.archived = 0 AND c.state_type NOT IN ('idea', 'proposal', 'canceled')
    ),
    scoped (issue_id, cycle_id) AS (
        SELECT id, NULL FROM under
        UNION ALL
        SELECT m.issue_id, m.cycle_id FROM cycle_card m JOIN cycle y ON y.id = m.cycle_id
        WHERE y.project_id = ?1 AND y.state = 'open' AND m.issue_id NOT IN (SELECT id FROM under)
    )";

/// The kinds of thing whose changes can make a card ready.
const WAKING: [&str; 8] = [
    "coordinator",
    "cycle",
    "issue",
    "link",
    "run",
    "initiative",
    "project",
    "agent",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Off,
    On,
    Paused,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Off => "off",
            State::On => "on",
            State::Paused => "paused",
        }
    }

    fn parse(text: &str) -> State {
        match text {
            "on" => State::On,
            "paused" => State::Paused,
            _ => State::Off,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Settings {
    pub state: State,
    pub daily_limit: i64,
    /// The registered agent whose program and model the model calls use;
    /// none: no model is called.
    pub model_agent_id: Option<i64>,
    pub daily_calls: i64,
    #[serde(skip)]
    resume_on: bool,
    #[serde(skip)]
    user_id: Option<i64>,
}

impl Settings {
    /// Whether the switch is on, which a pause leaves as it was.
    pub fn switched_on(&self) -> bool {
        match self.state {
            State::On => true,
            State::Off => false,
            State::Paused => self.resume_on,
        }
    }
}

/// Only what is present changes. `on` is the settings switch and does not lift
/// a pause. `paused` pauses, or goes back to what the switch says. `state` says
/// exactly and wins over both.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Change {
    pub state: Option<State>,
    pub on: Option<bool>,
    pub paused: Option<bool>,
    pub daily_limit: Option<i64>,
    /// `null` clears it.
    #[serde(default, deserialize_with = "present")]
    pub model_agent_id: Option<Option<i64>>,
    pub daily_calls: Option<i64>,
}

fn present<'de, D: serde::Deserializer<'de>>(de: D) -> Result<Option<Option<i64>>, D::Error> {
    Option::<i64>::deserialize(de).map(Some)
}

/// A card of the coordinator's that does not start now, and why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Waiting {
    pub number: i64,
    pub title: String,
    pub why: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Overview {
    pub state: State,
    pub daily_limit: i64,
    pub started_today: i64,
    pub model_agent_id: Option<i64>,
    pub daily_calls: i64,
    pub calls_today: i64,
    pub waiting: Vec<Waiting>,
}

/// What the coordinator asks of the runner.
pub trait Starter {
    fn start(
        &self,
        tx: &Transaction<'_>,
        now: i64,
        request: &Request<'_>,
    ) -> Result<runs::Created, StoreError>;
}

#[derive(Debug, Clone, Copy)]
pub struct Request<'a> {
    pub agent_id: i64,
    pub project: &'a str,
    pub number: i64,
    /// The card's last change, so that the assignment the coordinator made
    /// and its start are one run.
    pub trigger_event_id: Option<i64>,
    pub actor: i64,
}

pub fn settings(conn: &Connection, project_id: i64) -> Result<Settings, StoreError> {
    let row = conn
        .query_row(
            "SELECT state, daily_limit, user_id, model_agent_id, daily_calls, resume_on
             FROM coordinator WHERE project_id = ?1",
            [project_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()?;
    Ok(match row {
        Some((state, daily_limit, user_id, model_agent_id, daily_calls, resume_on)) => Settings {
            state: State::parse(&state),
            daily_limit,
            model_agent_id,
            daily_calls,
            resume_on,
            user_id: Some(user_id),
        },
        None => Settings {
            state: State::Off,
            daily_limit: DEFAULT_DAILY_LIMIT,
            model_agent_id: None,
            daily_calls: coordinator_model::DEFAULT_DAILY_CALLS,
            resume_on: false,
            user_id: None,
        },
    })
}

/// Changes the switch or the limit; the owner only. Nothing changed writes
/// nothing.
pub fn set(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    change: Change,
) -> Result<Settings, StoreError> {
    if !actor.is_owner() {
        return Err(
            Rejection::Forbidden("only the owner can change the coordinator".into()).into(),
        );
    }
    let project = get_project(tx, key)?;
    let current = settings(tx, project.id)?;
    let mut state = current.state;
    let mut resume_on = current.switched_on();
    let switched = |on: bool| if on { State::On } else { State::Off };
    if let Some(on) = change.on {
        resume_on = on;
        if state != State::Paused {
            state = switched(on);
        }
    }
    match change.paused {
        Some(true) => state = State::Paused,
        Some(false) if state == State::Paused => state = switched(resume_on),
        _ => {}
    }
    state = change.state.unwrap_or(state);
    if state != State::Paused {
        resume_on = state == State::On;
    }
    let daily_limit = change.daily_limit.unwrap_or(current.daily_limit);
    if !(0..=MAX_DAILY_LIMIT).contains(&daily_limit) {
        return Err(invalid(format!(
            "the daily limit must be 0 to {MAX_DAILY_LIMIT}"
        )));
    }
    let daily_calls = change.daily_calls.unwrap_or(current.daily_calls);
    if !(0..=coordinator_model::MAX_DAILY_CALLS).contains(&daily_calls) {
        return Err(invalid(format!(
            "the daily limit of model calls must be 0 to {}",
            coordinator_model::MAX_DAILY_CALLS
        )));
    }
    let model_agent_id = change.model_agent_id.unwrap_or(current.model_agent_id);
    if let Some(Some(agent)) = change.model_agent_id
        && let Err(why) = coordinator_model::engine_of(tx, project.id, agent)?
    {
        return Err(invalid(format!(
            "that agent cannot be the coordinator's model: {why}"
        )));
    }
    if state == current.state
        && resume_on == current.switched_on()
        && daily_limit == current.daily_limit
        && daily_calls == current.daily_calls
        && model_agent_id == current.model_agent_id
    {
        return Ok(current);
    }
    let user_id = match current.user_id {
        Some(id) => id,
        None => new_user(tx, now)?,
    };
    tx.execute(
        "INSERT INTO coordinator
             (project_id, state, daily_limit, user_id, updated, model_agent_id, daily_calls,
              resume_on)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
         ON CONFLICT (project_id) DO UPDATE SET
             state = excluded.state, daily_limit = excluded.daily_limit,
             updated = excluded.updated, model_agent_id = excluded.model_agent_id,
             daily_calls = excluded.daily_calls, resume_on = excluded.resume_on",
        params![
            project.id,
            state.as_str(),
            daily_limit,
            user_id,
            now,
            model_agent_id,
            daily_calls,
            resume_on
        ],
    )?;
    emit(
        tx,
        now,
        actor,
        project.id,
        "coordinator",
        project.id,
        "coordinator.updated",
        &json!({
            "state": state,
            "daily_limit": daily_limit,
            "model_agent_id": model_agent_id,
            "daily_calls": daily_calls,
        }),
    )?;
    settings(tx, project.id)
}

fn new_user(tx: &Transaction<'_>, now: i64) -> Result<i64, StoreError> {
    let name = crate::teams::free_name(tx, USER_NAME, "")?;
    Ok(auth::create_automation_user(tx, now, &name)?.id)
}

/// The user an approved plan's cards are taken as in a project whose
/// coordinator was never set. The row it makes leaves the switch off.
fn enlist(tx: &Transaction<'_>, now: i64, project_id: i64) -> Result<i64, StoreError> {
    let user_id = new_user(tx, now)?;
    tx.execute(
        "INSERT INTO coordinator (project_id, state, daily_limit, user_id, updated, daily_calls)
         VALUES (?1, 'off', ?2, ?3, ?4, ?5)",
        params![
            project_id,
            DEFAULT_DAILY_LIMIT,
            user_id,
            now,
            coordinator_model::DEFAULT_DAILY_CALLS
        ],
    )?;
    Ok(user_id)
}

/// Runs it started today (UTC), the second starts and a model's retries
/// included.
pub(crate) fn started_today(
    conn: &Connection,
    project_id: i64,
    now: i64,
) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT (SELECT COUNT(*) FROM coordinator_pick p JOIN issue i ON i.id = p.issue_id
                 WHERE i.project_id = ?1 AND p.run_id IS NOT NULL AND p.picked >= ?2)
              + (SELECT COUNT(*) FROM coordinator_follow f JOIN issue i ON i.id = f.issue_id
                 WHERE i.project_id = ?1 AND f.retried >= ?2)
              + (SELECT COUNT(*) FROM coordinator_call
                 WHERE project_id = ?1 AND run_id IS NOT NULL AND finished >= ?2)",
        [project_id, now - now.rem_euclid(DAY_MILLIS)],
        |r| r.get(0),
    )?)
}

struct Card {
    id: i64,
    number: i64,
    title: String,
    column_id: i64,
    backlog: bool,
    assignee: Option<i64>,
    initiative: Option<i64>,
    area: Option<i64>,
    /// The open cycle it is taken for; none for the work of an approved plan.
    cycle: Option<i64>,
}

/// The cards that have not started, in the order they are taken.
fn candidates(conn: &Connection, project_id: i64) -> Result<Vec<Card>, StoreError> {
    let mut stmt = conn.prepare_cached(&format!(
        "{SCOPED}
         SELECT i.id, i.number, i.title, i.column_id, c.state_type = 'backlog',
                i.assignee_id, i.initiative_id, i.context_id, m.cycle_id
         FROM scoped m JOIN issue i ON i.id = m.issue_id
         JOIN \"column\" c ON c.id = i.column_id
         WHERE i.archived = 0 AND c.state_type IN ('backlog', 'unstarted')
         ORDER BY CASE i.priority WHEN 'urgent' THEN 0 WHEN 'high' THEN 1
                      WHEN 'medium' THEN 2 WHEN 'low' THEN 3 ELSE 4 END,
                  c.state_type = 'backlog', i.position, i.number"
    ))?;
    let cards = stmt
        .query_map([project_id], |r| {
            Ok(Card {
                id: r.get(0)?,
                number: r.get(1)?,
                title: r.get(2)?,
                column_id: r.get(3)?,
                backlog: r.get(4)?,
                assignee: r.get(5)?,
                initiative: r.get(6)?,
                area: r.get(7)?,
                cycle: r.get(8)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(cards)
}

/// What to do with a card.
enum Judged {
    /// Nothing is left for the coordinator: it is at work or was taken.
    Done,
    Wait(String),
    /// `team` is given when the card has none; `agent` is absent when no run
    /// is to be started.
    Ready {
        team: Option<i64>,
        agent: Option<i64>,
    },
}

struct Pass<'a> {
    project: &'a Project,
    /// Where a ready card goes.
    todo: i64,
    actor: Principal,
    blockers: HashMap<i64, Vec<String>>,
}

fn pass<'a>(
    conn: &Connection,
    project: &'a Project,
    user_id: i64,
) -> Result<Option<Pass<'a>>, StoreError> {
    let todo = list_columns(conn, &project.key)?
        .into_iter()
        .find(|c| c.state_type == StateType::Unstarted);
    let Some(todo) = todo else {
        return Ok(None);
    };
    let blockers = crate::links::open_blockers_in_tree(conn, &project.key)?
        .into_iter()
        .map(|(id, open)| (id, open.into_iter().map(|b| b.identifier).collect()))
        .collect();
    Ok(Some(Pass {
        project,
        todo: todo.id,
        actor: Principal {
            user_id,
            role: Role::Agent,
            scope: Scope::Write,
        },
        blockers,
    }))
}

/// The team that owns the card's area.
pub(crate) fn area_team(conn: &Connection, area: i64) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT team_user_id FROM project_context WHERE id = ?1 AND archived = 0",
            [area],
            |r| r.get(0),
        )
        .optional()?
        .flatten())
}

fn judge(conn: &Connection, pass: &Pass<'_>, card: &Card) -> Result<Judged, StoreError> {
    let wait = |why: String| Ok(Judged::Wait(why));
    if crate::parents::has_subtasks(conn, card.id)? {
        return wait("it has subtasks: they are built, not the card itself".into());
    }
    let (any_run, active): (bool, bool) = conn.query_row(
        "SELECT COUNT(*) > 0,
                COALESCE(SUM(status IN ('queued', 'starting', 'running')), 0) > 0
         FROM run WHERE issue_id = ?1 AND question_id IS NULL",
        [card.id],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let taken: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM coordinator_pick WHERE cycle_id IS ?1 AND issue_id = ?2)",
        params![card.cycle, card.id],
        |r| r.get(0),
    )?;
    if !card.backlog && active {
        return Ok(Judged::Done);
    }
    if taken {
        // A card for people starts no run; in its column it is where it belongs.
        if !card.backlog && !any_run {
            return Ok(Judged::Done);
        }
        return wait("it was started once already; a person decides what happens next".into());
    }
    if !card.backlog && any_run {
        return wait("it already had a run; a person decides what happens next".into());
    }
    let proposed: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM coordinator_proposal
                        WHERE issue_id = ?1 AND state = 'waiting')",
        [card.id],
        |r| r.get(0),
    )?;
    if proposed {
        return wait("it is a proposed card you have not accepted".into());
    }
    if let Some(initiative) = card.initiative {
        let found = crate::initiatives::find(conn, pass.project.id, initiative)?;
        use crate::initiatives::InitiativeStatus as Status;
        let why = match found.status {
            Status::Proposed => Some("is not approved yet"),
            Status::Paused => Some("is paused"),
            Status::Completed => Some("is completed"),
            Status::Canceled => Some("is canceled"),
            Status::Planned | Status::Active => None,
        };
        if let Some(why) = why {
            return wait(format!("its initiative \"{}\" {why}", found.name));
        }
    }
    if let Some(open) = pass.blockers.get(&card.id) {
        return wait(format!("waits for {}", open.join(", ")));
    }
    let question: Option<String> = conn
        .query_row(
            "SELECT open_question FROM issue_readiness WHERE issue_id = ?1",
            [card.id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    if let Some(question) = question {
        return wait(format!("it has an open question: {question}"));
    }
    if let Some(check) = crate::cycle_check::of_open_card(conn, card.id)? {
        return wait(check.text());
    }

    let (team, holder) = match card.assignee {
        Some(holder) => (None, Some(holder)),
        None => match card.area {
            Some(area) => area_team(conn, area)?,
            None => None,
        }
        .map_or_else(|| (None, None), |team| (Some(team), Some(team))),
    };
    let Some(holder) = holder else {
        return wait("it has no team; give it one".into());
    };
    let found: Option<(i64, bool)> = conn
        .query_row(
            "SELECT a.id, a.enabled = 1 AND u.disabled = 0
                    AND EXISTS (SELECT 1 FROM agent_project ap
                                WHERE ap.agent_id = a.id AND ap.project_id = ?2)
             FROM agent a JOIN user u ON u.id = a.user_id WHERE a.user_id = ?1",
            [holder, pass.project.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let agent = match found {
        // People's card: it is ready for them, and nothing is started.
        None => None,
        Some((_, false)) => return wait("its team is off or may not work on this project".into()),
        Some((agent, true)) => {
            let other: bool = conn.query_row(
                "SELECT EXISTS (SELECT 1 FROM run WHERE issue_id = ?1 AND agent_id <> ?2
                     AND status IN ('queued', 'starting', 'running') AND question_id IS NULL)",
                [card.id, agent],
                |r| r.get(0),
            )?;
            if other {
                return wait("another team is at work on it".into());
            }
            // The team may have been started when it was given the card.
            (!active).then_some(agent)
        }
    };
    // Its run would only wait in the queue, and use up one of the day's starts.
    if agent.is_some()
        && card.cycle.is_none()
        && crate::cycles::required(conn, pass.project.id)?
        && !crate::cycles::in_open_cycle(conn, card.id)?
    {
        return wait("the project lets agents work only on the open cycle".into());
    }
    if agent.is_some() {
        let holders = crate::areas::hold_for(conn, pass.project.id, card.id, None)?;
        if !holders.is_empty() {
            return wait(crate::areas::hold_reason(&holders));
        }
    }
    if agent.is_none() && team.is_none() && card.column_id == pass.todo {
        return Ok(Judged::Done);
    }
    if card.column_id != pass.todo {
        let decision = gates::evaluate(
            conn,
            Operation::MoveCard,
            Subject::Move {
                project_id: pass.project.id,
                issue_id: card.id,
                from_column: Some(card.column_id),
                to_column: pass.todo,
                mover: Mover::of(&pass.actor),
            },
        )?;
        if let Some(why) = decision.reason() {
            return wait(why);
        }
    }
    Ok(Judged::Ready { team, agent })
}

fn over_limit(limit: i64) -> String {
    format!("today's limit of {limit} starts is used up")
}

/// The switch, the day's count and the cards that wait.
pub fn overview(conn: &Connection, key: &str, now: i64) -> Result<Overview, StoreError> {
    let project = get_project(conn, key)?;
    let current = settings(conn, project.id)?;
    let started = started_today(conn, project.id, now)?;
    let mut waiting = Vec::new();
    let cards = candidates(conn, project.id)?;
    // Who would move is only asked about for the gates; a project may have no
    // user of the coordinator's own yet.
    if let Some(pass) = &pass(conn, &project, current.user_id.unwrap_or(0))? {
        let mut told = HashSet::new();
        for card in stopped(conn, pass, now)? {
            let why = match card.next {
                Next::Asked => match watch::question_of(conn, card.cycle, card.id)? {
                    Some(question) => format!("it asked you in the inbox: {question}"),
                    None => continue,
                },
                Next::Retry { .. } if started >= current.daily_limit => {
                    over_limit(current.daily_limit)
                }
                Next::Ask { .. } if coordinator_model::deciding(conn, card.cycle, card.id)? => {
                    "a model is deciding what to do about it".into()
                }
                Next::Retry { .. } | Next::Ask { .. } => continue,
            };
            told.insert(card.id);
            waiting.push(Waiting {
                number: card.number,
                title: card.title,
                why,
            });
        }
        for card in cards.into_iter().filter(|c| !told.contains(&c.id)) {
            let why = match judge(conn, pass, &card)? {
                Judged::Wait(why) => why,
                Judged::Ready { agent: Some(_), .. } if started >= current.daily_limit => {
                    over_limit(current.daily_limit)
                }
                Judged::Done | Judged::Ready { .. } => continue,
            };
            waiting.push(Waiting {
                number: card.number,
                title: card.title,
                why,
            });
        }
    }
    Ok(Overview {
        state: current.state,
        daily_limit: current.daily_limit,
        started_today: started,
        model_agent_id: current.model_agent_id,
        daily_calls: current.daily_calls,
        calls_today: coordinator_model::calls_today(conn, project.id, now)?,
        waiting,
    })
}

/// The cards of the pass that came to a stop.
fn stopped(conn: &Connection, pass: &Pass<'_>, now: i64) -> Result<Vec<Stopped>, StoreError> {
    let blocked = pass.blockers.keys().copied().collect();
    watch::stopped(conn, pass.project, &blocked, now)
}

/// Why a second start of the card must wait, if it must.
pub(crate) fn retry_waits(
    conn: &Connection,
    project_id: i64,
    card: i64,
) -> Result<bool, StoreError> {
    let closed: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM issue i JOIN initiative n ON n.id = i.initiative_id
                        WHERE i.id = ?1 AND n.status NOT IN ('planned', 'active'))",
        [card],
        |r| r.get(0),
    )?;
    Ok(closed || !crate::areas::hold_for(conn, project_id, card, None)?.is_empty())
}

/// Retries or asks about each stopped card, and returns the runs made. With
/// `cycles` off, only the work of approved plans is looked at.
fn follow_up(
    tx: &Transaction<'_>,
    now: i64,
    pass: &Pass<'_>,
    cycles: bool,
    daily_limit: i64,
    starter: &dyn Starter,
) -> Result<Vec<runs::Created>, StoreError> {
    let mut started = started_today(tx, pass.project.id, now)?;
    let mut made = Vec::new();
    for card in stopped(tx, pass, now)? {
        if card.cycle.is_some() && !cycles {
            continue;
        }
        let at = At {
            now,
            actor: &pass.actor,
            project: pass.project,
            cycle: card.cycle,
        };
        match &card.next {
            Next::Asked => {}
            Next::Ask { run, question, .. } => {
                if !coordinator_model::defer(tx, now, &at, &card, *run, question)? {
                    watch::ask(tx, &at, &card, *run, question)?;
                }
            }
            Next::Retry { agent, why } => {
                if started >= daily_limit || retry_waits(tx, pass.project.id, card.id)? {
                    continue;
                }
                tx.execute_batch("SAVEPOINT coordinator_card")?;
                match watch::retry(tx, &at, &card, *agent, starter) {
                    Ok(created) => {
                        tx.execute_batch("RELEASE coordinator_card")?;
                        started += 1;
                        made.push(created);
                    }
                    Err(StoreError::Rejected(refused)) => {
                        tx.execute_batch("ROLLBACK TO coordinator_card; RELEASE coordinator_card")?;
                        let run: i64 = tx.query_row(
                            "SELECT MAX(id) FROM run WHERE issue_id = ?1 AND question_id IS NULL",
                            [card.id],
                            |r| r.get(0),
                        )?;
                        let question = format!(
                            "{why}, and it could not be started again: {refused}. What should \
                             happen with the card?"
                        );
                        watch::ask(tx, &at, &card, run, &question)?;
                    }
                    Err(other) => return Err(other),
                }
            }
        }
    }
    Ok(made)
}

/// Gives the card its team, moves it and starts the team.
fn take(
    tx: &Transaction<'_>,
    now: i64,
    pass: &Pass<'_>,
    card: &Card,
    team: Option<i64>,
    agent: Option<i64>,
    starter: &dyn Starter,
) -> Result<Option<runs::Created>, StoreError> {
    let key = pass.project.key.as_str();
    if let Some(team) = team {
        let patch = IssuePatch {
            assignee_id: Some(Some(team)),
            ..IssuePatch::default()
        };
        issues::update_issue(tx, now, &pass.actor, key, card.number, patch)?;
    }
    if card.column_id != pass.todo {
        let target = MoveTarget {
            column_id: pass.todo,
            ..MoveTarget::default()
        };
        issues::move_issue(tx, now, &pass.actor, key, card.number, target)?;
    }
    let mut created = None;
    if let Some(agent_id) = agent {
        // The assignment if one was made: the runner answers that event too.
        let trigger: Option<i64> = tx.query_row(
            "SELECT MAX(id) FROM event WHERE entity_kind = 'issue' AND entity_id = ?1
             AND kind = ?2",
            params![
                card.id,
                if team.is_some() {
                    "issue.updated"
                } else {
                    "issue.moved"
                }
            ],
            |r| r.get(0),
        )?;
        // A card already in the column has no new event to answer.
        let trigger = trigger.filter(|_| team.is_some() || card.column_id != pass.todo);
        let request = Request {
            agent_id,
            project: key,
            number: card.number,
            trigger_event_id: trigger,
            actor: pass.actor.user_id,
        };
        created = Some(starter.start(tx, now, &request)?);
    }
    let run_id = created.as_ref().filter(|c| !c.duplicate).map(|c| c.run.id);
    tx.execute(
        "INSERT INTO coordinator_pick (cycle_id, issue_id, picked, run_id) VALUES (?1, ?2, ?3, ?4)",
        params![card.cycle, card.id, now, run_id],
    )?;
    emit(
        tx,
        now,
        &pass.actor,
        pass.project.id,
        "coordinator",
        pass.project.id,
        "coordinator.queued",
        &json!({ "issue_id": card.id, "number": card.number, "run_id": run_id }),
    )?;
    Ok(created.filter(|c| !c.duplicate))
}

/// One pass over a project: nothing while paused, approved plans only while
/// off. A card that cannot be taken is left as it was and does not stop the
/// others.
pub fn run_project(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    starter: &dyn Starter,
) -> Result<Vec<runs::Created>, StoreError> {
    let current = settings(tx, project_id)?;
    if current.state == State::Paused {
        return Ok(Vec::new());
    }
    let on = current.state == State::On;
    let mut cards = candidates(tx, project_id)?;
    cards.retain(|card| on || card.cycle.is_none());
    let user_id = match current.user_id {
        Some(id) => id,
        None if cards.is_empty() => return Ok(Vec::new()),
        None => enlist(tx, now, project_id)?,
    };
    let key: String = tx.query_row("SELECT key FROM project WHERE id = ?1", [project_id], |r| {
        r.get(0)
    })?;
    let project = get_project(tx, &key)?;
    let Some(pass) = pass(tx, &project, user_id)? else {
        return Ok(Vec::new());
    };
    // Cards that stopped come first: they are work already begun.
    let mut made = follow_up(tx, now, &pass, on, current.daily_limit, starter)?;
    let mut started = started_today(tx, project_id, now)?;
    for card in cards {
        let Judged::Ready { team, agent } = judge(tx, &pass, &card)? else {
            continue;
        };
        if agent.is_some() && started >= current.daily_limit {
            continue;
        }
        tx.execute_batch("SAVEPOINT coordinator_card")?;
        match take(tx, now, &pass, &card, team, agent, starter) {
            Ok(created) => {
                tx.execute_batch("RELEASE coordinator_card")?;
                if let Some(created) = created {
                    started += 1;
                    made.push(created);
                }
            }
            Err(StoreError::Rejected(why)) => {
                tx.execute_batch("ROLLBACK TO coordinator_card; RELEASE coordinator_card")?;
                tracing::warn!(card = card.number, %why, "the coordinator could not take a card");
            }
            Err(other) => return Err(other),
        }
    }
    Ok(made)
}

/// The projects it may have something to do in: it is on, or a plan was
/// approved and it is not paused.
fn active_projects(conn: &Connection) -> Result<BTreeSet<i64>, StoreError> {
    let mut stmt = conn.prepare_cached(
        "SELECT project_id FROM coordinator WHERE state = 'on'
         UNION
         SELECT i.project_id FROM plan_approval a JOIN issue i ON i.id = a.issue_id
         WHERE i.project_id NOT IN
               (SELECT project_id FROM coordinator WHERE state = 'paused')",
    )?;
    let ids = stmt
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(ids)
}

/// A pass over every project: at start-up and when a new day renews the limit,
/// which no event says.
pub fn run_all(
    tx: &Transaction<'_>,
    now: i64,
    starter: &dyn Starter,
) -> Result<Vec<runs::Created>, StoreError> {
    let mut made = Vec::new();
    for project in active_projects(tx)? {
        made.extend(run_project(tx, now, project, starter)?);
    }
    Ok(made)
}

pub fn register_consumer(tx: &Transaction<'_>, now: i64) -> Result<(), StoreError> {
    events::register_consumer(tx, now, CONSUMER, Start::Latest).map(|_| ())
}

#[derive(Default)]
pub struct Step {
    pub more: bool,
    pub started: Vec<runs::Created>,
}

/// Reads the next events, passes once over each project they concern and moves
/// the cursor past them, all in the caller's transaction.
pub fn step(tx: &Transaction<'_>, now: i64, starter: &dyn Starter) -> Result<Step, StoreError> {
    let cursor = events::get_cursor(tx, CONSUMER)?;
    let batch = events::read_events(
        tx,
        cursor.last_event_id,
        Some(BATCH),
        &EventFilter::default(),
    )?;
    let Some(last) = batch.last().map(|e| e.id) else {
        return Ok(Step::default());
    };
    let on = active_projects(tx)?;
    let mut woken = BTreeSet::new();
    for event in &batch {
        if event.kind == gates::DECIDED_EVENT || !WAKING.contains(&event.entity_kind.as_str()) {
            continue;
        }
        match event.project_id {
            Some(project) if on.contains(&project) => {
                woken.insert(project);
            }
            // A team's settings belong to no project.
            None => woken.extend(&on),
            Some(_) => {}
        }
    }
    let mut started = Vec::new();
    for project in woken {
        started.extend(run_project(tx, now, project, starter)?);
    }
    events::ack_background(tx, now, CONSUMER, last)?;
    Ok(Step {
        more: batch.len() as i64 == BATCH,
        started,
    })
}

/// Whether the queued run is one the coordinator started and may not go now.
pub(crate) fn queued_waits(conn: &Connection, run_id: i64) -> Result<bool, StoreError> {
    Ok(held(conn, run_id)?.is_some())
}

fn held(conn: &Connection, run_id: i64) -> Result<Option<State>, StoreError> {
    let state: Option<String> = conn
        .query_row(
            "SELECT k.state FROM run q
             JOIN coordinator k ON k.project_id = q.project_id
             WHERE q.id = ?1 AND q.status = 'queued' AND k.state <> 'on'
               -- Off holds only the runs of a cycle; a pause holds all.
               AND (EXISTS (SELECT 1 FROM coordinator_pick p
                            WHERE p.run_id IN (q.id, q.restart_of)
                              AND (k.state = 'paused' OR p.cycle_id IS NOT NULL))
                    OR EXISTS (SELECT 1 FROM coordinator_call m
                               WHERE m.run_id IN (q.id, q.restart_of)
                                 AND (k.state = 'paused' OR m.cycle_id IS NOT NULL))
                    OR EXISTS (SELECT 1 FROM coordinator_follow f
                               WHERE f.retry_run_id IN (q.id, q.restart_of)
                                 AND (k.state = 'paused' OR f.cycle_id IS NOT NULL)))",
            [run_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(state.map(|s| State::parse(&s)))
}

/// Pausing or switching off stops the starts that are still to come.
pub struct CoordinatorHold;

impl Gate for CoordinatorHold {
    fn name(&self) -> &'static str {
        COORDINATOR_GATE
    }

    fn guards(&self, operation: Operation) -> bool {
        operation == Operation::StartRun
    }

    fn rechecked_on(&self) -> &'static [&'static str] {
        &["coordinator.updated"]
    }

    fn check(
        &self,
        conn: &Connection,
        _: Operation,
        subject: &Subject,
    ) -> Result<Verdict, StoreError> {
        let Subject::Run { run_id, .. } = *subject else {
            return Ok(Verdict::Allow);
        };
        Ok(held(conn, run_id)?.map_or(Verdict::Allow, |state| {
            Verdict::Block(Block {
                reason: format!(
                    "the coordinator is {}; this starts when it is on again",
                    state.as_str()
                ),
                owner: Owner::Coordinator,
                lasting: Lasting::Permanent,
                lift: Lift::Nobody,
            })
        }))
    }
}
