//! A **question**: a person mentions a team on a card, or replies to what it
//! wrote there, or a workflow's `ask_team` block asks one. A team that worked on the card answers from its thread on it. A
//! team that did not is **summoned**: it starts from its base, is told it did
//! not do the work, and gives its opinion. Only a team with the right to create
//! cards may also propose tasks.
//!
//! The run that answers only answers. It has a read-only key and no working
//! copy, is not the card's active run, is held by nothing that holds work, sets
//! off no workflow action, and what it says last is posted by Aurora as a reply
//! in the thread of the question. That reply mentions nobody. Proposed tasks
//! are made by Aurora from the answer, given to their team without starting
//! it, and set nothing off either.

use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::StoreError;
use crate::auth::{Principal, Role, Scope};
use crate::issues::{self, NewIssue};
use crate::outcome::MAX_QUESTION_CHARS;
use crate::prompt;
use crate::runs::{self, RunStatus};
use crate::{agents, changes, comments, follow_up, idea_delivery, links, projects, remote_runs};

/// The most of the card's description and of one comment the message repeats.
const MAX_QUOTED_CHARS: usize = 4 * MAX_QUESTION_CHARS;
const THREAD_COMMENTS: i64 = 20;
/// The most tasks one answer makes, and changed files the message lists.
const MAX_PROPOSALS: usize = 5;
const MAX_LISTED_FILES: usize = 50;
const PROPOSE: &str = "PROPOSE";
/// How every answer is to be written: it becomes the comment as it is.
const ANSWER_STYLE: &str = "Answer briefly and directly, with the answer only: no preamble, no \
     retelling of the card or its comments, and nothing about what you changed or did not change. \
     If you do not know or do not remember, say so in a sentence or two.";

/// What the card page says about a team's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerNote {
    pub run_id: i64,
    /// The team had done no work on the card when it was asked.
    pub summoned: bool,
    /// The run continued a saved session.
    pub resumed: bool,
}

/// A run that is still to answer a question.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub run_id: i64,
    pub team: String,
    /// Why no runner has started it, while it is queued.
    pub waiting: Option<String>,
}

/// The questions and answers among a card's comments, by comment id.
#[derive(Debug, Clone, Default)]
pub struct CardQuestions {
    pub answers: HashMap<i64, AnswerNote>,
    pub pending: HashMap<i64, Vec<Pending>>,
}

pub fn on_card(
    conn: &Connection,
    now: i64,
    project: &str,
    number: i64,
) -> Result<CardQuestions, StoreError> {
    let mut found = CardQuestions::default();
    let answers = conn
        .prepare(
            "SELECT c.id, r.id, r.context_resumed FROM comment c
             JOIN issue i ON i.id = c.issue_id JOIN project p ON p.id = i.project_id
             JOIN run r ON r.id = c.answer_run_id
             WHERE p.key = ?1 AND i.number = ?2",
        )?
        .query_map(params![project, number], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<Vec<(i64, i64, bool)>, _>>()?;
    for (comment, run_id, resumed) in answers {
        let note = AnswerNote {
            run_id,
            summoned: is_summons(conn, run_id)?,
            resumed,
        };
        found.answers.insert(comment, note);
    }
    let pending = conn
        .prepare(
            "SELECT r.question_id, r.id, u.name, r.status, a.placement, r.not_before
             FROM run r JOIN issue i ON i.id = r.issue_id JOIN project p ON p.id = i.project_id
             JOIN agent a ON a.id = r.agent_id JOIN user u ON u.id = a.user_id
             WHERE p.key = ?1 AND i.number = ?2 AND r.question_id IS NOT NULL
               AND r.chat_id IS NULL AND r.status IN ('queued', 'starting', 'running')
             ORDER BY r.id",
        )?
        .query_map(params![project, number], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        })?
        .collect::<Result<Vec<(i64, i64, String, RunStatus, String, Option<i64>)>, _>>()?;
    for (comment, run_id, team, status, placement, not_before) in pending {
        let waiting = if status != RunStatus::Queued {
            None
        } else if not_before.is_some_and(|until| until > now) {
            Some("the model provider's usage limit has to reset".to_string())
        } else if placement == agents::PLACEMENT_WORKER {
            Some(remote_runs::wait_reason(conn, now, run_id)?)
        } else {
            Some("the team is busy or the limit of runs is reached".to_string())
        };
        found.pending.entry(comment).or_default().push(Pending {
            run_id,
            team,
            waiting,
        });
    }
    Ok(found)
}

