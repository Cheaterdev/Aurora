//! From a proposed breakdown to cards: the check a proposal has to pass, and
//! accepting it, which makes the cards under a new initiative.
//!
//! A proposal passes when every must requirement is covered by a task, every
//! task covers a requirement, the dependencies form no cycle, no task repeats
//! the title of another task or of an unfinished card, and every card the tasks
//! would make passes the project's readiness checks (while its intake gate is
//! on).

use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::json;

use crate::StoreError;
use crate::auth::Principal;
use crate::idea_planning::{self, Breakdown, Proposal, Size, Task};
use crate::ideas::{self, Idea, IdeaDetail, RequirementKind, Stage};
use crate::initiatives::{self, NewInitiative};
use crate::intake;
use crate::issues::{self, NewIssue};
use crate::links::{self, LinkKind};
use crate::projects::{self, Project, conflict};

const SIZE_LABEL_COLOR: &str = "#8a8f98";
const MAX_INITIATIVE_TITLE_CHARS: usize = 80;
const MAX_QUOTED_CHARS: usize = 300;

/// A card made for a task of an accepted proposal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IdeaCard {
    /// `KEY-n`.
    pub issue: String,
    pub task: String,
    /// The version of the idea the card was planned from.
    pub idea_version: i64,
    /// Ids of the requirements the card covers.
    pub requirements: Vec<i64>,
}

fn size_label(size: Size) -> &'static str {
    match size {
        Size::Small => "size-S",
        Size::Medium => "size-M",
        Size::Large => "size-L",
    }
}

/// The keys of the tasks that wait on each other, in breakdown order.
fn in_cycle(breakdown: &Breakdown) -> Vec<&str> {
    let mut waiting: HashMap<&str, HashSet<&str>> = breakdown
        .tasks
        .iter()
        .map(|t| {
            let on = t.depends_on.iter().map(String::as_str).collect();
            (t.key.as_str(), on)
        })
        .collect();
    // Take away what can be done, then what nothing left waits for.
    loop {
        let free: Vec<&str> = waiting
            .iter()
            .filter(|(key, on)| {
                on.iter().all(|k| !waiting.contains_key(k))
                    || !waiting.values().any(|other| other.contains(*key))
            })
            .map(|(key, _)| *key)
            .collect();
        if free.is_empty() {
            break;
        }
        for key in free {
            waiting.remove(key);
        }
    }
    breakdown
        .tasks
        .iter()
        .map(|t| t.key.as_str())
        .filter(|k| waiting.contains_key(k))
        .collect()
}

fn unfinished_card_titled(
    conn: &Connection,
    project: &Project,
    title: &str,
) -> Result<Option<i64>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT i.number, i.title FROM issue i JOIN \"column\" c ON c.id = i.column_id
         WHERE i.project_id = ?1 AND i.archived = 0
           AND c.state_type NOT IN ('completed', 'canceled')
         ORDER BY i.number",
    )?;
    let wanted = title.trim().to_lowercase();
    let mut rows = stmt.query([project.id])?;
    while let Some(row) = rows.next()? {
        if row.get::<_, String>(1)?.trim().to_lowercase() == wanted {
            return Ok(Some(row.get(0)?));
        }
    }
    Ok(None)
}

/// Everything wrong with the breakdown; empty when it passes. Changes nothing.
pub(crate) fn check(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    idea: &IdeaDetail,
    breakdown: &Breakdown,
) -> Result<Vec<String>, StoreError> {
    let mut problems = Vec::new();
    for requirement in &idea.requirements {
        let covered = breakdown
            .coverage
            .iter()
            .any(|c| c.requirement_id == requirement.id && !c.tasks.is_empty());
        if requirement.kind == RequirementKind::Must && !covered {
            problems.push(format!(
                "must requirement {} is not covered by any task",
                requirement.id
            ));
        }
    }
    let mut titles = HashSet::new();
    for task in &breakdown.tasks {
        if !breakdown
            .coverage
            .iter()
            .any(|c| c.tasks.contains(&task.key))
        {
            problems.push(format!("task {:?} covers no requirement", task.key));
        }
        if !titles.insert(task.title.trim().to_lowercase()) {
            problems.push(format!(
                "task {:?} has the same title as another task",
                task.key
            ));
        }
        if let Some(number) = unfinished_card_titled(tx, project, &task.title)? {
            problems.push(format!(
                "task {:?} repeats the unfinished card {}-{number}",
                task.key, project.key
            ));
        }
    }
    let cycle = in_cycle(breakdown);
    if !cycle.is_empty() {
        problems.push(format!(
            "the dependencies form a cycle through the tasks {}",
            cycle.join(", ")
        ));
        // Cards with such links cannot be made, so there is nothing to try.
        return Ok(problems);
    }
    if task_type(tx, project)?.is_none() {
        problems.push("the project has no issue type, so no card can be made".to_string());
        return Ok(problems);
    }
    // The readiness checks look at cards, so the cards are made and then taken
    // back.
    tx.execute_batch("SAVEPOINT idea_check")?;
    let tried = unready(tx, now, actor, project, idea, breakdown);
    tx.execute_batch("ROLLBACK TO idea_check; RELEASE idea_check")?;
    problems.extend(tried?);
    Ok(problems)
}

