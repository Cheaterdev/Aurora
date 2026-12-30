//! Cycles: a named scope of work of one project, with an objective, completion
//! criteria and a state (`planned`, `open`, `paused`, `closed`).
//!
//! Plain functions over a transaction (writes) or a connection (reads), like
//! [`crate::initiatives`]. Every write appends its event in the same
//! transaction. Only an owner writes; anyone who sees the project reads. A
//! project has at most one `open` cycle, and `closed` is final.
//!
//! A project may ask that agents start only cards of its open cycle (off by
//! default). Its runs of other cards then wait in the queue, held by the gate
//! [`CycleHold`]; runs that already started are left alone. Nothing about the
//! wait is stored, so it survives a restart. The same membership is the
//! workflow condition field `in_open_cycle` ([`in_open_cycle`]).
//!
//! A cycle opens only when [`crate::cycle_check`] finds nothing wrong. Cards
//! and links can still change afterwards, so the same gate holds back a card
//! of the open cycle that breaks a rule, with or without that setting.

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::StoreError;
use crate::auth::Principal;
use crate::cycle_check;
use crate::cycle_tree;
use crate::failpoints::{self, Point};
use crate::gates::{Block, Gate, Lasting, Lift, Operation, Owner, Subject, Verdict};
use crate::issues::{self, IssueDetail, present};
use crate::projects::{
    Rejection, StateType, conflict, emit, get_project, invalid, not_found, refusal,
};

pub const MAX_NAME_CHARS: usize = 200;
pub const MAX_TEXT_CHARS: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CycleState {
    Planned,
    Open,
    Paused,
    Closed,
}

impl CycleState {
    pub fn as_str(self) -> &'static str {
        match self {
            CycleState::Planned => "planned",
            CycleState::Open => "open",
            CycleState::Paused => "paused",
            CycleState::Closed => "closed",
        }
    }

    pub fn parse(text: &str) -> Option<CycleState> {
        Some(match text {
            "planned" => CycleState::Planned,
            "open" => CycleState::Open,
            "paused" => CycleState::Paused,
            "closed" => CycleState::Closed,
            _ => return None,
        })
    }

    fn may_become(self, to: CycleState) -> bool {
        use CycleState::{Closed, Open, Paused, Planned};
        matches!(
            (self, to),
            (Planned, Open | Closed) | (Open, Paused | Closed) | (Paused, Open | Closed)
        )
    }
}

impl ToSql for CycleState {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.as_str().to_sql()
    }
}