pub fn is_question(conn: &Connection, run_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE id = ?1 AND question_id IS NOT NULL)",
        [run_id],
        |row| row.get(0),
    )?)
}

/// Whether the agent has a run on the card that did some of its work.
pub(crate) fn worked_on(
    conn: &Connection,
    issue_id: i64,
    agent_id: i64,
) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE issue_id = ?1 AND agent_id = ?2
                        AND question_id IS NULL AND started IS NOT NULL)",
        [issue_id, agent_id],
        |row| row.get(0),
    )?)
}

/// Whether the agent was asked about the card before.
pub(crate) fn asked_before(
    conn: &Connection,
    issue_id: i64,
    agent_id: i64,
) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE issue_id = ?1 AND agent_id = ?2
                        AND question_id IS NOT NULL AND chat_id IS NULL)",
        [issue_id, agent_id],
        |row| row.get(0),
    )?)
}

/// Whether the question's run is a summons: its team had done no work on the
/// card when it was asked.
fn is_summons(conn: &Connection, run_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run q WHERE q.id = ?1 AND q.question_id IS NOT NULL
             AND NOT EXISTS (SELECT 1 FROM run w WHERE w.issue_id = q.issue_id
                             AND w.agent_id = q.agent_id AND w.question_id IS NULL
                             AND w.started <= q.created))",
        [run_id],
        |row| row.get(0),
    )?)
}

/// Whether a run of this agent on this card is starting or running. A team's
/// runs on a card share its thread, so they go one at a time.
pub(crate) fn team_busy(
    conn: &Connection,
    issue_id: i64,
    agent_id: i64,
) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE issue_id = ?1 AND agent_id = ?2
                        AND status IN ('starting', 'running'))",
        [issue_id, agent_id],
        |row| row.get(0),
    )?)
}

/// The agent user a reply without a mention of an agent asks: the last agent
/// that wrote in the thread before it.
pub(crate) fn replied_to(conn: &Connection, comment_id: i64) -> Result<Option<i64>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT c.author_id FROM comment r
             JOIN comment c ON c.id = r.parent_id OR c.parent_id = r.parent_id
             JOIN agent a ON a.user_id = c.author_id
             WHERE r.id = ?1 AND c.id < r.id AND c.deleted IS NULL
               AND NOT EXISTS (SELECT 1 FROM comment_mention m
                               JOIN agent ma ON ma.user_id = m.user_id
                               WHERE m.comment_id = r.id)
             ORDER BY c.id DESC LIMIT 1",
            [comment_id],
            |row| row.get(0),
        )
        .optional()?)
}

fn quoted(text: &str) -> String {
    runs::clip(text.trim(), MAX_QUOTED_CHARS)
}

/// What a summoned team is told about the card's change.
fn change_block(conn: &Connection, project: &str, number: i64) -> Result<String, StoreError> {
    let Some(change) = changes::for_issue(conn, project, number)? else {
        return Ok("## The change\nThe card has no recorded change.".to_string());
    };
    let mut text = format!(
        "## The change\n{} ({}). Read it with get_change and get_change_diff.",
        change.identifier,
        change.state.as_str()
    );
    if let Some(revision) = change.revisions.last() {
        text.push_str(&format!("\nNewest revision {}:", revision.revision));
        for file in revision.files.iter().take(MAX_LISTED_FILES) {
            text.push_str(&format!("\n- {file}"));
        }
        if revision.files.len() > MAX_LISTED_FILES || revision.files_cut {
            text.push_str("\n- and more");
        }
    }
    Ok(text)
}

