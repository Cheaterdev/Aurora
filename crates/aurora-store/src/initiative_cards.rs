//! Turns every initiative, and with it every idea, into a top card. The
//! initiative and what hangs on it stay as they are; the card gets the text,
//! the issues as subtasks, the documents and the links. An idea's proposal that
//! waits for approval becomes subtasks of a card in the proposal state; its
//! discovery reports and evaluations become comments. `initiative_card`
//! remembers what was made, so running it again adds only what is new.
//!
//! Every event written here is marked as imported: a moved card must not start
//! runs, rules or workflows. Rows are written directly because the ordinary
//! functions refuse some states that already exist, such as work under an idea.

use std::collections::HashMap;
use std::fmt::Write as _;

use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};

use crate::StoreError;
use crate::auth::{Principal, Role, Scope};
use crate::comments::MAX_BODY_CHARS;
use crate::idea_discovery::Report;
use crate::idea_evaluation::Outcome;
use crate::idea_planning::{Breakdown, Size};
use crate::idea_state;
use crate::ideas::Stage;
use crate::issues::{self, MAX_DEPTH, MAX_DESCRIPTION_CHARS};
use crate::projects::{self, ImportedOrigin, StateType, emit_as};

struct Initiative {
    id: i64,
    project_id: i64,
    project: String,
    name: String,
    description: String,
    status: String,
    stage: String,
    target_date: Option<String>,
    complete: bool,
    created: i64,
    updated: i64,
}

/// What the initiative's idea adds, if it was one.
struct IdeaRecord {
    id: i64,
    title: Option<String>,
    /// The newest proposal, while it waits for approval.
    proposal: Option<OpenProposal>,
}

struct OpenProposal {
    breakdown: Breakdown,
    problems: Vec<String>,
    author: i64,
    created: i64,
}

