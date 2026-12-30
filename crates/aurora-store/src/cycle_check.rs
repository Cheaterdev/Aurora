//! The plain rules a cycle meets before it opens. Every card says what to do
//! and has a team (a card with subtasks needs none), no cards wait for each
//! other in a circle, and every card linked to one of the cycle is in the cycle
//! or already done. The check follows the tree: subtasks and what a card above
//! waits for count, the card above itself does not.
//!
//! [`check`] changes nothing and reports all problems at once, with the cards
//! that would have to join. [`crate::cycles::set_cycle_state`] refuses to open a
//! cycle with problems. In a cycle that is already open, a card with a problem
//! is not started: [`crate::cycles::CycleHold`].
//!
//! Cards of an accepted plan and of the open cycle are also kept sound: the
//! writes which would empty one or link it to a gone card are refused.

use std::collections::{BTreeMap, HashSet};

use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;

use crate::StoreError;
use crate::cycles::CycleState;
use crate::issues::Issue;
use crate::links;
use crate::projects::{StateType, conflict, get_project, not_found};

// The rules are SQL fragments because the run queue asks them too. `i` is the
// card and `c` its column.

/// The one place that says what "has a team" means.
/// A card with subtasks is not built, so it needs none.
const NO_TEAM: &str = "(i.assignee_id IS NULL AND i.context_id IS NULL
      AND NOT EXISTS (SELECT 1 FROM issue st JOIN \"column\" stc ON stc.id = st.column_id
                      WHERE st.parent_id = i.id AND st.archived = 0
                            AND stc.state_type <> 'canceled'))";
const NO_TEAM_FIX: &str = "give it an assignee or a project context";

const NO_DESCRIPTION: &str = "(trim(i.description, ' ' || char(9, 10, 11, 12, 13)) = '')";

/// Every connection of a card, seen from `card`. `blocked` is a card that waits
/// for it; unlike the others it need not be in the cycle.
const NEIGHBOURS: &str = "(SELECT to_issue_id AS card, from_issue_id AS other, 'blocker' AS rel
        FROM issue_link WHERE kind = 'blocks'
      UNION ALL SELECT from_issue_id, to_issue_id, 'blocked' FROM issue_link WHERE kind = 'blocks'
      UNION ALL SELECT from_issue_id, to_issue_id, 'related' FROM issue_link WHERE kind = 'relates'
      UNION ALL SELECT to_issue_id, from_issue_id, 'related' FROM issue_link WHERE kind = 'relates'
      UNION ALL SELECT id, parent_id, 'parent' FROM issue WHERE parent_id IS NOT NULL
      UNION ALL SELECT parent_id, id, 'child' FROM issue WHERE parent_id IS NOT NULL)";

/// Whether the neighbour `n` (its card `o`, column `oc`) breaks a rule for a
/// card of the cycle `cycle`. The card above need not be in it: a branch can be
/// in a cycle alone.
fn bad_neighbour(cycle: &str) -> String {
    format!(
        "(o.archived <> 0 OR oc.state_type = 'canceled'
          OR (n.rel NOT IN ('blocked', 'parent') AND oc.state_type <> 'completed'
              AND NOT EXISTS (SELECT 1 FROM cycle_card s
                              WHERE s.cycle_id = {cycle} AND s.issue_id = o.id)))"
    )
}

/// A condition on a run `q`: its card is in the open cycle, not done, and
/// breaks a rule. Circles are left out: such cards already wait for their
/// blockers.
pub(crate) fn held_run_sql() -> String {
    let bad = bad_neighbour("cm.cycle_id");
    format!(
        "EXISTS (SELECT 1 FROM cycle_card cm
                 JOIN cycle cc ON cc.id = cm.cycle_id AND cc.state = 'open'
                 JOIN issue i ON i.id = cm.issue_id
                 JOIN \"column\" c ON c.id = i.column_id
                 WHERE cm.issue_id = q.issue_id AND c.state_type <> 'completed'
                   AND (i.archived <> 0 OR c.state_type = 'canceled'
                        OR {NO_DESCRIPTION} OR {NO_TEAM}
                        OR EXISTS (SELECT 1 FROM {NEIGHBOURS} n
                                   JOIN issue o ON o.id = n.other
                                   JOIN \"column\" oc ON oc.id = o.column_id
                                   WHERE n.card = cm.issue_id AND {bad})))"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProblemKind {
    Canceled,
    Archived,
    NoDescription,
    NoTeam,
    BlockCircle,
    LinkToCanceled,
    LinkToArchived,
    LinkedOutside,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub kind: ProblemKind,
    /// The card of the cycle, `KEY-n`.
    pub card: String,
    /// The card at the other end of the connection.
    pub other: Option<String>,
    /// Names the card and the fix.
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HeldBy {
    pub id: i64,
    pub name: String,
    pub state: CycleState,
}

/// A card that would have to join the cycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Proposal {
    pub number: i64,
    pub identifier: String,
    pub title: String,
    pub column: String,
    /// Why it is needed, one line for each connection.
    pub reasons: Vec<String>,
    /// The cycle it is in now; adding it moves it.
    pub cycle: Option<HeldBy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub ready: bool,
    pub problems: Vec<Problem>,
    /// By number.
    pub proposals: Vec<Proposal>,
}