/// The first message of the run of `agent_id` that answers the comment.
pub fn message(tx: &Transaction<'_>, comment_id: i64, agent_id: i64) -> Result<String, StoreError> {
    let (parent, project, number, title, description, project_id, issue_id): (
        i64,
        String,
        i64,
        String,
        Option<String>,
        i64,
        i64,
    ) = tx.query_row(
        "SELECT COALESCE(c.parent_id, c.id), p.key, i.number, i.title, i.description, p.id, i.id
         FROM comment c JOIN issue i ON i.id = c.issue_id JOIN project p ON p.id = i.project_id
         WHERE c.id = ?1",
        [comment_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
                row.get(6)?,
            ))
        },
    )?;
    let summoned = !worked_on(tx, issue_id, agent_id)?;
    let author: i64 = tx.query_row(
        "SELECT author_id FROM comment WHERE id = ?1",
        [comment_id],
        |row| row.get(0),
    )?;
    let asker = if crate::workflow_engine::is_person(tx, author)? {
        "A person"
    } else {
        "A workflow"
    };
    let mut text = if summoned {
        format!(
            "{asker} summoned your team to {project}-{number} \"{title}\" for advice. Your team \
             did not work on this card. Only answer. Change no file, card or code: this run \
             cannot. What you say last is posted as your answer under the question. {ANSWER_STYLE}"
        )
    } else {
        format!(
            "You are asked a question about {project}-{number} \"{title}\". Only answer it. \
             Change no file, card or code: this run cannot. What you say last is posted as your \
             answer under the question. {ANSWER_STYLE}"
        )
    };
    if let Some(description) = description.filter(|d| !d.trim().is_empty()) {
        text.push_str("\n\n## The card\n");
        text.push_str(&quoted(&description));
    }
    let mut stmt = tx.prepare(
        "SELECT u.name, c.body, c.id FROM comment c JOIN user u ON u.id = c.author_id
         WHERE (c.id = ?1 OR c.parent_id = ?1) AND c.id <= ?2 AND c.deleted IS NULL
         ORDER BY c.id DESC LIMIT ?3",
    )?;
    let mut thread = stmt
        .query_map(params![parent, comment_id, THREAD_COMMENTS], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    thread.reverse();
    for (author, body, id) in thread {
        let heading = if id == comment_id {
            "The question, from"
        } else {
            "Before it, from"
        };
        text.push_str(&format!("\n\n## {heading} {author}\n{}", quoted(&body)));
    }
    if let Some(handoffs) = prompt::handoffs_block(tx, project_id, number)? {
        text.push_str("\n\n");
        text.push_str(&handoffs);
    }
    if summoned {
        text.push_str("\n\n");
        text.push_str(&change_block(tx, &project, number)?);
        let user: i64 = tx.query_row(
            "SELECT user_id FROM agent WHERE id = ?1",
            [agent_id],
            |row| row.get(0),
        )?;
        if !agents::may_not_create_tasks(tx, user)? {
            text.push_str(&format!(
                "\n\n## Proposing work\nWork for your area is not done here. To propose a task, \
                 write a line of its own: `{PROPOSE}: title | what is needed and why | how to \
                 tell it is done`. All three are needed. Aurora makes each one a task of your \
                 team in the backlog which waits for this card and starts when a person says so, \
                 at most {MAX_PROPOSALS}."
            ));
            if agents::is_coordinator(tx, user)? {
                text.push_str(&format!(
                    "\nAs the coordinator, read the results of all teams on the card \
                     (list_comments) and propose the follow-ups. Name the team of each and what \
                     it came from: `{PROPOSE} for <team>: title | what, why, and which result it \
                     came from | how to tell it is done`."
                ));
            }
        }
    }
    Ok(text)
}

/// What one proposal line asks for.
struct Wanted<'a> {
    team: Option<&'a str>,
    title: &'a str,
    details: &'a str,
    done_when: &'a str,
}

