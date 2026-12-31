//! A **chat** between one person and one team, belonging to a card and separate
//! from its comments. Each message of the person starts a run that only reads
//! and answers, like a question's run (see [`crate::questions`]).
//!
//! The messages are kept here. A run whose saved session has seen the chat is
//! sent only what is new; any other run is sent the whole conversation.
//!
//! An answer may end with a line starting `COMMENT:`; what follows is posted to
//! the card's comments by Aurora, as the team's.
//!
//! A team with the right to create cards also **plans** in its chats: its run
//! may create, edit and link subtasks under the chat's card, and nothing else.
//! The key stays read-only; the MCP tools that plan check [`Planning`] in the
//! transaction of their change.

pub mod planning;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::Serialize;
use serde_json::json;

use crate::StoreError;
use crate::auth::{Principal, Role, Scope};
use crate::projects::{Rejection, conflict, emit, invalid, not_found};
use crate::runs::{self, RunStatus};
use crate::{agents, comments, plan_approval, workflow_engine};

pub const MAX_MESSAGE_CHARS: usize = 8000;
pub const MAX_RULES_CHARS: usize = 4000;
/// The most of the card's description, and of the older messages, that a first
/// message repeats.
const MAX_CARD_CHARS: usize = 8000;
const MAX_HISTORY_CHARS: usize = 40_000;
const COMMENT_MARK: &str = "COMMENT:";

#[derive(Debug, Clone, Serialize)]
pub struct Chat {
    pub id: i64,
    pub project: String,
    pub number: i64,
    pub agent_id: i64,
    pub team: String,
    pub person_id: i64,
    pub created: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Message {
    pub id: i64,
    pub from_team: bool,
    pub body: String,
    /// The comment the answer was posted as.
    pub comment_id: Option<i64>,
    pub created: i64,
}

/// The run that answers, or last answered, the chat's newest message.
#[derive(Debug, Clone, Serialize)]
pub struct Turn {
    pub run_id: i64,
    pub status: RunStatus,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ChatDetail {
    #[serde(flatten)]
    pub chat: Chat,
    pub messages: Vec<Message>,
    pub turn: Option<Turn>,
    /// The team's chat rules as they are now.
    pub rules: String,
    /// The team may add subtasks under the card from this chat.
    pub plans: bool,
    /// The plan the team asked the person to approve, as it is now.
    pub approval: Option<plan_approval::Pending>,
}

const CHAT: &str = "SELECT ch.id, p.key, i.number, ch.agent_id, u.name, ch.person_id, ch.created
    FROM card_chat ch JOIN issue i ON i.id = ch.issue_id JOIN project p ON p.id = i.project_id
    JOIN agent a ON a.id = ch.agent_id JOIN user u ON u.id = a.user_id";

fn chat_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Chat> {
    Ok(Chat {
        id: row.get(0)?,
        project: row.get(1)?,
        number: row.get(2)?,
        agent_id: row.get(3)?,
        team: row.get(4)?,
        person_id: row.get(5)?,
        created: row.get(6)?,
    })
}

/// The chats `person` has on the card, oldest first.
pub fn list(
    conn: &Connection,
    person: i64,
    project: &str,
    number: i64,
) -> Result<Vec<Chat>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "{CHAT} WHERE p.key = ?1 AND i.number = ?2 AND ch.person_id = ?3 ORDER BY ch.id"
    ))?;
    let chats = stmt
        .query_map(params![project, number, person], chat_row)?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(chats)
}

/// A chat is its person's own: to anyone else it does not exist.
pub fn get(conn: &Connection, person: i64, id: i64) -> Result<Chat, StoreError> {
    conn.query_row(
        &format!("{CHAT} WHERE ch.id = ?1 AND ch.person_id = ?2"),
        [id, person],
        chat_row,
    )
    .optional()?
    .ok_or_else(|| not_found("chat"))
}

fn messages(conn: &Connection, chat_id: i64) -> Result<Vec<Message>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, from_team, body, comment_id, created FROM chat_message
         WHERE chat_id = ?1 ORDER BY id",
    )?;
    let messages = stmt
        .query_map([chat_id], |row| {
            Ok(Message {
                id: row.get(0)?,
                from_team: row.get(1)?,
                body: row.get(2)?,
                comment_id: row.get(3)?,
                created: row.get(4)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(messages)
}

fn turn(conn: &Connection, chat_id: i64) -> Result<Option<Turn>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT id, status, error FROM run WHERE chat_id = ?1 ORDER BY id DESC LIMIT 1",
            [chat_id],
            |row| {
                Ok(Turn {
                    run_id: row.get(0)?,
                    status: row.get(1)?,
                    error: row.get(2)?,
                })
            },
        )
        .optional()?)
}