impl FromSql for CycleState {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        CycleState::parse(value.as_str()?).ok_or(FromSqlError::InvalidType)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Cycle {
    pub id: i64,
    pub project_id: i64,
    pub name: String,
    pub objective: String,
    pub criteria: String,
    pub state: CycleState,
    pub initiative_id: Option<i64>,
    /// Lists are ordered by this, then by id.
    pub position: i64,
    pub created: i64,
    pub updated: i64,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewCycle {
    pub name: String,
    pub objective: Option<String>,
    pub criteria: Option<String>,
    pub initiative_id: Option<i64>,
    /// Defaults to after the last cycle.
    pub position: Option<i64>,
}

/// Only the fields that are present change; `null` clears the objective, the
/// criteria (to empty) and the initiative. The state has its own call.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CyclePatch {
    pub name: Option<String>,
    #[serde(default, deserialize_with = "present")]
    pub objective: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub criteria: Option<Option<String>>,
    #[serde(default, deserialize_with = "present")]
    pub initiative_id: Option<Option<i64>>,
    pub position: Option<i64>,
}

const SELECT: &str = "SELECT id, project_id, name, objective, criteria, state, initiative_id,
            position, created, updated
     FROM cycle";

fn cycle_row(row: &Row<'_>) -> rusqlite::Result<Cycle> {
    Ok(Cycle {
        id: row.get(0)?,
        project_id: row.get(1)?,
        name: row.get(2)?,
        objective: row.get(3)?,
        criteria: row.get(4)?,
        state: row.get(5)?,
        initiative_id: row.get(6)?,
        position: row.get(7)?,
        created: row.get(8)?,
        updated: row.get(9)?,
    })
}

fn find(conn: &Connection, project_id: i64, id: i64) -> Result<Cycle, StoreError> {
    conn.query_row(
        &format!("{SELECT} WHERE id = ?1 AND project_id = ?2"),
        [id, project_id],
        cycle_row,
    )
    .optional()?
    .ok_or_else(|| not_found("cycle"))
}

pub fn list_cycles(
    conn: &Connection,
    project_key: &str,
    state: Option<CycleState>,
) -> Result<Vec<Cycle>, StoreError> {
    let project = get_project(conn, project_key)?;
    let mut stmt = conn.prepare(&format!(
        "{SELECT} WHERE project_id = ?1 AND (?2 IS NULL OR state = ?2) ORDER BY position, id"
    ))?;
    let cycles = stmt
        .query_map(params![project.id, state], cycle_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(cycles)
}

pub fn get_cycle(conn: &Connection, project_key: &str, id: i64) -> Result<Cycle, StoreError> {
    let project = get_project(conn, project_key)?;
    find(conn, project.id, id)
}

/// A card of a cycle, with the column it stands in.
#[derive(Debug, Clone)]
pub struct CycleCard {
    pub number: i64,
    pub title: String,
    pub column: String,
    pub state_type: StateType,
    pub archived: bool,
}

/// The cards the cycle holds, by number. A closed cycle keeps the cards it had.
pub fn cycle_cards(conn: &Connection, cycle_id: i64) -> Result<Vec<CycleCard>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT i.number, i.title, c.name, c.state_type, i.archived
         FROM cycle_card m JOIN issue i ON i.id = m.issue_id
         JOIN \"column\" c ON c.id = i.column_id
         WHERE m.cycle_id = ?1 ORDER BY i.number",
    )?;
    let cards = stmt
        .query_map([cycle_id], |row| {
            Ok(CycleCard {
                number: row.get(0)?,
                title: row.get(1)?,
                column: row.get(2)?,
                state_type: row.get(3)?,
                archived: row.get(4)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(cards)
}

fn require_owner(actor: &Principal) -> Result<(), StoreError> {
    if actor.is_owner() {
        Ok(())
    } else {
        Err(Rejection::Forbidden("only an owner can change cycles".into()).into())
    }
}

fn clean_name(name: &str) -> Result<String, StoreError> {
    let name = name.trim();
    if (1..=MAX_NAME_CHARS).contains(&name.chars().count()) {
        Ok(name.to_string())
    } else {
        Err(invalid(format!(
            "cycle name must be 1-{MAX_NAME_CHARS} characters"
        )))
    }
}

fn check_text(what: &str, text: &str) -> Result<(), StoreError> {
    if text.chars().count() <= MAX_TEXT_CHARS {
        Ok(())
    } else {
        Err(invalid(format!(
            "{what} must be at most {MAX_TEXT_CHARS} characters"
        )))
    }
}

fn check_initiative(conn: &Connection, project_id: i64, id: i64) -> Result<(), StoreError> {
    crate::initiatives::find(conn, project_id, id).map(|_| ())
}

fn duplicate(name: &str) -> impl FnOnce() -> String + '_ {
    move || format!("the project already has a cycle named {name}")
}

pub fn create_cycle(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    new: NewCycle,
) -> Result<Cycle, StoreError> {
    require_owner(actor)?;
    let name = clean_name(&new.name)?;
    let objective = new.objective.unwrap_or_default();
    check_text("objective", &objective)?;
    let criteria = new.criteria.unwrap_or_default();
    check_text("criteria", &criteria)?;
    let project = get_project(tx, project_key)?;
    if let Some(initiative) = new.initiative_id {
        check_initiative(tx, project.id, initiative)?;
    }
    let position = match new.position {
        Some(position) => position,
        None => tx.query_row(
            "SELECT COALESCE(MAX(position), 0) FROM cycle WHERE project_id = ?1",
            [project.id],
            |row| row.get::<_, i64>(0).map(|last| last.saturating_add(1)),
        )?,
    };
    tx.execute(
        "INSERT INTO cycle
             (project_id, name, objective, criteria, initiative_id, position, created, updated)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
        params![
            project.id,
            name,
            objective,
            criteria,
            new.initiative_id,
            position,
            now
        ],
    )
    .map_err(|err| refusal(err, duplicate(&name)))?;
    let id = tx.last_insert_rowid();
    emit(
        tx,
        now,
        actor,
        project.id,
        "cycle",
        id,
        "cycle.created",
        &json!({
            "name": name,
            "objective": objective,
            "criteria": criteria,
            "state": CycleState::Planned,
            "initiative_id": new.initiative_id,
            "position": position,
        }),
    )?;
    let waiting: Option<i64> = tx
        .query_row(
            "SELECT id FROM cycle WHERE project_id = ?1 AND carry_pending <> 0",
            [project.id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(from) = waiting {
        cycle_tree::carry(tx, now, actor, project.id, from, id)?;
        tx.execute(
            "UPDATE cycle SET carry_pending = 0 WHERE project_id = ?1",
            [project.id],
        )?;
    }
    find(tx, project.id, id)
}

/// Where the unfinished cards of cycle `closed` go: the next cycle in the list
/// that is not closed, else the first one.
fn next_after(conn: &Connection, closed: &Cycle) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT id FROM cycle WHERE project_id = ?1 AND id <> ?2 AND state <> 'closed'
             ORDER BY (position, id) < (?3, ?2), position, id LIMIT 1",
            [closed.project_id, closed.id, closed.position],
            |row| row.get(0),
        )
        .optional()?)
}

fn changed(changes: &mut Map<String, Value>, field: &str, from: Value, to: Value) {
    if from != to {
        changes.insert(field.to_string(), json!({ "from": from, "to": to }));
    }
}

/// A patch that changes nothing writes nothing and emits no event. A closed
/// cycle cannot be changed.
pub fn update_cycle(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    patch: CyclePatch,
) -> Result<Cycle, StoreError> {
    require_owner(actor)?;
    let project = get_project(tx, project_key)?;
    let current = find(tx, project.id, id)?;
    let mut next = current.clone();
    if let Some(name) = &patch.name {
        next.name = clean_name(name)?;
    }
    if let Some(objective) = patch.objective {
        next.objective = objective.unwrap_or_default();
        check_text("objective", &next.objective)?;
    }
    if let Some(criteria) = patch.criteria {
        next.criteria = criteria.unwrap_or_default();
        check_text("criteria", &next.criteria)?;
    }
    if let Some(initiative) = patch.initiative_id {
        if let Some(initiative) = initiative {
            check_initiative(tx, project.id, initiative)?;
        }
        next.initiative_id = initiative;
    }
    if let Some(position) = patch.position {
        next.position = position;
    }

    let mut changes = Map::new();
    changed(&mut changes, "name", json!(current.name), json!(next.name));
    changed(
        &mut changes,
        "objective",
        json!(current.objective),
        json!(next.objective),
    );
    changed(
        &mut changes,
        "criteria",
        json!(current.criteria),
        json!(next.criteria),
    );
    changed(
        &mut changes,
        "initiative_id",
        json!(current.initiative_id),
        json!(next.initiative_id),
    );
    changed(
        &mut changes,
        "position",
        json!(current.position),
        json!(next.position),
    );
    if changes.is_empty() {
        return Ok(current);
    }
    if current.state == CycleState::Closed {
        return Err(conflict("a closed cycle cannot be changed"));
    }
    tx.execute(
        "UPDATE cycle SET name = ?1, objective = ?2, criteria = ?3, initiative_id = ?4,
             position = ?5, updated = ?6 WHERE id = ?7",
        params![
            next.name,
            next.objective,
            next.criteria,
            next.initiative_id,
            next.position,
            now,
            id
        ],
    )
    .map_err(|err| refusal(err, duplicate(&next.name)))?;
    emit(
        tx,
        now,
        actor,
        project.id,
        "cycle",
        id,
        "cycle.updated",
        &json!({ "changes": changes }),
    )?;
    find(tx, project.id, id)
}

/// Moves a cycle to another state. Asking for the state it is in changes
/// nothing and emits no event.
pub fn set_cycle_state(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    id: i64,
    to: CycleState,
) -> Result<Cycle, StoreError> {
    require_owner(actor)?;
    let project = get_project(tx, project_key)?;
    let current = find(tx, project.id, id)?;
    let from = current.state;
    if from == to {
        return Ok(current);
    }
    if !from.may_become(to) {
        return Err(conflict(format!(
            "a {} cycle cannot become {}",
            from.as_str(),
            to.as_str()
        )));
    }
    if to == CycleState::Open {
        let check = cycle_check::check(tx, project_key, id)?;
        if !check.ready {
            return Err(Rejection::CycleNotReady(Box::new(check)).into());
        }
    }
    tx.execute(
        "UPDATE cycle SET state = ?1, updated = ?2 WHERE id = ?3",
        params![to, now, id],
    )
    .map_err(|err| {
        refusal(err, || {
            "the project already has an open cycle; pause or close it first".to_string()
        })
    })?;
    failpoints::hit(Point::CycleMidState);
    emit(
        tx,
        now,
        actor,
        project.id,
        "cycle",
        id,
        "cycle.state_changed",
        &json!({ "name": current.name, "from": from, "to": to }),
    )?;
    if to == CycleState::Closed {
        match next_after(tx, &current)? {
            Some(next) => cycle_tree::carry(tx, now, actor, project.id, id, next)?,
            None => {
                tx.execute("UPDATE cycle SET carry_pending = 1 WHERE id = ?1", [id])?;
            }
        }
    }
    find(tx, project.id, id)
}

/// Puts a card in a cycle that is not closed, or takes it out (`None`). The
/// card leaves the cycle it was in; its closed cycles keep it. Its unfinished
/// subtasks come with it (see [`crate::cycle_tree`]); taking it out takes out
/// those that were with it. Asking for what is already so changes nothing and
/// emits no event.
pub fn set_card_cycle(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    cycle: Option<i64>,
) -> Result<IssueDetail, StoreError> {
    require_owner(actor)?;
    let project = get_project(tx, project_key)?;
    let card = issues::get_issue(tx, project_key, number)?;
    let (card_id, current) = (card.issue.id, card.issue.cycle_id);
    if let Some(id) = cycle
        && find(tx, project.id, id)?.state == CycleState::Closed
    {
        return Err(conflict("a closed cycle cannot be changed"));
    }
    if cycle.is_none() && current.is_none() {
        return Ok(card);
    }
    if cycle.is_some()
        && current != cycle
        && let Some(why) = crate::idea_state::refusal(tx, card_id)?
    {
        return Err(conflict(why));
    }
    // What moves, and from where.
    let mut moving = Vec::new();
    if current != cycle {
        moving.push((card_id, current));
    }
    for below in cycle_tree::unfinished_below(tx, card_id)? {
        let held = cycle_tree::current(tx, below)?;
        let comes = match cycle {
            Some(_) => held != cycle,
            None => held == current,
        };
        if comes {
            moving.push((below, held));
        }
    }
    let joins_open = match cycle {
        Some(id) => find(tx, project.id, id)?.state == CycleState::Open,
        None => false,
    };
    for (id, from) in moving {
        cycle_tree::place(tx, now, actor, project.id, id, from, cycle)?;
        // Asked of the card as a member; a refusal rolls the move back.
        if let Some(to) = cycle.filter(|_| joins_open) {
            cycle_check::may_join(tx, &project.key, to, id)?;
        }
    }
    issues::get_issue(tx, project_key, number)
}

/// The closed cycles that hold the card, in the order of the list.
pub fn closed_cycles_of(conn: &Connection, issue_id: i64) -> Result<Vec<i64>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT c.id FROM cycle_card m JOIN cycle c ON c.id = m.cycle_id
         WHERE m.issue_id = ?1 AND c.state = 'closed' ORDER BY c.position, c.id",
    )?;
    let ids = stmt
        .query_map([issue_id], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(ids)
}

/// Whether the card is in its project's open cycle.
pub fn in_open_cycle(conn: &Connection, issue_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM cycle_card m JOIN cycle c ON c.id = m.cycle_id
                        WHERE m.issue_id = ?1 AND c.state = 'open')",
        [issue_id],
        |row| row.get(0),
    )?)
}