fn proposal(line: &str) -> Option<Wanted<'_>> {
    let line = line.trim().trim_start_matches(['-', '*']).trim_start();
    let (head, rest) = line.strip_prefix(PROPOSE)?.split_once(':')?;
    let team = match head.trim() {
        "" => None,
        head => Some(head.strip_prefix("for ")?.trim().trim_start_matches('@')),
    };
    let mut parts = rest.splitn(3, '|').map(str::trim);
    let title = parts.next().filter(|title| !title.is_empty())?;
    let details = parts.next().unwrap_or_default();
    let mut done_when = parts.next().unwrap_or_default();
    let label = "done when:";
    if done_when
        .get(..label.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(label))
    {
        done_when = done_when[label.len()..].trim_start();
    }
    Some(Wanted {
        team,
        title,
        details,
        done_when,
    })
}

/// What a line Aurora reads as a proposal asks for, as it was written.
pub(crate) fn proposal_line(line: &str) -> Option<&str> {
    proposal(line)?;
    Some(line.split_once(':')?.1.trim())
}

/// The card a summons answered on, and who answered.
struct Asked<'a> {
    run_id: i64,
    project: &'a str,
    number: i64,
    actor: Principal,
}

/// Makes the task a proposal line asks for, and returns what the answer says in
/// its place. An open task already proposed from this card is named again.
fn propose(
    tx: &Transaction<'_>,
    now: i64,
    asked: &Asked<'_>,
    wanted: &Wanted<'_>,
) -> Result<String, StoreError> {
    let Wanted {
        team,
        title,
        details,
        done_when,
    } = *wanted;
    let Asked {
        run_id,
        project,
        number,
        ref actor,
    } = *asked;
    let (project_id, type_id): (i64, i64) = tx.query_row(
        "SELECT p.id, i.type_id FROM issue i JOIN project p ON p.id = i.project_id
         WHERE p.key = ?1 AND i.number = ?2",
        params![project, number],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let title: String = title.chars().take(issues::MAX_TITLE_CHARS).collect();
    let title = title.trim().to_string();
    let own: String = tx.query_row(
        "SELECT name FROM user WHERE id = ?1",
        [actor.user_id],
        |row| row.get(0),
    )?;
    let named = team.unwrap_or(&own);
    if agents::may_not_create_tasks(tx, actor.user_id)? {
        return Ok(format!(
            "Not proposed, {own} has no right to create tasks: {title}. {details} \
             ([Give the team the right](/settings/teams?team={}&section=rights))",
            actor.user_id
        ));
    }
    let from = format!("Proposed from {project}-{number} ");
    let open: Option<i64> = tx
        .query_row(
            "SELECT i.number FROM issue i JOIN \"column\" c ON c.id = i.column_id
             WHERE i.project_id = ?1 AND i.title = ?2 AND i.archived = 0
               AND instr(i.description, ?3) > 0
               AND c.state_type NOT IN ('completed', 'canceled')
             ORDER BY i.number LIMIT 1",
            params![project_id, title, from],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(open) = open {
        return Ok(format!(
            "Already proposed as {project}-{open} ({named}): {title}"
        ));
    }
    if details.is_empty() || done_when.is_empty() {
        return Ok(format!(
            "Not proposed, it does not say both what to do and how to tell it is done: {title}. \
             {details}"
        ));
    }
    let project_row = projects::get_project(tx, project)?;
    let Ok(team) = idea_delivery::team_for(tx, &project_row, named)? else {
        return Ok(format!(
            "Not proposed, {named} is no team that can take a card here: {title}. {details}"
        ));
    };
    let description = format!(
        "{}\n\n{from}by {own}, summoned there for advice (run {run_id}). It starts when a person \
         says so.",
        follow_up::with_done_when(details, done_when)
    );
    let new = NewIssue {
        title: title.clone(),
        description: Some(description),
        type_id: Some(type_id),
        assignee_id: Some(team),
        // A team with several areas leaves the choice to a person.
        context_id: follow_up::area_of(tx, team, project_id, None).unwrap_or(None),
        ..NewIssue::default()
    };
    // The new card waits for the one it came from, which does not hold that
    // one back. A gone card can be waited for by nothing.
    let gone: bool = tx.query_row(
        "SELECT i.archived <> 0 OR c.state_type = 'canceled'
         FROM issue i JOIN \"column\" c ON c.id = i.column_id
         WHERE i.project_id = ?1 AND i.number = ?2",
        [project_id, number],
        |row| row.get(0),
    )?;
    tx.execute_batch("SAVEPOINT proposal")?;
    let made =
        issues::create_proposed(tx, now, actor, project, new, Some(run_id)).and_then(|made| {
            let made = made.issue.number;
            if !gone {
                links::add_proposal_blocker(tx, now, actor, project, made, number)?;
            }
            Ok(made)
        });
    match made {
        Ok(made) => {
            tx.execute_batch("RELEASE proposal")?;
            Ok(format!("Proposed task {project}-{made} ({named}): {title}"))
        }
        // A project rule may refuse the card; the answer is posted anyway.
        Err(err @ StoreError::Rejected(_)) => {
            tx.execute_batch("ROLLBACK TO proposal; RELEASE proposal")?;
            Ok(format!("Could not propose \"{title}\": {err}"))
        }
        Err(err) => Err(err),
    }
}

/// The summoned team's words with each proposal line made into its task.
fn with_proposals(
    tx: &Transaction<'_>,
    now: i64,
    asked: &Asked<'_>,
    said: &str,
) -> Result<String, StoreError> {
    let mut made = 0;
    let mut lines = Vec::new();
    for line in said.lines() {
        match proposal(line) {
            Some(wanted) if made < MAX_PROPOSALS => {
                made += 1;
                lines.push(propose(tx, now, asked, &wanted)?);
            }
            _ => lines.push(line.to_string()),
        }
    }
    Ok(lines.join("\n"))
}

/// Posts the end of a question's run as a reply to the question, in the
/// transaction that finishes the run. A canceled run says nothing.
pub(crate) fn answer(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    status: RunStatus,
    limit_hit: bool,
    said: Option<&str>,
    error: Option<&str>,
) -> Result<(), StoreError> {
    let found: Option<(i64, i64, i64, String, i64)> = tx
        .query_row(
            "SELECT COALESCE(c.parent_id, c.id), r.issue_id, a.user_id, p.key, i.number
             FROM run r JOIN comment c ON c.id = r.question_id
             JOIN issue i ON i.id = r.issue_id
             JOIN agent a ON a.id = r.agent_id JOIN project p ON p.id = r.project_id
             WHERE r.id = ?1",
            [run_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((parent, issue_id, user_id, project, number)) = found else {
        return Ok(());
    };
    if status == RunStatus::Canceled && !limit_hit {
        return Ok(());
    }
    let actor = Principal {
        user_id,
        role: Role::Agent,
        scope: Scope::Write,
    };
    let summoned = is_summons(tx, run_id)?;
    let said = said.map(str::trim).filter(|text| !text.is_empty());
    let answered = status == RunStatus::Succeeded && said.is_some();
    let body = match said {
        Some(said) if status == RunStatus::Succeeded && summoned => {
            let asked = Asked {
                run_id,
                project: &project,
                number,
                actor,
            };
            let said = runs::redact_keys(&said.replace('\0', ""));
            with_proposals(tx, now, &asked, &said)?
        }
        Some(said) if status == RunStatus::Succeeded => said.to_string(),
        None if status == RunStatus::Succeeded => {
            format!("[Aurora] Run {run_id} ended without an answer.")
        }
        _ => format!(
            "[Aurora] Run {run_id} could not answer: {}",
            error.unwrap_or("it did not finish")
        ),
    };
    let body = runs::clip(
        &runs::redact_keys(&body.replace('\0', "")),
        comments::MAX_BODY_CHARS,
    );
    let parent = Some(parent);
    let comment = comments::add_answer(tx, now, &actor, &project, issue_id, parent, &body, run_id)?;
    // What the comment is marked with is read from the run, not written into it.
    if answered {
        tx.execute(
            "UPDATE comment SET answer_run_id = ?2 WHERE id = ?1",
            [comment, run_id],
        )?;
    }
    Ok(())
}
