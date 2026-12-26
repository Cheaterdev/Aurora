//! From a proposed breakdown to cards: the check a proposal has to pass, and
//! accepting it, which makes the cards under a new initiative.
//!
//! A proposal passes when every must requirement is covered by a task, every
//! task covers a requirement and names a team that can take it, the dependencies form no cycle, no task repeats
//! the title of another task or of an unfinished card, and every card the tasks
//! would make or change passes the project's readiness checks (while its intake
//! gate is on). Dependencies may name cards of the project, so the cycle check
//! also follows the blocking links between the cards a breakdown names.

use std::collections::{BTreeMap, HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::json;

use crate::StoreError;
use crate::auth::Principal;
use crate::idea_planning::{self, Breakdown, CardChange, Proposal, Size, Task};
use crate::idea_tracing::{self, CoveringTask, TaskState};
use crate::ideas::{self, IdeaDetail, RequirementKind, Stage};
use crate::issues::{self, IssuePatch, NewIssue};
use crate::links::{self, LinkKind};
use crate::projects::{self, Project, conflict};
use crate::{intake, removal, teams};

const SIZE_LABEL_COLOR: &str = "#8a8f98";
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

/// A task of the breakdown, or a card of the project by its number.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Node<'a> {
    Task(&'a str),
    Card(i64),
}

/// Each node and what it waits on.
type Waiting<'a> = HashMap<Node<'a>, HashSet<Node<'a>>>;

/// What waits on what under the breakdown: its tasks' dependencies, those it
/// adds to its changed cards, and the blocking links there are between the
/// cards it names. Returns that and the ids of those cards by number.
fn dependencies<'a>(
    conn: &Connection,
    project: &Project,
    breakdown: &'a Breakdown,
) -> Result<(Waiting<'a>, BTreeMap<i64, i64>), StoreError> {
    let keys: HashSet<&str> = breakdown.tasks.iter().map(|t| t.key.as_str()).collect();
    let mut cards = BTreeMap::new();
    let mut node = |name: &'a String| -> Result<Node<'a>, StoreError> {
        if keys.contains(name.as_str()) {
            return Ok(Node::Task(name.as_str()));
        }
        let (id, number) = idea_planning::dependency_card(conn, project, name)?;
        cards.insert(number, id);
        Ok(Node::Card(number))
    };
    let mut waiting = Waiting::new();
    for task in &breakdown.tasks {
        let on = task.depends_on.iter().map(&mut node);
        waiting.insert(Node::Task(&task.key), on.collect::<Result<_, _>>()?);
    }
    let mut changed = Vec::new();
    for change in breakdown
        .changes
        .iter()
        .filter(|c| !c.depends_on.is_empty())
    {
        let on: HashSet<Node<'a>> = change
            .depends_on
            .iter()
            .map(&mut node)
            .collect::<Result<_, _>>()?;
        changed.push((change.card, on));
    }
    for (number, on) in changed {
        let name = format!("{}-{number}", project.key);
        cards.insert(
            number,
            idea_planning::dependency_card(conn, project, &name)?.0,
        );
        waiting.entry(Node::Card(number)).or_default().extend(on);
    }
    for (&number, &id) in &cards {
        let blocked = links::blocks_all(conn, id)?;
        for (&other, other_id) in &cards {
            if blocked.contains(other_id) {
                waiting
                    .entry(Node::Card(other))
                    .or_default()
                    .insert(Node::Card(number));
            }
        }
    }
    Ok((waiting, cards))
}

/// The tasks and cards that wait on each other under the breakdown: tasks in
/// breakdown order, then cards by number.
fn in_cycle<'a>(
    conn: &Connection,
    project: &Project,
    breakdown: &'a Breakdown,
) -> Result<Vec<Node<'a>>, StoreError> {
    let (mut waiting, _) = dependencies(conn, project, breakdown)?;
    // Take away what can be done, then what nothing left waits for.
    loop {
        let free: Vec<Node<'a>> = waiting
            .iter()
            .filter(|(key, on)| {
                on.iter().all(|k| !waiting.contains_key(k))
                    || !waiting.values().any(|other| other.contains(*key))
            })
            .map(|(key, _)| key.clone())
            .collect();
        if free.is_empty() {
            break;
        }
        for key in free {
            waiting.remove(&key);
        }
    }
    let mut left: Vec<Node<'a>> = waiting.into_keys().collect();
    let order = |n: &Node<'a>| match n {
        Node::Task(key) => (0, breakdown.tasks.iter().position(|t| t.key == *key), 0),
        Node::Card(number) => (1, None, *number),
    };
    left.sort_by_key(order);
    Ok(left)
}

