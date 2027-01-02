//! An agent's **question to the owner**: one open question per card, asked with
//! the `ask_person` tool or, by an AI tool that does not call it, with a last
//! line starting with [`MARKER`], which ready answers may follow, one per line
//! (see [`option_line`]).
//!
//! Nothing of its own says that a question is open: it is the card's
//! `needs_person` run, on the same terms as the inbox's item (see
//! [`crate::inbox`]), so the two cannot differ.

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

/// Ready answers of which one is picked, and of which several may be.
pub const MAX_SUGGESTIONS: usize = 3;
pub const MAX_CHOICES: usize = 6;
pub const MAX_SUGGESTION_CHARS: usize = 80;

/// The ready answers of a question.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choices {
    #[serde(default)]
    pub suggestions: Vec<String>,
    /// Several may be picked.
    #[serde(default)]
    pub multiple: bool,
}

/// A question as the run keeps it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asked {
    pub question: String,
    #[serde(flatten)]
    pub choices: Choices,
}

/// A line under the marker that offers an answer: `- text`, or `- [ ] text`
/// when several may be picked. Says which, and the text.
fn option_line(line: &str) -> Option<(bool, &str)> {
    let rest = line.trim().strip_prefix("- ")?.trim_start();
    let (several, text) = match rest.strip_prefix("[ ]") {
        Some(text) => (true, text.trim()),
        None => (false, rest),
    };
    (!text.is_empty()).then_some((several, text))
}

/// Takes the lines of an agent's answer one by one and so always holds the
/// question the text ends with, if any.
#[derive(Debug, Default, Clone)]
pub struct Asking {
    question: Option<String>,
    options: Vec<String>,
    several: bool,
}

impl Asking {
    pub fn follow(&mut self, line: &str) {
        let line = line.trim();
        // A statement of the result may follow the question.
        if line.is_empty() || Statement::in_line(line).is_some() {
            return;
        }
        if let Some(question) = line.strip_prefix(MARKER).map(str::trim)
            && !question.is_empty()
        {
            *self = Asking {
                question: Some(question.to_string()),
                ..Asking::default()
            };
        } else if self.question.is_some()
            && let Some((several, text)) = option_line(line)
        {
            // One past the most is enough to know that they do not fit.
            if self.options.len() <= MAX_CHOICES {
                self.options.push(text.to_string());
            }
            self.several |= several;
        } else {
            *self = Asking::default();
        }
    }

    pub fn question(&self) -> Option<&str> {
        self.question.as_deref()
    }

    /// The ready answers; `None` when there are too many or one is too long.
    /// They are then not offered, and stay in the shown text as written.
    pub fn choices(&self) -> Option<Choices> {
        let max = if self.several {
            MAX_CHOICES
        } else {
            MAX_SUGGESTIONS
        };
        if self.options.len() > max {
            return None;
        }
        let mut suggestions = Vec::new();
        for option in &self.options {
            let option = one_line(option);
            if option.chars().count() > MAX_SUGGESTION_CHARS {
                return None;
            }
            if !suggestions.contains(&option) {
                suggestions.push(option);
            }
        }
        Some(Choices {
            multiple: self.several && !suggestions.is_empty(),
            suggestions,
        })
    }
}

/// The question `lines` end with, and where its marker line stands.
pub(crate) fn ending(lines: &[&str]) -> Option<(usize, Asking)> {
    let from = lines
        .iter()
        .rposition(|line| !line.trim().is_empty() && option_line(line).is_none())?;
    let mut asking = Asking::default();
    lines[from..].iter().for_each(|line| asking.follow(line));
    asking.question.is_some().then_some((from, asking))
}

/// The question a card waits for a person to answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Open {
    pub run_id: i64,
    pub team: String,
    pub question: String,
    pub suggestions: Vec<String>,
    /// Several of the suggestions may be picked.
    pub multiple: bool,
    /// How many actions the run was refused.
    pub refused: usize,
}

