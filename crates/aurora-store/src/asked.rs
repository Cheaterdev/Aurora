//! An agent's **question to the owner**: one open question per card, asked with
//! the `ask_person` tool or, by an AI tool that does not call it, with a last
//! line starting with [`MARKER`].
//!
//! Nothing of its own says that a question is open: it is the card's
//! `needs_person` run, on the same terms as the inbox's item (see
//! [`crate::inbox`]), so the two cannot differ.

use std::borrow::Cow;

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::StoreError;
use crate::auth::Principal;
use crate::comments::{self, NewComment};
use crate::outcome::{MAX_QUESTION_CHARS, Statement};
use crate::projects::{conflict, emit, get_project, invalid};
use crate::run_restart;

/// The start of the line that asks without the tool.
pub const MARKER: &str = "NEEDS_PERSON:";

pub const MAX_SUGGESTIONS: usize = 3;
pub const MAX_SUGGESTION_CHARS: usize = 80;

/// A question as the run keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asked {
    pub question: String,
    #[serde(default)]
    pub suggestions: Vec<String>,
}

/// The question a card waits for a person to answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Open {
    pub run_id: i64,
    pub team: String,
    pub question: String,
    pub suggestions: Vec<String>,
}

/// One line of text within `max` characters.
fn line_of(text: &str, max: usize, what: &str) -> Result<String, StoreError> {
    let text = text.replace('\0', "");
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if (1..=max).contains(&text.chars().count()) {
        Ok(crate::runs::redact_keys(&text))
    } else {
        Err(invalid(format!("{what} must be 1-{max} characters")))
    }
}

/// Records what the run `run_id` asks. Asking again replaces the question.
pub fn ask(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    run_id: i64,
    asked: &Asked,
) -> Result<Asked, StoreError> {
    let question = line_of(&asked.question, MAX_QUESTION_CHARS, "the question")?;
    if asked.suggestions.len() > MAX_SUGGESTIONS {
        return Err(invalid(format!(
            "give at most {MAX_SUGGESTIONS} suggested answers"
        )));
    }
    let mut suggestions = Vec::new();
    for suggestion in &asked.suggestions {
        let suggestion = line_of(suggestion, MAX_SUGGESTION_CHARS, "a suggested answer")?;
        if !suggestions.contains(&suggestion) {
            suggestions.push(suggestion);
        }
    }
    let found: Option<(i64, i64)> = tx
        .query_row(
            "SELECT r.project_id, i.number FROM run r JOIN issue i ON i.id = r.issue_id
             WHERE r.id = ?1 AND r.status IN ('starting', 'running') AND r.question_id IS NULL",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((project_id, number)) = found else {
        return Err(conflict(
            "only a run that is working on its card can ask the person",
        ));
    };
    let asked = Asked {
        question,
        suggestions,
    };
    tx.execute(
        "UPDATE run SET asked = ?1 WHERE id = ?2",
        params![json!(asked).to_string(), run_id],
    )?;
    emit(
        tx,
        now,
        actor,
        project_id,
        "run",
        run_id,
        "run.asked",
        &json!({ "number": number }),
    )?;
    Ok(asked)
}

/// What `run_id` recorded with [`ask`].
pub(crate) fn of_run(conn: &Connection, run_id: i64) -> Result<Option<Asked>, StoreError> {
    let text: Option<String> =
        conn.query_row("SELECT asked FROM run WHERE id = ?1", [run_id], |row| {
            row.get(0)
        })?;
    Ok(text.and_then(|text| serde_json::from_str(&text).ok()))
}