/// Whether agents start only cards of the project's open cycle.
pub fn required(conn: &Connection, project_id: i64) -> Result<bool, StoreError> {
    let on: Option<bool> = conn
        .query_row(
            "SELECT require_open_cycle <> 0 FROM project WHERE id = ?1",
            [project_id],
            |row| row.get(0),
        )
        .optional()?;
    on.ok_or_else(|| not_found("project"))
}

/// Turns the requirement on or off; the owner only. One `project.updated`
/// event `{require_open_cycle}` when it changed; `false` and nothing written
/// when it was so already.
pub fn set_required(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    key: &str,
    on: bool,
) -> Result<bool, StoreError> {
    require_owner(actor)?;
    let project = get_project(tx, key)?;
    if required(tx, project.id)? == on {
        return Ok(false);
    }
    tx.execute(
        "UPDATE project SET require_open_cycle = ?1 WHERE id = ?2",
        params![on, project.id],
    )?;
    emit(
        tx,
        now,
        actor,
        project.id,
        "project",
        project.id,
        "project.updated",
        &json!({ "require_open_cycle": on }),
    )?;
    Ok(true)
}

/// A condition on a run `q`: it is queued and waits for its card to be in the
/// open cycle, or to meet the cycle's rules.
pub(crate) fn waits() -> String {
    format!(
        "(q.status = 'queued' AND q.question_id IS NULL
          AND ((EXISTS (SELECT 1 FROM project cp
                        WHERE cp.id = q.project_id AND cp.require_open_cycle <> 0)
                AND NOT EXISTS (SELECT 1 FROM cycle_card cm JOIN cycle cc ON cc.id = cm.cycle_id
                                WHERE cm.issue_id = q.issue_id AND cc.state = 'open'))
               OR {}))",
        cycle_check::held_run_sql()
    )
}