pub fn detail(conn: &Connection, person: i64, id: i64) -> Result<ChatDetail, StoreError> {
    let chat = get(conn, person, id)?;
    Ok(ChatDetail {
        messages: messages(conn, id)?,
        turn: turn(conn, id)?,
        rules: rules(conn, chat.agent_id)?,
        plans: agents::agent_config(conn, chat.agent_id)?.creates_tasks,
        approval: plan_approval::asked_in(conn, id)?,
        chat,
    })
}

fn people_only(conn: &Connection, actor: &Principal) -> Result<(), StoreError> {
    if actor.role == Role::Agent
        || actor.scope != Scope::Write
        || !workflow_engine::is_person(conn, actor.user_id)?
    {
        return Err(Rejection::Forbidden("only a person can chat with a team".into()).into());
    }
    Ok(())
}

/// The person's chat with the team on the card, made when there is none.
pub fn open(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    number: i64,
    agent_id: i64,
) -> Result<Chat, StoreError> {
    people_only(tx, actor)?;
    let (issue_id, project_id): (i64, i64) = tx
        .query_row(
            "SELECT i.id, p.id FROM issue i JOIN project p ON p.id = i.project_id
             WHERE p.key = ?1 AND i.number = ?2",
            params![project, number],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| not_found("issue"))?;
    let agent = agents::agent_config(tx, agent_id)?;
    if !agent.enabled || !agent.projects.iter().any(|key| key == project) {
        return Err(invalid(format!(
            "{} is off or does not work in this project",
            agent.name
        )));
    }
    let made = tx.execute(
        "INSERT INTO card_chat (issue_id, agent_id, person_id, created) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT (issue_id, agent_id, person_id) DO NOTHING",
        params![issue_id, agent_id, actor.user_id, now],
    )?;
    let id: i64 = tx.query_row(
        "SELECT id FROM card_chat WHERE issue_id = ?1 AND agent_id = ?2 AND person_id = ?3",
        [issue_id, agent_id, actor.user_id],
        |row| row.get(0),
    )?;
    if made > 0 {
        emit(
            tx,
            now,
            actor,
            project_id,
            "issue",
            issue_id,
            "chat.started",
            &json!({ "chat_id": id, "agent_id": agent_id }),
        )?;
    }
    get(tx, actor.user_id, id)
}