/// The card's open question.
pub fn open(conn: &Connection, project: &str, number: i64) -> Result<Option<Open>, StoreError> {
    let found: Option<(i64, String, String, Option<String>)> = conn
        .query_row(
            concat!(
                "SELECT r.id, u.name, json_extract(r.outcome_detail, '$.question'),
                        json_extract(r.outcome_detail, '$.suggestions')
                 FROM run r
                 JOIN issue i ON i.id = r.issue_id
                 JOIN \"column\" c ON c.id = i.column_id
                 JOIN project p ON p.id = i.project_id
                 JOIN agent a ON a.id = r.agent_id
                 JOIN user u ON u.id = a.user_id
                 WHERE p.key = ?1 AND i.number = ?2
                   AND json_extract(r.outcome_detail, '$.question') IS NOT NULL AND ",
                crate::inbox::unanswered_run!(),
                " ORDER BY r.id DESC LIMIT 1"
            ),
            params![project, number],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    Ok(found.map(|(run_id, team, question, suggestions)| Open {
        run_id,
        team,
        question,
        suggestions: suggestions
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default(),
    }))
}

/// The comment that keeps an answer: the question quoted above it. A name in
/// the quote must mention nobody, or a person's answer would start whom the
/// agent named.
fn quoted(question: &str, answer: &str) -> String {
    format!("> {}\n\n{answer}", question.replace('@', "@\u{200b}"))
}

/// A person's answer to what `run_id` needs them for: a comment on the card,
/// with the question above it when the run asked one, and the team once more.
/// An answer that names an agent leaves the start to the mention.
pub fn answer_run(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    number: i64,
    run_id: Option<i64>,
    text: &str,
) -> Result<bool, StoreError> {
    let asked = open(tx, project, number)?.filter(|open| Some(open.run_id) == run_id);
    let body = match &asked {
        Some(open) => quoted(&open.question, text),
        None => text.to_string(),
    };
    let comment = NewComment { body, parent: None };
    comments::add_comment(tx, now, actor, project, number, comment)?;
    if !comments::calls_agent(tx, project, text)?
        && let Some(run) = run_id
    {
        return run_restart::answered(tx, now, run);
    }
    Ok(false)
}

/// What a person does with the card's open question.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reply {
    /// The run that asked, so a newer question is not answered unseen.
    pub run: i64,
    #[serde(default)]
    pub answer: Option<String>,
    /// Puts the question away, here and in the inbox, and starts nothing.
    #[serde(default)]
    pub dismiss: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Replied {
    /// A run of the team that asked was queued.
    pub started: bool,
}

/// Answers or dismisses the card's open question.
pub fn reply(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    number: i64,
    reply: &Reply,
) -> Result<Replied, StoreError> {
    crate::inbox_triage::person_only(actor, "answer a question")?;
    get_project(tx, project)?;
    let answer = reply.answer.as_deref().map(str::trim).unwrap_or_default();
    if reply.dismiss != answer.is_empty() {
        return Err(invalid("give either an answer or dismiss"));
    }
    if open(tx, project, number)?.is_none_or(|open| open.run_id != reply.run) {
        return Err(conflict("that question is no longer open"));
    }
    let started = if reply.dismiss {
        crate::inbox_triage::dismiss_run(tx, now, actor, project, number, reply.run)?;
        false
    } else {
        answer_run(tx, now, actor, project, number, Some(reply.run), answer)?
    };
    Ok(Replied { started })
}

/// An agent's text as it is shown: without the line Aurora reads as its
/// question. The same words anywhere else stay. A text that is only that line
/// shows the question itself.
pub fn shown(text: &str) -> Cow<'_, str> {
    let lines: Vec<&str> = text.split('\n').collect();
    let last = lines
        .iter()
        .rposition(|line| !line.trim().is_empty() && Statement::in_line(line).is_none());
    let Some(at) = last else {
        return Cow::Borrowed(text);
    };
    let Some(question) = lines[at]
        .trim()
        .strip_prefix(MARKER)
        .map(str::trim)
        .filter(|question| !question.is_empty())
    else {
        return Cow::Borrowed(text);
    };
    let mut kept = lines.clone();
    kept.remove(at);
    let kept = kept.join("\n");
    let kept = kept.trim_end();
    if kept.trim().is_empty() {
        Cow::Owned(question.to_string())
    } else {
        Cow::Owned(kept.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_read_as_a_question_is_not_shown_and_a_quoted_one_stays() {
        assert_eq!(shown("Done.\nNEEDS_PERSON: A or B?\n"), "Done.");
        assert_eq!(
            shown("Done.\nNEEDS_PERSON: A?\nNOT_FINISHED: no choice"),
            "Done.\nNOT_FINISHED: no choice"
        );
        assert_eq!(shown("NEEDS_PERSON: A or B?"), "A or B?");
        for kept in [
            "end with `NEEDS_PERSON: <sentence>`",
            "NEEDS_PERSON: x\nNot needed.",
            "NEEDS_PERSON:",
            "",
        ] {
            assert_eq!(shown(kept), kept);
        }
    }

    #[test]
    fn a_quoted_question_mentions_nobody() {
        let body = quoted("Ask @bot?", "no");
        assert!(crate::comments::mention_ranges(&body, &["bot"]).is_empty());
    }
}