fn unready(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    idea: &IdeaDetail,
    breakdown: &Breakdown,
) -> Result<Vec<String>, StoreError> {
    let (_, cards) = make_cards(tx, now, actor, project, idea, breakdown)?;
    let mut problems = Vec::new();
    for (task, number) in breakdown.tasks.iter().zip(cards) {
        let card = issues::get_issue(tx, &project.key, number)?.issue;
        let Some(readiness) = intake::readiness_of(tx, project.id, card.id, card.column_id)? else {
            break;
        };
        for state in readiness.checks.iter().filter(|c| !c.passed) {
            problems.push(format!(
                "task {:?} fails the readiness check {}: it needs {}",
                task.key,
                state.check.name(),
                state.requirement
            ));
        }
    }
    Ok(problems)
}

/// The "Task" type of the project, else its first.
fn task_type(conn: &Connection, project: &Project) -> Result<Option<i64>, StoreError> {
    let types = projects::list_issue_types(conn, &project.key)?;
    Ok(types
        .iter()
        .find(|t| t.name.eq_ignore_ascii_case("task"))
        .or(types.first())
        .map(|t| t.id))
}

fn label(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    name: &str,
) -> Result<i64, StoreError> {
    let found = projects::list_labels(tx, &project.key)?
        .into_iter()
        .find(|l| l.name.eq_ignore_ascii_case(name));
    match found {
        Some(label) => Ok(label.id),
        None => {
            Ok(projects::create_label(tx, now, actor, &project.key, name, SIZE_LABEL_COLOR)?.id)
        }
    }
}

/// The idea's title as an initiative name nothing else in the project has.
fn initiative_name(
    conn: &Connection,
    project: &Project,
    idea: &Idea,
) -> Result<String, StoreError> {
    let title: String = idea
        .title
        .chars()
        .take(MAX_INITIATIVE_TITLE_CHARS)
        .collect();
    let mut name = title.trim().to_string();
    let mut attempt = 1;
    while conn
        .query_row(
            "SELECT 1 FROM initiative WHERE project_id = ?1 AND name = ?2 COLLATE NOCASE",
            params![project.id, name],
            |_| Ok(()),
        )
        .optional()?
        .is_some()
    {
        name = format!("{} (idea {}, {attempt})", title.trim(), idea.number);
        attempt += 1;
    }
    Ok(name)
}

fn description(idea: &IdeaDetail, task: &Task, requirements: &[i64]) -> String {
    let mut text = format!(
        "Goal: {}\n\nDone when: {}\n\nPlanned from idea {} (\"{}\"), version {}.",
        task.goal.trim(),
        task.done_when.trim(),
        idea.idea.number,
        idea.idea.title,
        idea.idea.version
    );
    if !requirements.is_empty() {
        text.push_str("\n\nCovers:");
        for requirement in idea
            .requirements
            .iter()
            .filter(|r| requirements.contains(&r.id))
        {
            let start: String = requirement
                .text
                .trim()
                .chars()
                .take(MAX_QUOTED_CHARS)
                .collect();
            text.push_str(&format!("\n- requirement {}: {start}", requirement.id));
        }
    }
    text
}

fn covered_by(breakdown: &Breakdown, key: &str) -> Vec<i64> {
    breakdown
        .coverage
        .iter()
        .filter(|c| c.tasks.iter().any(|t| t == key))
        .map(|c| c.requirement_id)
        .collect()
}

/// Makes the initiative, the cards and their blocking links. Returns the
/// initiative's id and the card numbers in breakdown order.
fn make_cards(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    idea: &IdeaDetail,
    breakdown: &Breakdown,
) -> Result<(i64, Vec<i64>), StoreError> {
    let new = NewInitiative {
        name: initiative_name(tx, project, &idea.idea)?,
        description: Some(format!(
            "Delivers idea {}, version {}.",
            idea.idea.number, idea.idea.version
        )),
        ..NewInitiative::default()
    };
    let initiative = initiatives::create_initiative(tx, now, actor, &project.key, new)?
        .initiative
        .id;
    let type_id = task_type(tx, project)?;
    let mut numbers = BTreeMap::new();
    let mut made = Vec::new();
    for task in &breakdown.tasks {
        let new = NewIssue {
            title: task.title.clone(),
            description: Some(description(idea, task, &covered_by(breakdown, &task.key))),
            type_id,
            initiative: Some(initiative),
            labels: vec![label(tx, now, actor, project, size_label(task.size))?],
            ..NewIssue::default()
        };
        let card = issues::create_issue(tx, now, actor, &project.key, new)?.issue;
        numbers.insert(task.key.as_str(), card.number);
        made.push((card.id, card.number));
    }
    for task in &breakdown.tasks {
        for blocker in &task.depends_on {
            let (Some(&from), Some(&to)) = (
                numbers.get(blocker.as_str()),
                numbers.get(task.key.as_str()),
            ) else {
                continue;
            };
            links::add_link(tx, now, actor, &project.key, from, to, LinkKind::Blocks)?;
        }
    }
    // After the links, since a review is of the links as they are.
    for (task, &(id, _)) in breakdown.tasks.iter().zip(&made) {
        let linked = !task.depends_on.is_empty()
            || breakdown
                .tasks
                .iter()
                .any(|t| t.depends_on.contains(&task.key));
        let alone = (!linked).then(|| {
            format!(
                "A task of idea {} that depends on no other",
                idea.idea.number
            )
        });
        intake::mark_accepted(tx, now, actor, project.id, id, alone)?;
    }
    Ok((initiative, made.into_iter().map(|(_, n)| n).collect()))
}