fn one_line(text: &str) -> String {
    let text = text.replace('\0', "");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// One line of text within `max` characters.
fn line_of(text: &str, max: usize, what: &str) -> Result<String, StoreError> {
    let text = one_line(text);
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
    let multiple = asked.choices.multiple;
    let max = if multiple {
        MAX_CHOICES
    } else {
        MAX_SUGGESTIONS
    };
    if asked.choices.suggestions.len() > max {
        return Err(invalid(format!("give at most {max} suggested answers")));
    }
    let mut suggestions = Vec::new();
    for suggestion in &asked.choices.suggestions {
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
        choices: Choices {
            multiple: multiple && !suggestions.is_empty(),
            suggestions,
        },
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
    let found: Option<(i64, String, String, Option<String>, bool, i64)> = conn
        .query_row(
            concat!(
                "SELECT r.id, u.name, json_extract(r.outcome_detail, '$.question'),
                        json_extract(r.outcome_detail, '$.suggestions'),
                        COALESCE(json_extract(r.outcome_detail, '$.multiple'), 0),
                        COALESCE(json_array_length(r.outcome_detail, '$.refused'), 0)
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
        )
        .optional()?;
    Ok(found.map(
        |(run_id, team, question, suggestions, multiple, refused)| Open {
            run_id,
            team,
            question,
            suggestions: suggestions
                .and_then(|text| serde_json::from_str(&text).ok())
                .unwrap_or_default(),
            multiple,
            refused: usize::try_from(refused).unwrap_or_default(),
        },
    ))
}

/// The agent's words in a person's comment: a name in them must mention
/// nobody, or the answer would start whom the agent named.
fn unmentioning(words: &str) -> String {
    words.replace('@', "@\u{200b}")
}

/// The comment that keeps an answer: the question quoted above it.
fn quoted(question: &str, answer: &str) -> String {
    format!("> {}\n\n{answer}", unmentioning(question))
}

/// The answer as the comment says it, and the part of it the person typed.
fn said<'a>(
    asked: Option<&Open>,
    chosen: &[String],
    text: &'a str,
) -> Result<(String, &'a str), StoreError> {
    if !chosen.is_empty() {
        let offered = asked
            .filter(|open| open.multiple && chosen.iter().all(|c| open.suggestions.contains(c)))
            .ok_or_else(|| conflict("that question is no longer open"))?;
        let mut body = offered
            .suggestions
            .iter()
            .filter(|suggestion| chosen.contains(suggestion))
            .map(|suggestion| format!("- {}", unmentioning(suggestion)))
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            body = format!("{body}\n\n{text}");
        }
        return Ok((body, text));
    }
    if text.is_empty() {
        return Err(invalid("write an answer or tick one"));
    }
    // A pressed button sends the suggestion itself.
    if asked.is_some_and(|open| open.suggestions.iter().any(|s| s == text)) {
        return Ok((unmentioning(text), ""));
    }
    Ok((text.to_string(), text))
}

/// A person's answer to what `run_id` needs them for: a comment on the card,
/// with the question above it when the run asked one, and the team once more.
/// `chosen` are the ticked answers of a question that allows several. An
/// answer in which the person names an agent leaves the start to the mention.
#[allow(clippy::too_many_arguments)]
pub fn answer_run(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &str,
    number: i64,
    run_id: Option<i64>,
    chosen: &[String],
    text: &str,
) -> Result<bool, StoreError> {
    let asked = open(tx, project, number)?.filter(|open| Some(open.run_id) == run_id);
    let (said, typed) = said(asked.as_ref(), chosen, text)?;
    let body = match &asked {
        Some(open) => quoted(&open.question, &said),
        None => said,
    };
    let comment = NewComment { body, parent: None };
    comments::add_comment(tx, now, actor, project, number, comment)?;
    if !comments::calls_agent(tx, project, typed)?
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
    /// The ticked answers of a question that allows several.
    #[serde(default)]
    pub choices: Vec<String>,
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
    if reply.dismiss != (answer.is_empty() && reply.choices.is_empty()) {
        return Err(invalid("give either an answer or dismiss"));
    }
    if open(tx, project, number)?.is_none_or(|open| open.run_id != reply.run) {
        return Err(conflict("that question is no longer open"));
    }
    let started = if reply.dismiss {
        crate::inbox_triage::dismiss_run(tx, now, actor, project, number, reply.run)?;
        false
    } else {
        let run = Some(reply.run);
        answer_run(tx, now, actor, project, number, run, &reply.choices, answer)?
    };
    Ok(Replied { started })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quoted_question_mentions_nobody() {
        let body = quoted("Ask @bot?", "no");
        assert!(crate::comments::mention_ranges(&body, &["bot"]).is_empty());
    }

    fn asked(text: &str) -> Option<(String, Vec<String>, bool)> {
        let mut asking = Asking::default();
        text.lines().for_each(|line| asking.follow(line));
        let choices = asking.choices().unwrap_or_default();
        let question = asking.question()?.to_string();
        Some((question, choices.suggestions, choices.multiple))
    }

    fn found(options: &[&str], multiple: bool) -> Option<(String, Vec<String>, bool)> {
        let options = options.iter().map(|o| o.to_string()).collect();
        Some(("Which?".into(), options, multiple))
    }

    #[test]
    fn the_lines_under_the_marker_are_ready_answers() {
        assert_eq!(
            asked("Done.\nNEEDS_PERSON: Which?\n- Blue\n- Red\n"),
            found(&["Blue", "Red"], false)
        );
        assert_eq!(
            asked("NEEDS_PERSON: Which?\n\n- [ ] Blue\n  - [ ] Red\nNOT_FINISHED: no choice"),
            found(&["Blue", "Red"], true)
        );
        // Too many or too long: the question is asked without them.
        for text in [
            "NEEDS_PERSON: Which?\n- 1\n- 2\n- 3\n- 4".to_string(),
            "NEEDS_PERSON: Which?\n- [ ] 1\n- [ ] 2\n- [ ] 3\n- [ ] 4\n- [ ] 5\n- [ ] 6\n- [ ] 7"
                .to_string(),
            format!("NEEDS_PERSON: Which?\n- {}", "x".repeat(81)),
        ] {
            assert_eq!(asked(&text), found(&[], false), "{text}");
        }
        for text in [
            "NEEDS_PERSON: Which?\n- Blue\nThat was yesterday.",
            "- Blue\n- Red",
            "NEEDS_PERSON: Which?\n- [ ]\n",
        ] {
            assert_eq!(asked(text), None, "{text}");
        }
    }
}