/// The name of [`CycleHold`] in decision events.
pub const CYCLE_HOLD_GATE: &str = "cycle";

/// Whether this queued run waits for the open cycle now.
pub(crate) fn queued_waits(conn: &Connection, run_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM run q WHERE q.id = ?1 AND {})",
            waits()
        ),
        [run_id],
        |row| row.get(0),
    )?)
}

/// The block on starting a run of the card, if the project's requirement or a
/// rule of the open cycle holds it back.
fn hold_on(conn: &Connection, issue_id: i64) -> Result<Option<Block>, StoreError> {
    if let Some(check) = cycle_check::of_open_card(conn, issue_id)? {
        return Ok(Some(Block {
            reason: format!(
                "the card is not started until this is fixed. {}",
                check.text()
            ),
            owner: Owner::Cycles,
            lasting: Lasting::Permanent,
            lift: Lift::Nobody,
        }));
    }
    let asked: bool = conn.query_row(
        "SELECT p.require_open_cycle <> 0 FROM issue i JOIN project p ON p.id = i.project_id
         WHERE i.id = ?1",
        [issue_id],
        |row| row.get(0),
    )?;
    if !asked || in_open_cycle(conn, issue_id)? {
        return Ok(None);
    }
    let own: Option<(String, CycleState)> = conn
        .query_row(
            "SELECT c.name, c.state FROM cycle_card m JOIN cycle c ON c.id = m.cycle_id
             WHERE m.issue_id = ?1 AND c.state <> 'closed'",
            [issue_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let (why, lasting) = match own {
        Some((name, state)) => (
            format!("the card's cycle \"{name}\" is {}", state.as_str()),
            Lasting::Temporary,
        ),
        None => ("the card is in no cycle".to_string(), Lasting::Permanent),
    };
    Ok(Some(Block {
        reason: format!("{why}; only cards of the open cycle start"),
        owner: Owner::Cycles,
        lasting,
        lift: Lift::Nobody,
    }))
}

/// The requirement as an execution gate, guarding the start of a run. No run
/// is exempt and "Run anyway" does not lift it: the card joins the open cycle,
/// or the owner changes the cycle or the setting.
pub struct CycleHold;

impl Gate for CycleHold {
    fn name(&self) -> &'static str {
        CYCLE_HOLD_GATE
    }

    fn guards(&self, operation: Operation) -> bool {
        operation == Operation::StartRun
    }

    fn rechecked_on(&self) -> &'static [&'static str] {
        &[
            "cycle.state_changed",
            "issue.updated",
            "issue.moved",
            "issue.archived",
            "issue.unarchived",
            "issue.created",
            "link.added",
            "link.removed",
            "project.updated",
        ]
    }

    fn check(
        &self,
        conn: &Connection,
        _: Operation,
        subject: &Subject,
    ) -> Result<Verdict, StoreError> {
        let issue = match *subject {
            Subject::Issue { issue_id, .. } => Some(issue_id),
            Subject::Run { run_id, .. } => conn
                .query_row(
                    "SELECT issue_id FROM run WHERE id = ?1 AND status = 'queued'",
                    [run_id],
                    |row| row.get(0),
                )
                .optional()?,
            Subject::Firing { .. } | Subject::Move { .. } | Subject::Change { .. } => None,
        };
        let block = match issue {
            Some(issue) => hold_on(conn, issue)?,
            None => None,
        };
        Ok(block.map_or(Verdict::Allow, Verdict::Block))
    }
}

/// Takes the initiative off every cycle that names it, before it is deleted.
pub(crate) fn unlink_initiative(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_id: i64,
    initiative_id: i64,
) -> Result<(), StoreError> {
    let mut stmt = tx.prepare("SELECT id FROM cycle WHERE initiative_id = ?1 ORDER BY id")?;
    let ids = stmt
        .query_map([initiative_id], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    drop(stmt);
    for id in ids {
        tx.execute(
            "UPDATE cycle SET initiative_id = NULL, updated = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        emit(
            tx,
            now,
            actor,
            project_id,
            "cycle",
            id,
            "cycle.updated",
            &json!({ "changes": { "initiative_id": { "from": initiative_id, "to": null } } }),
        )?;
    }
    Ok(())
}