fn cycle_problem(project: &Project, cycle: &[Node<'_>]) -> String {
    let tasks: Vec<&str> = cycle
        .iter()
        .filter_map(|n| match n {
            Node::Task(key) => Some(*key),
            Node::Card(_) => None,
        })
        .collect();
    let cards: Vec<String> = cycle
        .iter()
        .filter_map(|n| match n {
            Node::Card(number) => Some(format!("{}-{number}", project.key)),
            Node::Task(_) => None,
        })
        .collect();
    let mut through = Vec::new();
    if !tasks.is_empty() {
        through.push(format!("the tasks {}", tasks.join(", ")));
    }
    if !cards.is_empty() {
        through.push(format!("the cards {}", cards.join(", ")));
    }
    format!(
        "the dependencies form a cycle through {}",
        through.join(" and ")
    )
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

/// Why a card of the project cannot be given to who `name` names.
pub(crate) enum NoTeam {
    Unnamed,
    Unknown,
    Unavailable,
}

/// The assignee a task's `team` stands for: a team, or a person's own team. An
/// agent team has to be on and allowed to work on the project.
pub(crate) fn team_for(
    conn: &Connection,
    project: &Project,
    name: &str,
) -> Result<Result<i64, NoTeam>, StoreError> {
    let name = name.trim();
    if name.is_empty() {
        return Ok(Err(NoTeam::Unnamed));
    }
    let named: Option<i64> = conn
        .query_row(
            "SELECT id FROM user WHERE name = ?1 COLLATE NOCASE AND disabled = 0
               AND (kind = 'human' OR id IN (SELECT user_id FROM agent)
                    OR id IN (SELECT user_id FROM human_team WHERE removed IS NULL))",
            [name],
            |r| r.get(0),
        )
        .optional()?;
    let Some(named) = named else {
        return Ok(Err(NoTeam::Unknown));
    };
    let holder = teams::assignee_for(conn, named)?;
    let unavailable = conn
        .query_row(
            "SELECT 1 FROM agent a WHERE a.user_id = ?1
               AND (a.enabled = 0 OR NOT EXISTS (SELECT 1 FROM agent_project p
                    WHERE p.agent_id = a.id AND p.project_id = ?2))",
            [holder, project.id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    Ok(if unavailable {
        Err(NoTeam::Unavailable)
    } else {
        Ok(holder)
    })
}

/// The teams a task of the project can be given to.
pub(crate) fn teams_for(
    conn: &Connection,
    project: &Project,
) -> Result<Vec<teams::Team>, StoreError> {
    let mut found = Vec::new();
    for team in teams::list(conn)? {
        if team_for(conn, project, &team.name)?.is_ok() {
            found.push(team);
        }
    }
    Ok(found)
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
    let existing = idea_tracing::cards_of(tx, idea.idea.id)?;
    let removed = |number: i64| breakdown.removals.iter().any(|r| r.card == number);
    // Whether a card there is already stays in the plan under this proposal.
    let stays = |t: &CoveringTask| t.state != TaskState::OutOfPlan && !removed(t.number);
    let changed = breakdown.changes.iter().map(|c| c.card);
    for number in changed.chain(breakdown.removals.iter().map(|r| r.card)) {
        if existing
            .iter()
            .any(|(_, t)| t.number == number && t.state != TaskState::Open)
        {
            problems.push(format!(
                "card {}-{number} is not open, so it cannot be changed or removed",
                project.key
            ));
        }
    }
    for requirement in &idea.requirements {
        let named = breakdown.coverage.iter().any(|c| {
            c.requirement_id == requirement.id
                && c.tasks.iter().any(|key| {
                    existing
                        .iter()
                        .find(|(_, t)| t.issue == *key)
                        .is_none_or(|(_, t)| stays(t))
                })
        });
        let linked = idea
            .tracing
            .coverage
            .iter()
            .any(|c| c.requirement_id == requirement.id && c.tasks.iter().any(stays));
        if requirement.kind == RequirementKind::Must && !named && !linked {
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
        match team_for(tx, project, &task.team)? {
            Ok(_) => {}
            Err(NoTeam::Unnamed) => problems.push(format!(
                "task {:?} has no team: name the one that does it in `team`",
                task.key
            )),
            Err(NoTeam::Unknown) => problems.push(format!(
                "task {:?} names {:?}, which is no team or person",
                task.key, task.team
            )),
            Err(NoTeam::Unavailable) => problems.push(format!(
                "task {:?} names the team {:?}, which is off or may not work on this project",
                task.key, task.team
            )),
        }
    }
    let cycle = in_cycle(tx, project, breakdown)?;
    if !cycle.is_empty() {
        problems.push(cycle_problem(project, &cycle));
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
    for change in &breakdown.changes {
        rewrite(tx, now, actor, project, idea, change)?;
    }
    let new = breakdown
        .tasks
        .iter()
        .zip(cards)
        .map(|(task, number)| (format!("task {:?}", task.key), number));
    let changed = breakdown
        .changes
        .iter()
        .map(|c| (format!("card {}-{}", project.key, c.card), c.card));
    let mut problems = Vec::new();
    for (name, number) in new.chain(changed) {
        let card = issues::get_issue(tx, &project.key, number)?.issue;
        let Some(readiness) = intake::readiness_of(tx, project.id, card.id, card.column_id)? else {
            break;
        };
        for state in readiness.checks.iter().filter(|c| !c.passed) {
            problems.push(format!(
                "{name} fails the readiness check {}: it needs {}",
                state.check.name(),
                state.requirement
            ));
        }
    }
    Ok(problems)
}

/// The "Task" type of the project, else its first.
pub(crate) fn task_type(conn: &Connection, project: &Project) -> Result<Option<i64>, StoreError> {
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

/// Whether card `from` blocks card `to` directly.
fn blocks(conn: &Connection, project: &Project, from: i64, to: i64) -> Result<bool, StoreError> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM issue_link l
             JOIN issue f ON f.id = l.from_issue_id JOIN issue t ON t.id = l.to_issue_id
             WHERE l.kind = 'blocks' AND f.project_id = ?1 AND f.number = ?2
               AND t.project_id = ?1 AND t.number = ?3",
            [project.id, from, to],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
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
) -> Result<(Option<i64>, Vec<i64>), StoreError> {
    let initiative = Some(ideas::initiative_of(tx, idea.idea.id)?);
    let type_id = task_type(tx, project)?;
    let mut numbers = BTreeMap::new();
    let mut made = Vec::new();
    for task in &breakdown.tasks {
        let new = NewIssue {
            title: task.title.clone(),
            description: Some(description(idea, task, &covered_by(breakdown, &task.key))),
            type_id,
            initiative,
            labels: vec![label(tx, now, actor, project, size_label(task.size))?],
            // None only while the check tries out a task it has already faulted.
            assignee_id: team_for(tx, project, &task.team)?.ok(),
            ..NewIssue::default()
        };
        let card = issues::create_planned(tx, now, actor, &project.key, new)?.issue;
        numbers.insert(task.key.as_str(), card.number);
        made.push((card.id, card.number));
    }
    let (_, existing) = dependencies(tx, project, breakdown)?;
    // Cards there are keep links that were reviewed reviewed; the changed ones
    // with new dependencies are reviewed by the proposal.
    let mut reviewed = Vec::new();
    for (&number, &id) in &existing {
        let depends = breakdown
            .changes
            .iter()
            .any(|c| c.card == number && !c.depends_on.is_empty());
        if depends || intake::links_reviewed(tx, id)? {
            reviewed.push(id);
        }
    }
    let number_of = |name: &String| {
        numbers
            .get(name.as_str())
            .copied()
            .or_else(|| idea_planning::card_number(project, name))
    };
    let waits = breakdown
        .tasks
        .iter()
        .map(|t| (numbers.get(t.key.as_str()).copied(), &t.depends_on))
        .chain(
            breakdown
                .changes
                .iter()
                .map(|c| (Some(c.card), &c.depends_on)),
        );
    for (this, depends_on) in waits {
        for blocker in depends_on {
            let (Some(from), Some(to)) = (number_of(blocker), this) else {
                continue;
            };
            if !blocks(tx, project, from, to)? {
                links::add_link(tx, now, actor, &project.key, from, to, LinkKind::Blocks)?;
            }
        }
    }
    // After the links, since a review is of the links as they are.
    for id in reviewed {
        intake::mark_links_reviewed(tx, now, actor, project.id, id)?;
    }
    for (task, &(id, _)) in breakdown.tasks.iter().zip(&made) {
        let named = |depends_on: &Vec<String>| depends_on.contains(&task.key);
        let linked = !task.depends_on.is_empty()
            || breakdown.tasks.iter().any(|t| named(&t.depends_on))
            || breakdown.changes.iter().any(|c| named(&c.depends_on));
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
    let changed = change_cards(tx, now, actor, project, idea, proposal)?;
    for removal in &breakdown.removals {
        let issue_id = issues::get_issue(tx, &project.key, removal.card)?.issue.id;
        removal::ask(tx, now, actor, project.id, issue_id, &removal.reason)?;
    }
    tx.execute(
        "UPDATE idea_proposal SET accepted = ?1, accepted_by = ?2, initiative_id = ?3
         WHERE id = ?4",
        params![now, actor.user_id, initiative, proposal.id],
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
            "changed": changed,
            "removals_requested": breakdown.removals.iter().map(|r| r.card).collect::<Vec<_>>(),
            "automatic": automatic,
        }),
    )
}

/// Links the cards there are to the requirements the proposal names them for,
/// and rewrites the changed ones. Returns the numbers of the latter.
fn change_cards(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    idea: &IdeaDetail,
    proposal: &Proposal,
) -> Result<Vec<i64>, StoreError> {
    let breakdown = &proposal.breakdown;
    for (issue_id, card) in idea_tracing::cards_of(tx, idea.idea.id)? {
        for requirement in covered_by(breakdown, &card.issue) {
            tx.execute(
                "INSERT OR IGNORE INTO idea_card_requirement (issue_id, requirement_id)
                 VALUES (?1, ?2)",
                [issue_id, requirement],
            )?;
        }
    }
    let mut numbers = Vec::new();
    for change in &breakdown.changes {
        let id = rewrite(tx, now, actor, project, idea, change)?;
        tx.execute(
            "UPDATE idea_card SET idea_version = ?1 WHERE issue_id = ?2",
            [proposal.idea_version, id],
        )?;
        numbers.push(change.card);
    }
    Ok(numbers)
}

/// Gives a changed card its new title and description. Returns its id.
fn rewrite(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    idea: &IdeaDetail,
    change: &CardChange,
) -> Result<i64, StoreError> {
    let card = issues::get_issue(tx, &project.key, change.card)?;
    let requirements: Vec<i64> = card.serves.iter().map(|s| s.requirement_id).collect();
    let task = Task {
        key: String::new(),
        title: change.title.clone().unwrap_or(card.issue.title),
        goal: change.goal.clone(),
        done_when: change.done_when.clone(),
        size: Size::Small,
        team: String::new(),
        depends_on: Vec::new(),
    };
    let patch = IssuePatch {
        title: Some(task.title.clone()),
        description: Some(Some(description(idea, &task, &requirements))),
        ..IssuePatch::default()
    };
    issues::update_issue(tx, now, actor, &project.key, change.card, patch)?;
    Ok(card.issue.id)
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
    // Accepting a proposal approves the version it was made from.
    tx.execute(
        "UPDATE initiative SET approved_version = ?1 WHERE id = ?2",
        [proposal.idea_version, ideas::initiative_of(tx, idea.id)?],
    )?;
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