impl Check {
    pub fn text(&self) -> String {
        let all: Vec<&str> = self.problems.iter().map(|p| p.text.as_str()).collect();
        all.join(" ")
    }

    pub(crate) fn refusal(&self) -> String {
        format!("The cycle cannot open. {}", self.text())
    }
}

struct Card {
    id: i64,
    number: i64,
    done: bool,
    canceled: bool,
    archived: bool,
    no_description: bool,
    no_team: bool,
}

fn cards(conn: &Connection, cycle_id: i64, only: Option<i64>) -> Result<Vec<Card>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "SELECT i.id, i.number, c.state_type, i.archived <> 0, {NO_DESCRIPTION}, {NO_TEAM}
         FROM cycle_card m JOIN issue i ON i.id = m.issue_id
         JOIN \"column\" c ON c.id = i.column_id
         WHERE m.cycle_id = ?1 AND (?2 IS NULL OR i.id = ?2) ORDER BY i.number"
    ))?;
    let rows = stmt
        .query_map(params![cycle_id, only], |row| {
            let state: StateType = row.get(2)?;
            Ok(Card {
                id: row.get(0)?,
                number: row.get(1)?,
                done: state == StateType::Completed,
                canceled: state == StateType::Canceled,
                archived: row.get(3)?,
                no_description: row.get(4)?,
                no_team: row.get(5)?,
            })
        })?
        .collect::<Result<_, _>>()?;
    Ok(rows)
}

/// What is wrong with the card itself, whatever it is connected to.
fn own_problems(key: &str, card: &Card) -> Vec<Problem> {
    let name = format!("{key}-{}", card.number);
    let problem = |kind, text: String| Problem {
        kind,
        card: name.clone(),
        other: None,
        text,
    };
    if card.archived {
        let text = format!("{name} is archived: restore it or take it out of the cycle.");
        return vec![problem(ProblemKind::Archived, text)];
    }
    if card.canceled {
        let text = format!("{name} is canceled: take it out of the cycle.");
        return vec![problem(ProblemKind::Canceled, text)];
    }
    let mut found = Vec::new();
    if card.no_description {
        let text = format!("{name} has no description: write what to do.");
        found.push(problem(ProblemKind::NoDescription, text));
    }
    if card.no_team {
        let text = format!("{name} has no team: {NO_TEAM_FIX}.");
        found.push(problem(ProblemKind::NoTeam, text));
    }
    found
}

struct Neighbour {
    id: i64,
    number: i64,
    title: String,
    column: String,
    state: StateType,
    archived: bool,
    /// How it is connected to the card.
    relations: Vec<String>,
}

fn words(relation: &str) -> &'static str {
    match relation {
        "blocker" => "its blocker",
        "blocked" => "blocked by it",
        "parent" => "its parent",
        "above" => "what a card above it waits for",
        "child" => "its subtask",
        _ => "related to it",
    }
}