fn place(conn: &Connection, chat_id: i64) -> Result<(i64, i64), StoreError> {
    Ok(conn.query_row(
        "SELECT i.id, i.project_id FROM card_chat ch JOIN issue i ON i.id = ch.issue_id
         WHERE ch.id = ?1",
        [chat_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?)
}

/// Keeps the person's next message. Refused while the team still owes an answer
/// to the one before. The caller creates the run in the same transaction.
pub fn say(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    chat_id: i64,
    body: &str,
) -> Result<(Chat, i64), StoreError> {
    people_only(tx, actor)?;
    let chat = get(tx, actor.user_id, chat_id)?;
    let body = body.trim();
    if body.is_empty() || body.chars().count() > MAX_MESSAGE_CHARS || body.contains('\0') {
        return Err(invalid(format!(
            "the message must be 1-{MAX_MESSAGE_CHARS} characters without NUL"
        )));
    }
    if turn(tx, chat_id)?.is_some_and(|turn| turn.status.is_active()) {
        return Err(conflict(format!(
            "{} has not answered the message before yet",
            chat.team
        )));
    }
    tx.execute(
        "INSERT INTO chat_message (chat_id, from_team, body, created) VALUES (?1, 0, ?2, ?3)",
        params![chat_id, runs::redact_keys(body), now],
    )?;
    let message = tx.last_insert_rowid();
    let (issue_id, project_id) = place(tx, chat_id)?;
    emit(
        tx,
        now,
        actor,
        project_id,
        "issue",
        issue_id,
        "chat.said",
        &json!({ "chat_id": chat_id, "message_id": message }),
    )?;
    Ok((chat, message))
}

pub fn rules(conn: &Connection, agent_id: i64) -> Result<String, StoreError> {
    Ok(conn
        .query_row(
            "SELECT rules FROM chat_rules WHERE agent_id = ?1",
            [agent_id],
            |row| row.get(0),
        )
        .optional()?
        .unwrap_or_default())
}

/// The owner's text for the team's chats.
pub fn set_rules(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    agent_id: i64,
    text: &str,
) -> Result<(), StoreError> {
    if actor.role != Role::Owner || actor.scope != Scope::Write {
        return Err(Rejection::Forbidden("only the owner sets a team's chat rules".into()).into());
    }
    let text = text.trim();
    if text.chars().count() > MAX_RULES_CHARS || text.contains('\0') {
        return Err(invalid(format!(
            "chat rules must be at most {MAX_RULES_CHARS} characters without NUL"
        )));
    }
    agents::agent_config(tx, agent_id)?;
    if rules(tx, agent_id)? == text {
        return Ok(());
    }
    tx.execute(
        "INSERT INTO chat_rules (agent_id, rules) VALUES (?1, ?2)
         ON CONFLICT (agent_id) DO UPDATE SET rules = ?2",
        params![agent_id, runs::redact_keys(text)],
    )?;
    crate::projects::emit_as(
        tx,
        now,
        Some(actor.user_id),
        None,
        "agent",
        agent_id,
        "agent.chat_rules_changed",
        &json!({}),
    )?;
    Ok(())
}

/// The chat and the message a run answers, for a chat's run.
pub fn of_run(conn: &Connection, run_id: i64) -> Result<Option<(i64, i64)>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT chat_id, question_id FROM run WHERE id = ?1 AND chat_id IS NOT NULL",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?)
}

/// The message the run's saved session has last seen of the chat: the one an
/// earlier run of the chat answered in the same session. A later run of the
/// context that started fresh replaced that session.
fn seen(conn: &Connection, run_id: i64, chat_id: i64) -> Result<Option<i64>, StoreError> {
    Ok(conn.query_row(
        "SELECT MAX(r.question_id) FROM run r JOIN run this ON this.id = ?1
         WHERE r.chat_id = ?2 AND r.id < this.id AND r.status = 'succeeded'
           AND r.context_id = this.context_id
           AND NOT EXISTS (SELECT 1 FROM run f
                           WHERE f.context_id = r.context_id AND f.id > r.id AND f.id < this.id
                             AND f.started IS NOT NULL AND f.context_resumed = 0)",
        [run_id, chat_id],
        |row| row.get(0),
    )?)
}

fn said(message: &Message, team: &str) -> String {
    let who = if message.from_team { team } else { "Person" };
    format!("### {who}\n{}", message.body)
}

/// What the run is sent for the chat's message `upto`. `resumed`: the run
/// continues a saved session.
pub fn run_message(conn: &Connection, run_id: i64, resumed: bool) -> Result<String, StoreError> {
    let Some((chat_id, upto)) = of_run(conn, run_id)? else {
        return Err(not_found("chat"));
    };
    let (project, number, title, description, team, agent_id): (
        String,
        i64,
        String,
        Option<String>,
        String,
        i64,
    ) = conn.query_row(
        "SELECT p.key, i.number, i.title, i.description, u.name, ch.agent_id
         FROM card_chat ch JOIN issue i ON i.id = ch.issue_id
         JOIN project p ON p.id = i.project_id JOIN agent a ON a.id = ch.agent_id
         JOIN user u ON u.id = a.user_id WHERE ch.id = ?1",
        [chat_id],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
                row.get(5)?,
            ))
        },
    )?;
    let mut messages = messages(conn, chat_id)?;
    messages.retain(|message| message.id <= upto);
    if resumed && let Some(seen) = seen(conn, run_id, chat_id)? {
        let new: Vec<String> = messages
            .iter()
            .filter(|message| message.id > seen && !message.from_team)
            .map(|message| said(message, &team))
            .collect();
        return Ok(format!(
            "The chat about {project}-{number} goes on. Answer as before; the rules of its first \
             message still hold.\n\n{}",
            new.join("\n\n")
        ));
    }
    let may = if agents::agent_config(conn, agent_id)?.creates_tasks {
        format!(
            "Change no file and no code. You plan under this card: with the Aurora tools \
             `create_issue` (with `parent` {project}-{number} or a card under it), `update_issue`, \
             `link_issues` and `unlink_issues` you may create, edit and link its subtasks, and \
             nothing outside it. Make at least one subtask, even when it says the same as this \
             card. Give every subtask a team, with `assignee` (`list_teams` names the teams); \
             you may change the team of a subtask until work on it has started. If you cannot \
             tell which team a subtask is for, ask the person in this chat, and do so before \
             you ask them to approve the plan. A new subtask starts nothing, and neither does \
             giving it a team. Create no subtask only to review or check another one's work: \
             Aurora has a different agent review every task that is finished. When the plan is              ready, call `request_approval` for {project}-{number}: it shows the person an approve button in this chat.              It approves nothing; only the person's click does, and no step of yours replaces it.              When the person writes \"approve\" or that they agree with the plan, call it and              point to the button in a sentence instead of listing steps. A task you add after an              approval waits for a new one, so call it again then."
        )
    } else {
        "This run only reads: change no file, card or code, and create no task. Give your \
         team's opinion."
            .to_string()
    };
    let mut text = format!(
        "A person is talking with your team in a chat about {project}-{number} \"{title}\". \
         Answer their newest message; what you say last is shown to them in the chat. {may}\n\n\
         When something is settled, or you have an opinion the card should keep, end your answer \
         with a line starting `{COMMENT_MARK}` followed by what the card's comments should say. \
         Aurora posts it there as yours. Leave it out while you are still asking."
    );
    let rules = rules(conn, agent_id)?;
    if !rules.is_empty() {
        text.push_str("\n\n## Your chat rules\n");
        text.push_str(&rules);
    }
    if let Some(description) = description.filter(|d| !d.trim().is_empty()) {
        text.push_str("\n\n## The card\n");
        text.push_str(&runs::clip(description.trim(), MAX_CARD_CHARS));
    }
    // The newest messages that fit; the newest one always does.
    let mut kept = Vec::new();
    let mut size = 0;
    for message in messages.iter().rev() {
        size += message.body.chars().count();
        if size > MAX_HISTORY_CHARS && !kept.is_empty() {
            break;
        }
        kept.push(said(message, &team));
    }
    kept.reverse();
    text.push_str("\n\n## The conversation\n");
    if kept.len() < messages.len() {
        text.push_str("(Earlier messages are left out.)\n\n");
    }
    text.push_str(&kept.join("\n\n"));
    Ok(text)
}