/// Returns how many cards were made.
pub fn convert(tx: &Transaction<'_>) -> Result<usize, StoreError> {
    let _origin = ImportedOrigin::enter();
    let now = crate::now_millis();
    let initiatives = tx
        .prepare(
            "SELECT n.id, n.project_id, p.key, n.name, n.description, n.status, n.stage,
                    n.target_date,
                    EXISTS (SELECT 1 FROM issue i JOIN \"column\" c ON c.id = i.column_id
                            WHERE i.initiative_id = n.id AND i.archived = 0
                              AND c.state_type = 'completed')
                    AND NOT EXISTS (SELECT 1 FROM issue i JOIN \"column\" c ON c.id = i.column_id
                            WHERE i.initiative_id = n.id AND i.archived = 0
                              AND c.state_type NOT IN ('completed', 'canceled')),
                    n.created, n.updated
             FROM initiative n JOIN project p ON p.id = n.project_id
             WHERE n.id NOT IN (SELECT initiative_id FROM initiative_card)
             ORDER BY n.id",
        )?
        .query_map([], |r| {
            Ok(Initiative {
                id: r.get(0)?,
                project_id: r.get(1)?,
                project: r.get(2)?,
                name: r.get(3)?,
                description: r.get(4)?,
                status: r.get(5)?,
                stage: r.get(6)?,
                target_date: r.get(7)?,
                complete: r.get(8)?,
                created: r.get(9)?,
                updated: r.get(10)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut made = Vec::new();
    for initiative in &initiatives {
        let idea = idea_record(tx, initiative)?;
        let card = create(tx, now, initiative, idea.as_ref())?;
        adopt(tx, now, initiative, card)?;
        if let Some(idea) = &idea {
            history(tx, now, initiative, card, idea)?;
        }
        documents(tx, now, initiative, card)?;
        made.push(initiative.id);
    }
    // After the loop, when both ends of every link have their card.
    links(tx, now, &made)?;
    Ok(made.len())
}

fn owner(tx: &Transaction<'_>) -> Result<Principal, StoreError> {
    let user_id = tx.query_row(
        "SELECT id FROM user WHERE kind = 'human' ORDER BY role <> 'owner', id LIMIT 1",
        [],
        |r| r.get(0),
    )?;
    Ok(Principal {
        user_id,
        role: Role::Owner,
        scope: Scope::Write,
    })
}

fn idea_record(tx: &Transaction<'_>, old: &Initiative) -> Result<Option<IdeaRecord>, StoreError> {
    let found: Option<(i64, Option<String>, String)> = tx
        .query_row(
            "SELECT id, title, stage FROM idea_record WHERE initiative_id = ?1",
            [old.id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((id, title, stage)) = found else {
        return Ok(None);
    };
    let mut proposal = None;
    if stage == Stage::BreakdownProposed.as_str() {
        let newest: Option<(String, String, i64, i64, Option<i64>)> = tx
            .query_row(
                "SELECT breakdown_json, problems_json, created_by, created, accepted
                 FROM idea_proposal WHERE idea_id = ?1 ORDER BY id DESC LIMIT 1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        if let Some((breakdown, problems, author, created, None)) = newest {
            proposal = Some(OpenProposal {
                breakdown: serde_json::from_str(&breakdown)?,
                problems: serde_json::from_str(&problems)?,
                author,
                created,
            });
        }
    }
    Ok(Some(IdeaRecord {
        id,
        title,
        proposal,
    }))
}

/// Whether work of the initiative is being done or planned into a cycle.
/// Nothing under a held card can be, so such a card is past being one.
fn under_way(tx: &Transaction<'_>, old: &Initiative) -> Result<bool, StoreError> {
    Ok(tx.query_row(
        "WITH RECURSIVE down (id) AS (
             SELECT id FROM issue WHERE initiative_id = ?1 AND archived = 0
             UNION SELECT i.id FROM issue i JOIN down ON i.parent_id = down.id
         )
         SELECT EXISTS (
             SELECT 1 FROM down JOIN issue i ON i.id = down.id
             JOIN \"column\" c ON c.id = i.column_id
             WHERE c.state_type = 'started'
                OR EXISTS (SELECT 1 FROM run r WHERE r.issue_id = i.id
                           AND r.status IN ('starting', 'running') AND r.question_id IS NULL)
                OR EXISTS (SELECT 1 FROM cycle_card m JOIN cycle y ON y.id = m.cycle_id
                           WHERE m.issue_id = i.id AND y.state <> 'closed'))",
        [old.id],
        |r| r.get(0),
    )?)
}

/// Whether the card is to wait for approval of the idea's open proposal.
fn awaits_approval(
    tx: &Transaction<'_>,
    old: &Initiative,
    idea: Option<&IdeaRecord>,
) -> Result<bool, StoreError> {
    Ok(idea.is_some_and(|idea| idea.proposal.is_some())
        && old.status != "canceled"
        && old.status != "completed"
        && !under_way(tx, old)?)
}

fn column(
    tx: &Transaction<'_>,
    now: i64,
    old: &Initiative,
    proposal: bool,
) -> Result<i64, StoreError> {
    if proposal {
        return crate::plans::proposal_column(tx, now, &owner(tx)?, &old.project);
    }
    let wanted = if old.status == "canceled" {
        StateType::Canceled
    } else if old.status == "completed" || old.complete {
        StateType::Completed
    } else if old.stage == "proposed" {
        if !under_way(tx, old)? {
            return crate::plans::idea_column(tx, now, &owner(tx)?, &old.project);
        }
        StateType::Backlog
    } else if old.status == "active" {
        StateType::Started
    } else {
        StateType::Backlog
    };
    column_for(tx, old, wanted)
}

fn column_for(
    tx: &Transaction<'_>,
    old: &Initiative,
    wanted: StateType,
) -> Result<i64, StoreError> {
    let columns = projects::list_columns(tx, &old.project)?;
    [wanted, StateType::Backlog, StateType::Unstarted]
        .iter()
        .find_map(|state| columns.iter().find(|c| c.state_type == *state))
        .or_else(|| columns.first())
        .map(|c| c.id)
        .ok_or_else(|| projects::invalid(format!("project {} has no column", old.project)))
}

fn issue_type(tx: &Transaction<'_>, now: i64, old: &Initiative) -> Result<i64, StoreError> {
    let first = tx
        .query_row(
            "SELECT id FROM issue_type WHERE project_id = ?1 ORDER BY id LIMIT 1",
            [old.project_id],
            |r| r.get(0),
        )
        .optional()?;
    match first {
        Some(id) => Ok(id),
        None => Ok(projects::create_issue_type(tx, now, &owner(tx)?, &old.project, "Task")?.id),
    }
}

/// The initiative's text with what a card has no field for.
fn description(tx: &Transaction<'_>, old: &Initiative) -> Result<String, StoreError> {
    let mut text = old.description.clone();
    let requirements = tx
        .prepare(
            "SELECT text, kind, status FROM initiative_requirement
             WHERE initiative_id = ?1 ORDER BY position, id",
        )?
        .query_map([old.id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut extra = String::new();
    if !requirements.is_empty() {
        extra.push_str("## Requirements\n\n");
        for (line, kind, status) in requirements {
            let mark = if status == "open" { ' ' } else { 'x' };
            // Writing to a String cannot fail.
            let _ = writeln!(extra, "- [{mark}] {line} ({kind}, {status})");
        }
    }
    if let Some(date) = &old.target_date {
        let _ = writeln!(extra, "\nTarget date: {date}");
    }
    if old.status == "paused" {
        extra.push_str("\nThis was paused.\n");
    }
    if !extra.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(extra.trim());
    }
    Ok(text)
}

/// The top card. A text too long for a card is cut, and the rest is said in
/// comments.
fn create(
    tx: &Transaction<'_>,
    now: i64,
    old: &Initiative,
    idea: Option<&IdeaRecord>,
) -> Result<i64, StoreError> {
    let column_id = column(tx, now, old, awaits_approval(tx, old, idea)?)?;
    let text = description(tx, old)?;
    let mut chars = text.chars();
    let kept: String = chars.by_ref().take(MAX_DESCRIPTION_CHARS).collect();
    let rest: String = chars.collect();
    let id = insert(
        tx,
        now,
        old,
        column_id,
        (&old.name, &kept),
        (old.created, old.updated),
    )?;
    tx.execute(
        "INSERT INTO initiative_card (initiative_id, issue_id) VALUES (?1, ?2)",
        [old.id, id],
    )?;
    if !rest.is_empty() {
        let body = format!("The rest of the description, too long for the card:\n\n{rest}");
        comment(tx, now, old, id, (owner(tx)?.user_id, now), &body)?;
    }
    Ok(id)
}

fn insert(
    tx: &Transaction<'_>,
    now: i64,
    old: &Initiative,
    column_id: i64,
    (title, description): (&str, &str),
    (created, updated): (i64, i64),
) -> Result<i64, StoreError> {
    let type_id = issue_type(tx, now, old)?;
    let number: i64 = tx.query_row(
        "SELECT next_issue_number FROM project WHERE id = ?1",
        [old.project_id],
        |r| r.get(0),
    )?;
    tx.execute(
        "UPDATE project SET next_issue_number = ?1 WHERE id = ?2",
        [number + 1, old.project_id],
    )?;
    tx.execute(
        "INSERT INTO issue (project_id, number, type_id, column_id, title, description,
                            position, created, updated)
         SELECT ?1, ?2, ?3, ?4, ?5, ?6, COALESCE(MAX(position), 0) + 1024, ?7, ?8
         FROM issue WHERE column_id = ?4",
        params![
            old.project_id,
            number,
            type_id,
            column_id,
            title,
            description,
            created,
            updated
        ],
    )?;
    let id = tx.last_insert_rowid();
    emit(
        tx,
        now,
        old.project_id,
        ("issue", id),
        "issue.created",
        &json!({
            "number": number,
            "identifier": format!("{}-{number}", old.project),
            "title": title,
            "type_id": type_id,
            "column_id": column_id,
            "parent": null,
            "assignee_id": null,
            "context_id": null,
            "initiative": null,
            "priority": null,
            "labels": [],
        }),
    )?;
    Ok(id)
}

fn emit(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    entity: (&str, i64),
    kind: &str,
    payload: &Value,
) -> Result<(), StoreError> {
    emit_as(
        tx,
        now,
        None,
        Some(project_id),
        entity.0,
        entity.1,
        kind,
        payload,
    )
}

/// Writes `body` on the card, in as many comments as it needs. Names in it
/// mention nobody.
fn comment(
    tx: &Transaction<'_>,
    now: i64,
    old: &Initiative,
    card: i64,
    (author, written): (i64, i64),
    body: &str,
) -> Result<(), StoreError> {
    let (name, kind): (String, String) =
        tx.query_row("SELECT name, kind FROM user WHERE id = ?1", [author], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    let chars: Vec<char> = body.trim().chars().collect();
    for part in chars.chunks(MAX_BODY_CHARS) {
        let part: String = part.iter().collect();
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        tx.execute(
            "INSERT INTO comment (issue_id, author_id, body, created) VALUES (?1, ?2, ?3, ?4)",
            params![card, author, part, written],
        )?;
        let comment_id = tx.last_insert_rowid();
        emit_as(
            tx,
            now,
            Some(author),
            Some(old.project_id),
            "issue",
            card,
            "comment.created",
            &json!({
                "comment_id": comment_id,
                "parent": null,
                "author": { "id": author, "name": name, "kind": kind },
                "mentions": [],
            }),
        )?;
    }
    Ok(())
}

/// The idea's other title, its discovery reports, its evaluations and its open
/// proposal.
fn history(
    tx: &Transaction<'_>,
    now: i64,
    old: &Initiative,
    card: i64,
    idea: &IdeaRecord,
) -> Result<(), StoreError> {
    if let Some(title) = idea.title.as_deref().filter(|title| *title != old.name) {
        let body = format!("The idea's title: {title}");
        comment(tx, now, old, card, (owner(tx)?.user_id, now), &body)?;
    }
    for (author, written, body) in discoveries(tx, idea.id)? {
        comment(tx, now, old, card, (author, written), &body)?;
    }
    for (author, written, body) in evaluations(tx, idea.id)? {
        comment(tx, now, old, card, (author, written), &body)?;
    }
    if let Some(proposal) = &idea.proposal {
        let held = awaits_approval(tx, old, Some(idea))?;
        if held {
            tasks(tx, now, old, card, &proposal.breakdown)?;
        }
        let body = proposal_text(&old.project, proposal, !held);
        if !body.is_empty() {
            let by = (proposal.author, proposal.created);
            comment(tx, now, old, card, by, &body)?;
        }
    }
    Ok(())
}

fn list(body: &mut String, heading: &str, items: &[String]) {
    if items.is_empty() {
        return;
    }
    // Writing to a String cannot fail.
    let _ = write!(body, "\n\n{heading}:");
    for item in items {
        let _ = write!(body, "\n- {item}");
    }
}

fn size_word(size: Size) -> &'static str {
    match size {
        Size::Small => "small",
        Size::Medium => "medium",
        Size::Large => "large",
    }
}

/// `(author, time, text)` of every discovery report of the idea, oldest first.
fn discoveries(tx: &Transaction<'_>, idea: i64) -> Result<Vec<(i64, i64, String)>, StoreError> {
    let rows = tx
        .prepare(
            "SELECT created_by, created, report_json FROM idea_discovery
             WHERE idea_id = ?1 ORDER BY id",
        )?
        .query_map([idea], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get::<_, String>(2)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(author, written, json)| {
            let report: Report = serde_json::from_str(&json)?;
            let mut body = format!(
                "Discovery report\n\nWhat exists: {}\n\nFeasibility: {}\n\nSize: {}",
                report.existing,
                report.feasibility,
                size_word(report.size)
            );
            list(&mut body, "Dependencies", &report.dependencies);
            list(&mut body, "Alternatives", &report.alternatives);
            list(&mut body, "Risks", &report.risks);
            list(&mut body, "Open questions", &report.open_questions);
            Ok((author, written, body))
        })
        .collect()
}

fn evaluations(tx: &Transaction<'_>, idea: i64) -> Result<Vec<(i64, i64, String)>, StoreError> {
    let rows = tx
        .prepare(
            "SELECT created_by, created, note, outcomes_json, confirmed IS NOT NULL
             FROM idea_evaluation WHERE idea_id = ?1 ORDER BY id",
        )?
        .query_map([idea], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, bool>(4)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut all = Vec::new();
    for (author, written, note, outcomes, confirmed) in rows {
        let mut body = String::from("Evaluation");
        if !confirmed {
            body.push_str(" (not confirmed)");
        }
        let _ = write!(body, "\n\n{note}");
        let mut lines = Vec::new();
        for outcome in serde_json::from_str::<Vec<Outcome>>(&outcomes)? {
            let requirement: Option<String> = tx
                .query_row(
                    "SELECT text FROM initiative_requirement WHERE id = ?1",
                    [outcome.requirement_id],
                    |r| r.get(0),
                )
                .optional()?;
            let mut line = format!(
                "{}: {}",
                requirement.as_deref().unwrap_or("A removed requirement"),
                outcome.verdict.as_str().replace('_', " ")
            );
            if !outcome.remark.is_empty() {
                let _ = write!(line, " ({})", outcome.remark);
            }
            lines.push(line);
        }
        list(&mut body, "Requirements", &lines);
        all.push((author, written, body));
    }
    Ok(all)
}

/// What of a proposal no subtask says; with `all`, the new tasks too. Empty
/// when there is nothing to say.
fn proposal_text(project: &str, proposal: &OpenProposal, all: bool) -> String {
    let breakdown = &proposal.breakdown;
    let mut body = String::new();
    if all {
        let tasks: Vec<String> = breakdown
            .tasks
            .iter()
            .map(|t| format!("{}: {} Done when: {}", t.title, t.goal, t.done_when))
            .collect();
        list(&mut body, "Proposed tasks", &tasks);
    }
    let changes: Vec<String> = breakdown
        .changes
        .iter()
        .map(|c| {
            let title = c.title.as_deref().map(|t| format!(" \"{t}\""));
            format!(
                "{project}-{}{}: {} Done when: {}",
                c.card,
                title.unwrap_or_default(),
                c.goal,
                c.done_when
            )
        })
        .collect();
    list(&mut body, "Proposed changes to cards", &changes);
    let removals: Vec<String> = breakdown
        .removals
        .iter()
        .map(|r| format!("{project}-{}: {}", r.card, r.reason))
        .collect();
    list(&mut body, "Cards proposed for removal", &removals);
    list(&mut body, "Problems found", &proposal.problems);
    if body.is_empty() {
        return body;
    }
    format!("From the proposal that waited for approval:{body}")
}

/// The proposed tasks as subtasks of the card, which holds them until a person
/// approves it.
fn tasks(
    tx: &Transaction<'_>,
    now: i64,
    old: &Initiative,
    card: i64,
    breakdown: &Breakdown,
) -> Result<(), StoreError> {
    let column = column_for(tx, old, StateType::Backlog)?;
    let mut made = HashMap::new();
    for task in &breakdown.tasks {
        let mut text = format!(
            "{}\n\nDone when: {}\n\nSize: {}",
            task.goal,
            task.done_when,
            size_word(task.size)
        );
        if !task.team.is_empty() {
            let _ = write!(text, "\nProposed for: {}", task.team);
        }
        let text: String = text.chars().take(MAX_DESCRIPTION_CHARS).collect();
        let id = insert(tx, now, old, column, (&task.title, &text), (now, now))?;
        set_parent(tx, now, old.project_id, id, card)?;
        made.insert(task.key.as_str(), id);
    }
    for task in &breakdown.tasks {
        let Some(&blocked) = made.get(task.key.as_str()) else {
            continue;
        };
        for wanted in &task.depends_on {
            let blocker = match made.get(wanted.as_str()) {
                Some(&id) => Some(id),
                None => numbered(tx, old, wanted)?,
            };
            if let Some(blocker) = blocker
                && blocker != blocked
                && !blocks(tx, blocked, blocker)?
            {
                link(tx, now, old.project_id, "blocks", blocker, blocked)?;
            }
        }
    }
    Ok(())
}

/// The card of the initiative's project written as `KEY-n`.
fn numbered(tx: &Transaction<'_>, old: &Initiative, text: &str) -> Result<Option<i64>, StoreError> {
    let number = text
        .rsplit_once('-')
        .filter(|(key, _)| *key == old.project)
        .and_then(|(_, number)| number.parse::<i64>().ok());
    let Some(number) = number else {
        return Ok(None);
    };
    Ok(tx
        .query_row(
            "SELECT id FROM issue WHERE project_id = ?1 AND number = ?2",
            [old.project_id, number],
            |r| r.get(0),
        )
        .optional()?)
}

/// Makes `child` a subtask of `parent` unless it has a parent already, or the
/// tree would turn into a circle or grow too deep. Returns whether it did.
fn set_parent(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    child: i64,
    parent: i64,
) -> Result<bool, StoreError> {
    let refused: bool = tx.query_row(
        "WITH RECURSIVE up (id) AS (
             SELECT ?2 UNION SELECT i.parent_id FROM issue i JOIN up ON i.id = up.id
             WHERE i.parent_id IS NOT NULL)
         SELECT EXISTS (SELECT 1 FROM up WHERE id = ?1)
             OR (SELECT parent_id IS NOT NULL FROM issue WHERE id = ?1)",
        [child, parent],
        |r| r.get(0),
    )?;
    if refused || issues::level_of(tx, parent)? + issues::height_of(tx, child)? > MAX_DEPTH {
        return Ok(false);
    }
    tx.execute(
        "UPDATE issue SET parent_id = ?1 WHERE id = ?2",
        [parent, child],
    )?;
    let number: i64 = tx.query_row("SELECT number FROM issue WHERE id = ?1", [parent], |r| {
        r.get(0)
    })?;
    emit(
        tx,
        now,
        project_id,
        ("issue", child),
        "issue.updated",
        &json!({ "changes": { "parent": { "from": null, "to": number } } }),
    )?;
    Ok(true)
}

/// Puts the initiative's issues under its card. One that already belongs to a
/// tree outside the initiative, or does not fit, is linked to the card instead.
fn adopt(tx: &Transaction<'_>, now: i64, old: &Initiative, card: i64) -> Result<(), StoreError> {
    let members = tx
        .prepare(
            "SELECT i.id, p.id IS NOT NULL, p.initiative_id IS ?1
             FROM issue i LEFT JOIN issue p ON p.id = i.parent_id
             WHERE i.initiative_id = ?1 ORDER BY i.number",
        )?
        .query_map([old.id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, bool>(1)?,
                r.get::<_, bool>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (member, has_parent, parent_is_member) in members {
        // It comes along under its parent.
        if has_parent && parent_is_member {
            continue;
        }
        if !set_parent(tx, now, old.project_id, member, card)? {
            link(tx, now, old.project_id, "relates", card, member)?;
        }
    }
    Ok(())
}

fn documents(
    tx: &Transaction<'_>,
    now: i64,
    old: &Initiative,
    card: i64,
) -> Result<(), StoreError> {
    let links = tx
        .prepare(
            "SELECT document_id, created, created_by FROM document_link
             WHERE initiative_id = ?1 ORDER BY id",
        )?
        .query_map([old.id], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let number: i64 = tx.query_row("SELECT number FROM issue WHERE id = ?1", [card], |r| {
        r.get(0)
    })?;
    for (document, created, created_by) in links {
        tx.execute(
            "INSERT INTO document_link (document_id, issue_id, created, created_by)
             VALUES (?1, ?2, ?3, ?4)",
            params![document, card, created, created_by],
        )?;
        let link_id = tx.last_insert_rowid();
        emit(
            tx,
            now,
            old.project_id,
            ("document", document),
            "document.link_added",
            &json!({ "link_id": link_id, "target": { "kind": "issue", "number": number } }),
        )?;
    }
    Ok(())
}

/// Adds a link between two cards, if it is not there. `blocks` goes from the
/// blocker; `relates` is stored once, lower id first.
fn link(
    tx: &Transaction<'_>,
    now: i64,
    project_id: i64,
    kind: &str,
    mut from: i64,
    mut to: i64,
) -> Result<(), StoreError> {
    if kind == "relates" && from > to {
        std::mem::swap(&mut from, &mut to);
    }
    let added = tx.execute(
        "INSERT OR IGNORE INTO issue_link (from_issue_id, to_issue_id, kind, created)
         VALUES (?1, ?2, ?3, ?4)",
        params![from, to, kind, now],
    )?;
    if added == 0 {
        return Ok(());
    }
    let link_id = tx.last_insert_rowid();
    let end = |id: i64| {
        tx.query_row(
            "SELECT i.number, p.key FROM issue i JOIN project p ON p.id = i.project_id
             WHERE i.id = ?1",
            [id],
            |r| {
                let (number, key): (i64, String) = (r.get(0)?, r.get(1)?);
                Ok(json!({ "number": number, "identifier": format!("{key}-{number}") }))
            },
        )
    };
    emit(
        tx,
        now,
        project_id,
        ("issue", from),
        "link.added",
        &json!({ "link_id": link_id, "kind": kind, "from": end(from)?, "to": end(to)? }),
    )
}

/// `depends_on` becomes "waits for" and `part_of` a subtask; where that cannot
/// be done, and for the other kinds, the cards are related. Links to a card
/// made by an earlier run are included.
fn links(tx: &Transaction<'_>, now: i64, made: &[i64]) -> Result<(), StoreError> {
    let old = tx
        .prepare(
            "SELECT l.kind, l.from_initiative, l.to_initiative, f.issue_id, t.issue_id,
                    n.project_id
             FROM initiative_link l
             JOIN initiative_card f ON f.initiative_id = l.from_initiative
             JOIN initiative_card t ON t.initiative_id = l.to_initiative
             JOIN initiative n ON n.id = l.from_initiative
             ORDER BY l.id",
        )?
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                [r.get::<_, i64>(1)?, r.get::<_, i64>(2)?],
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for (kind, ends, from, to, project_id) in old {
        if !ends.iter().any(|end| made.contains(end)) {
            continue;
        }
        match kind.as_str() {
            // Work under way does not go under a held card.
            "part_of"
                if !(idea_state::refusal(tx, to)?.is_some()
                    && idea_state::busy(tx, from, false)?.is_some())
                    && set_parent(tx, now, project_id, from, to)? => {}
            "depends_on" if !blocks(tx, from, to)? => {
                link(tx, now, project_id, "blocks", to, from)?;
            }
            _ => link(tx, now, project_id, "relates", from, to)?,
        }
    }
    Ok(())
}

/// Whether `from` already holds `to` up, directly or through other cards.
fn blocks(tx: &Transaction<'_>, from: i64, to: i64) -> Result<bool, StoreError> {
    Ok(tx.query_row(
        "WITH RECURSIVE after (id) AS (
             SELECT ?1 UNION SELECT l.to_issue_id FROM issue_link l
             JOIN after ON after.id = l.from_issue_id WHERE l.kind = 'blocks')
         SELECT EXISTS (SELECT 1 FROM after WHERE id = ?2)",
        [from, to],
        |r| r.get(0),
    )?)
}