/// Makes the cards of a proposal that passed the check and moves the idea to
/// delivery. The caller has checked who may and that the proposal is current.
pub(crate) fn deliver(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    idea: &IdeaDetail,
    proposal: &Proposal,
    automatic: bool,
) -> Result<(), StoreError> {
    let breakdown = &proposal.breakdown;
    let (initiative, numbers) = make_cards(tx, now, actor, project, idea, breakdown)?;
    let mut identifiers = Vec::new();
    for (task, number) in breakdown.tasks.iter().zip(numbers) {
        let issue_id = issues::get_issue(tx, &project.key, number)?.issue.id;
        tx.execute(
            "INSERT INTO idea_card (issue_id, idea_id, proposal_id, idea_version, task_key)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                issue_id,
                idea.idea.id,
                proposal.id,
                proposal.idea_version,
                task.key
            ],
        )?;
        for requirement in covered_by(breakdown, &task.key) {
            tx.execute(
                "INSERT INTO idea_card_requirement (issue_id, requirement_id) VALUES (?1, ?2)",
                [issue_id, requirement],
            )?;
        }
        identifiers.push(format!("{}-{number}", project.key));
    }
    tx.execute(
        "UPDATE idea_proposal SET accepted = ?1, accepted_by = ?2, initiative_id = ?3
         WHERE id = ?4",
        [now, actor.user_id, initiative, proposal.id],
    )?;
    let current = ideas::find(tx, project.id, idea.idea.number)?;
    ideas::set_planning_stage(
        tx,
        now,
        actor,
        &current,
        Stage::InDelivery,
        "idea.breakdown_accepted",
        json!({
            "proposal_id": proposal.id,
            "initiative": initiative,
            "cards": identifiers,
            "automatic": automatic,
        }),
    )
}

/// The owner's, or an approver's, one step from a proposal to cards. Accepting
/// the proposal that was already accepted changes nothing.
pub fn accept(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    proposal_id: i64,
) -> Result<Proposal, StoreError> {
    let (project, idea) = ideas::resolve(tx, project_key, number)?;
    ideas::check_approver(tx, actor, project.id)?;
    let proposal = idea_planning::current_proposal(tx, project_key, number)?
        .filter(|p| p.id == proposal_id)
        .ok_or_else(|| conflict("this is not the current proposal of the idea"))?;
    if proposal.accepted.is_some() {
        return Ok(proposal);
    }
    if idea.stage != Stage::BreakdownProposed {
        return Err(conflict(format!(
            "an idea in the stage {} has no proposal to accept",
            idea.stage.as_str()
        )));
    }
    if proposal.idea_version != idea.version {
        return Err(conflict("the idea was edited after this proposal was made"));
    }
    let detail = ideas::get_idea(tx, project_key, number)?;
    // Again, since the cards of the project may have changed since it passed.
    let problems = check(tx, now, actor, &project, &detail, &proposal.breakdown)?;
    if !problems.is_empty() {
        return Err(conflict(format!(
            "the proposal does not pass the check: {}",
            problems.join("; ")
        )));
    }
    deliver(tx, now, actor, &project, &detail, &proposal, false)?;
    idea_planning::current_proposal(tx, project_key, number)?
        .ok_or_else(|| projects::not_found("proposal"))
}

/// The cards made from the idea, oldest first.
pub fn cards(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<Vec<IdeaCard>, StoreError> {
    let (project, idea) = ideas::resolve(conn, project_key, number)?;
    let mut stmt = conn.prepare(
        "SELECT c.issue_id, i.number, c.task_key, c.idea_version
         FROM idea_card c JOIN issue i ON i.id = c.issue_id
         WHERE c.idea_id = ?1 ORDER BY i.number",
    )?;
    let mut requirements = conn.prepare(
        "SELECT requirement_id FROM idea_card_requirement WHERE issue_id = ?1
         ORDER BY requirement_id",
    )?;
    let mut rows = stmt.query([idea.id])?;
    let mut cards = Vec::new();
    while let Some(row) = rows.next()? {
        let issue_id: i64 = row.get(0)?;
        cards.push(IdeaCard {
            issue: format!("{}-{}", project.key, row.get::<_, i64>(1)?),
            task: row.get(2)?,
            idea_version: row.get(3)?,
            requirements: requirements
                .query_map([issue_id], |r| r.get(0))?
                .collect::<Result<_, _>>()?,
        });
    }
    Ok(cards)
}