/// The answer without its comment part, and that part.
fn split_comment(said: &str) -> (&str, Option<&str>) {
    let mut at = 0;
    for line in said.split_inclusive('\n') {
        let start = line.trim_start();
        if start.starts_with(COMMENT_MARK) {
            let rest = at + (line.len() - start.len()) + COMMENT_MARK.len();
            let comment = said[rest..].trim();
            return (
                said[..at].trim(),
                Some(comment).filter(|text| !text.is_empty()),
            );
        }
        at += line.len();
    }
    (said.trim(), None)
}

/// Keeps the team's answer, and posts its comment part, in the transaction
/// that finishes the run. A run that did not succeed adds nothing: the chat
/// shows how it ended.
pub(crate) fn answer(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    status: RunStatus,
    said: Option<&str>,
) -> Result<(), StoreError> {
    if status != RunStatus::Succeeded {
        return Ok(());
    }
    let Some((chat_id, _)) = of_run(tx, run_id)? else {
        return Ok(());
    };
    let said = runs::redact_keys(&said.unwrap_or_default().replace('\0', ""));
    if said.trim().is_empty() {
        return Ok(());
    }
    let (user_id, person, project, issue_id, project_id): (i64, String, String, i64, i64) = tx
        .query_row(
            "SELECT a.user_id, u.name, p.key, i.id, p.id
             FROM card_chat ch JOIN agent a ON a.id = ch.agent_id
             JOIN user u ON u.id = ch.person_id JOIN issue i ON i.id = ch.issue_id
             JOIN project p ON p.id = i.project_id WHERE ch.id = ?1",
            [chat_id],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )?;
    let actor = Principal {
        user_id,
        role: Role::Agent,
        scope: Scope::Write,
    };
    let (reply, comment) = split_comment(&said);
    let comment_id = match comment {
        Some(comment) => {
            let body = runs::clip(
                &format!("(From a chat with {person}.)\n\n{comment}"),
                comments::MAX_BODY_CHARS,
            );
            Some(comments::add_answer(
                tx, now, &actor, &project, issue_id, None, &body, run_id,
            )?)
        }
        None => None,
    };
    let reply = match reply {
        "" => comment.unwrap_or(said.trim()),
        reply => reply,
    };
    tx.execute(
        "INSERT INTO chat_message (chat_id, from_team, body, comment_id, created)
         VALUES (?1, 1, ?2, ?3, ?4)",
        params![chat_id, reply, comment_id, now],
    )?;
    let message = tx.last_insert_rowid();
    emit(
        tx,
        now,
        &actor,
        project_id,
        "issue",
        issue_id,
        "chat.said",
        &json!({ "chat_id": chat_id, "message_id": message }),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::split_comment;

    #[test]
    fn the_comment_part_starts_at_its_line() {
        assert_eq!(split_comment("Which colour?"), ("Which colour?", None));
        assert_eq!(
            split_comment("Settled.\n  COMMENT: Blue.\nFor 30 days.\n"),
            ("Settled.", Some("Blue.\nFor 30 days."))
        );
        assert_eq!(split_comment("COMMENT: Blue."), ("", Some("Blue.")));
        assert_eq!(split_comment("Done.\nCOMMENT:"), ("Done.", None));
    }
}