fn bad_neighbours(
    conn: &Connection,
    cycle_id: i64,
    card_id: i64,
) -> Result<Vec<Neighbour>, StoreError> {
    let bad = bad_neighbour("?2");
    let above = links::blockers_above!("?1");
    let mut stmt = conn.prepare(&format!(
        "SELECT o.id, o.number, o.title, oc.name, oc.state_type, o.archived <> 0, n.rel
         FROM (SELECT other, rel FROM {NEIGHBOURS} WHERE card = ?1
               UNION SELECT from_issue_id, 'above' FROM issue_link
                     WHERE from_issue_id IN ({above})) n
         JOIN issue o ON o.id = n.other
         JOIN \"column\" oc ON oc.id = o.column_id
         WHERE {bad}
         ORDER BY o.number, n.rel"
    ))?;
    let rows = stmt
        .query_map([card_id, cycle_id], |row| {
            Ok(Neighbour {
                id: row.get(0)?,
                number: row.get(1)?,
                title: row.get(2)?,
                column: row.get(3)?,
                state: row.get(4)?,
                archived: row.get(5)?,
                relations: vec![row.get(6)?],
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out: Vec<Neighbour> = Vec::new();
    for row in rows {
        match out.last_mut() {
            Some(last) if last.id == row.id => last.relations.extend(row.relations),
            _ => out.push(row),
        }
    }
    Ok(out)
}

fn held_by(conn: &Connection, issue_id: i64) -> Result<Option<HeldBy>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT c.id, c.name, c.state FROM cycle_card m JOIN cycle c ON c.id = m.cycle_id
             WHERE m.issue_id = ?1 AND c.state <> 'closed'",
            [issue_id],
            |row| {
                Ok(HeldBy {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    state: row.get(2)?,
                })
            },
        )
        .optional()?)
}

/// The numbers of the cards on a block circle through `start`, itself included;
/// empty when there is none.
fn circle(conn: &Connection, start: i64) -> Result<Vec<(i64, i64)>, StoreError> {
    let reached = links::waiting_on(conn, start)?;
    if !reached.contains(&start) {
        return Ok(Vec::new());
    }
    let mut members = Vec::new();
    for id in reached {
        if id == start || links::waiting_on(conn, id)?.contains(&start) {
            let number: i64 =
                conn.query_row("SELECT number FROM issue WHERE id = ?1", [id], |r| r.get(0))?;
            members.push((number, id));
        }
    }
    members.sort_unstable();
    Ok(members)
}

fn evaluate(
    conn: &Connection,
    key: &str,
    cycle_id: i64,
    cards: &[Card],
) -> Result<Check, StoreError> {
    let name = |number: i64| format!("{key}-{number}");
    let mut problems = Vec::new();
    let mut proposals: BTreeMap<i64, Proposal> = BTreeMap::new();
    let mut circled: HashSet<i64> = HashSet::new();
    for card in cards {
        let this = name(card.number);
        problems.extend(own_problems(key, card));
        if !circled.contains(&card.id) {
            let members = circle(conn, card.id)?;
            if !members.is_empty() {
                circled.extend(members.iter().map(|(_, id)| *id));
                let all: Vec<String> = members.iter().map(|(number, _)| name(*number)).collect();
                problems.push(Problem {
                    kind: ProblemKind::BlockCircle,
                    card: this.clone(),
                    other: None,
                    text: format!(
                        "{} block each other in a circle: remove one of the blocking links.",
                        all.join(", ")
                    ),
                });
            }
        }
        // A card that must leave the cycle brings nothing with it.
        if card.archived || card.canceled {
            continue;
        }
        for other in bad_neighbours(conn, cycle_id, card.id)? {
            let that = name(other.number);
            let how: Vec<&str> = other.relations.iter().map(|r| words(r)).collect();
            let how = how.join(", ");
            let (kind, text) = if other.archived {
                (
                    ProblemKind::LinkToArchived,
                    format!(
                        "{this} is linked to {that} ({how}), which is archived: remove the link."
                    ),
                )
            } else if other.state == StateType::Canceled {
                (
                    ProblemKind::LinkToCanceled,
                    format!(
                        "{this} is linked to {that} ({how}), which is canceled: remove the link."
                    ),
                )
            } else {
                let held = held_by(conn, other.id)?;
                let elsewhere = held
                    .as_ref()
                    .map(|h| format!(", now in the cycle \"{}\",", h.name))
                    .unwrap_or_default();
                let reason = format!("{that} is {how} for {this}");
                proposals
                    .entry(other.number)
                    .or_insert_with(|| Proposal {
                        number: other.number,
                        identifier: that.clone(),
                        title: other.title.clone(),
                        column: other.column.clone(),
                        reasons: Vec::new(),
                        cycle: held,
                    })
                    .reasons
                    .push(reason);
                (
                    ProblemKind::LinkedOutside,
                    format!(
                        "{this} needs {that} ({how}){elsewhere} in this cycle or done: add it or \
                         remove the link."
                    ),
                )
            };
            problems.push(Problem {
                kind,
                card: this.clone(),
                other: Some(that),
                text,
            });
        }
    }
    Ok(Check {
        ready: problems.is_empty(),
        problems,
        proposals: proposals.into_values().collect(),
    })
}

/// Everything that keeps the cycle from opening. Refused for a closed cycle.
pub fn check(conn: &Connection, project_key: &str, cycle_id: i64) -> Result<Check, StoreError> {
    let project = get_project(conn, project_key)?;
    let state: CycleState = conn
        .query_row(
            "SELECT state FROM cycle WHERE id = ?1 AND project_id = ?2",
            [cycle_id, project.id],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| not_found("cycle"))?;
    if state == CycleState::Closed {
        return Err(conflict("a closed cycle cannot be opened again"));
    }
    evaluate(conn, &project.key, cycle_id, &cards(conn, cycle_id, None)?)
}

/// What is wrong with one card of an open cycle, if it is not done yet.
pub(crate) fn of_open_card(conn: &Connection, issue_id: i64) -> Result<Option<Check>, StoreError> {
    let found: Option<(i64, String)> = conn
        .query_row(
            "SELECT c.id, p.key FROM cycle_card m
             JOIN cycle c ON c.id = m.cycle_id JOIN project p ON p.id = c.project_id
             WHERE m.issue_id = ?1 AND c.state = 'open'",
            [issue_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((cycle_id, key)) = found else {
        return Ok(None);
    };
    let mut card = cards(conn, cycle_id, Some(issue_id))?;
    card.retain(|c| !c.done);
    let check = evaluate(conn, &key, cycle_id, &card)?;
    Ok((!check.ready).then_some(check))
}

/// Why the card must stay sound, if it has to: it was made from an accepted
/// plan, or it is in the open cycle.
fn bound(conn: &Connection, issue_id: i64) -> Result<Option<&'static str>, StoreError> {
    let (planned, open): (bool, bool) = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM idea_card WHERE issue_id = ?1),
                EXISTS (SELECT 1 FROM cycle_card m JOIN cycle c ON c.id = m.cycle_id
                        WHERE m.issue_id = ?1 AND c.state = 'open')",
        [issue_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    Ok(if open {
        Some("is in the open cycle")
    } else if planned {
        Some("is a card of an accepted plan")
    } else {
        None
    })
}

// The two below say the same as [`NO_DESCRIPTION`] and [`NO_TEAM`].

fn blank(card: &Issue) -> bool {
    card.description
        .trim_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r'])
        .is_empty()
}

fn teamless(card: &Issue) -> bool {
    card.assignee_id.is_none() && card.context_id.is_none()
}

/// Refuses an edit that takes the description or the team from a card which
/// must stay sound. A card that lacks one already can still be edited.
pub(crate) fn guard_edit(
    conn: &Connection,
    before: &Issue,
    after: &Issue,
) -> Result<(), StoreError> {
    let description = blank(after) && !blank(before);
    let team =
        teamless(after) && !teamless(before) && !crate::parents::has_subtasks(conn, before.id)?;
    if !description && !team {
        return Ok(());
    }
    let Some(why) = bound(conn, before.id)? else {
        return Ok(());
    };
    let mut text = format!("{} {why}.", before.identifier);
    if description {
        text.push_str(" It would have no description: write what to do instead of emptying it.");
    }
    if team {
        text.push_str(&format!(" It would have no team: {NO_TEAM_FIX}."));
    }
    Err(conflict(text))
}

/// Refuses a new link from a card which must stay sound to one that is gone.
pub(crate) fn guard_link(
    conn: &Connection,
    key: &str,
    one: i64,
    other: i64,
) -> Result<(), StoreError> {
    let end = |id: i64| {
        conn.query_row(
            "SELECT i.number, i.archived <> 0, c.state_type FROM issue i
             JOIN \"column\" c ON c.id = i.column_id WHERE i.id = ?1",
            [id],
            |row| {
                let number: i64 = row.get(0)?;
                let archived: bool = row.get(1)?;
                let state: StateType = row.get(2)?;
                let gone = if archived {
                    Some("archived")
                } else if state == StateType::Canceled {
                    Some("canceled")
                } else {
                    None
                };
                Ok((number, gone))
            },
        )
    };
    for (card, target) in [(one, other), (other, one)] {
        let ((number, card_gone), (that, target_gone)) = (end(card)?, end(target)?);
        let Some(gone) = target_gone.filter(|_| card_gone.is_none()) else {
            continue;
        };
        if let Some(why) = bound(conn, card)? {
            return Err(conflict(format!(
                "{key}-{number} {why} and cannot be linked to {key}-{that}, which is {gone}: \
                 restore that card first, or leave the link out."
            )));
        }
    }
    Ok(())
}

/// Refuses to put into an open cycle a card that could never be started there.
/// Its connections are not asked: linked cards can only join one at a time.
pub(crate) fn may_join(
    conn: &Connection,
    key: &str,
    cycle_id: i64,
    issue_id: i64,
) -> Result<(), StoreError> {
    let problems: Vec<String> = cards(conn, cycle_id, Some(issue_id))?
        .iter()
        .flat_map(|card| own_problems(key, card))
        .map(|p| p.text)
        .collect();
    if problems.is_empty() {
        Ok(())
    } else {
        Err(conflict(format!(
            "The card cannot join the open cycle. {}",
            problems.join(" ")
        )))
    }
}
