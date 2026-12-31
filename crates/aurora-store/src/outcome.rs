//! How a finished run ended, for whatever acts next: a person, a rule or
//! another agent. Every finished run has exactly one [`RunOutcome`]. It is
//! written by the transaction that ends the run and never changed afterwards.
//!
//! | outcome | the run |
//! |---|---|
//! | `success` | its process exited with code 0 and stated that it finished, or (a run that only answers or checks) asked for nothing |
//! | `failed` | its process failed, timed out or could not be started |
//! | `interrupted` | the server stopped or crashed while it was active |
//! | `canceled` | a person (or the removal of what it needed) ended it |
//! | `stopped_by_budget` | a cost or time budget stopped it |
//! | `needs_person` | exit code 0, but the agent asked a question, stated that it could not finish, or stated no result for the card it worked on; without any statement, a refused action |
//! | `limit_reached` | the model provider's usage limit ended it |

use rusqlite::ToSql;
use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::runs::RunStatus;
use crate::workflow_marks::ItemMark;
use crate::workflow_plan::PlanVerdict;

pub const MAX_REASON_CHARS: usize = 300;
pub const MAX_QUESTION_CHARS: usize = 300;
pub const MAX_REFUSED: usize = 20;
pub const MAX_REFUSED_CHARS: usize = 80;
pub const MAX_SUBJECT_CHARS: usize = 200;
pub const MAX_UNCOMMITTED_PATHS: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunOutcome {
    Success,
    Failed,
    Interrupted,
    Canceled,
    StoppedByBudget,
    NeedsPerson,
    LimitReached,
}

impl RunOutcome {
    pub const ALL: [RunOutcome; 7] = [
        RunOutcome::Success,
        RunOutcome::Failed,
        RunOutcome::Interrupted,
        RunOutcome::Canceled,
        RunOutcome::StoppedByBudget,
        RunOutcome::NeedsPerson,
        RunOutcome::LimitReached,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            RunOutcome::Success => "success",
            RunOutcome::Failed => "failed",
            RunOutcome::Interrupted => "interrupted",
            RunOutcome::Canceled => "canceled",
            RunOutcome::StoppedByBudget => "stopped_by_budget",
            RunOutcome::NeedsPerson => "needs_person",
            RunOutcome::LimitReached => "limit_reached",
        }
    }

    /// The words a person reads.
    pub fn label(self) -> &'static str {
        match self {
            RunOutcome::Success => "Success",
            RunOutcome::Failed => "Failed",
            RunOutcome::Interrupted => "Interrupted",
            RunOutcome::Canceled => "Canceled",
            RunOutcome::StoppedByBudget => "Stopped by budget",
            RunOutcome::NeedsPerson => "Needs a person",
            RunOutcome::LimitReached => "Limit reached",
        }
    }

    pub fn parse(text: &str) -> Option<RunOutcome> {
        RunOutcome::ALL.into_iter().find(|o| o.as_str() == text)
    }

    /// The outcome of a run that ended with `status`; `None` for a status that
    /// is not final.
    pub fn classify(
        status: RunStatus,
        limit_hit: bool,
        budget_stop: bool,
        needs_person: bool,
    ) -> Option<RunOutcome> {
        Some(match status {
            RunStatus::Succeeded if needs_person => RunOutcome::NeedsPerson,
            RunStatus::Succeeded => RunOutcome::Success,
            RunStatus::Failed => RunOutcome::Failed,
            RunStatus::Interrupted => RunOutcome::Interrupted,
            RunStatus::Canceled if limit_hit => RunOutcome::LimitReached,
            RunStatus::Canceled if budget_stop => RunOutcome::StoppedByBudget,
            RunStatus::Canceled => RunOutcome::Canceled,
            _ => return None,
        })
    }

    /// Whether the people who can act are told about it.
    pub fn notifies(self) -> bool {
        !matches!(self, RunOutcome::Success | RunOutcome::Canceled)
    }
}

impl ToSql for RunOutcome {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.as_str().to_sql()
    }
}

impl FromSql for RunOutcome {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str()?;
        RunOutcome::parse(text)
            .ok_or_else(|| FromSqlError::Other(format!("run outcome {text}").into()))
    }
}

/// The last line of an answer that says the task is done.
pub const FINISHED_LINE: &str = "FINISHED";
/// The start of the last line that says why it is not.
pub const NOT_FINISHED_MARKER: &str = "NOT_FINISHED:";

/// What the agent's final answer says about the task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Statement {
    Finished,
    /// Why not, in the agent's words; may be empty.
    NotFinished(String),
    /// The answer was read and states neither.
    Silent,
}

impl Statement {
    pub fn in_line(line: &str) -> Option<Statement> {
        let line = line.trim();
        if line == FINISHED_LINE {
            return Some(Statement::Finished);
        }
        let why = line.strip_prefix(NOT_FINISHED_MARKER)?.trim();
        Some(Statement::NotFinished(why.to_string()))
    }

    /// Takes the next line of an answer into `said`, which so always holds the
    /// statement the text ends with. The other lines an answer may end with (a
    /// plan's verdict, the marks of a batch) may stand before or after it.
    pub fn follow(said: &mut Option<Statement>, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        match Statement::in_line(line) {
            Some(found) => *said = Some(found),
            None if PlanVerdict::in_line(line).is_some() || ItemMark::in_line(line).is_some() => {}
            None => *said = None,
        }
    }

    /// The statement `text` ends with.
    pub fn at_end(text: &str) -> Option<Statement> {
        let mut said = None;
        for line in text.lines() {
            Statement::follow(&mut said, line);
        }
        said
    }
}

/// An action the agent was refused: the tool and a short target (a program,
/// file or host name, never a whole command or its arguments).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refused {
    pub tool: String,
    pub target: String,
}

/// The state of a run's working copy after its process ended. The state before
/// is the run's `base_commit` and `base_ref`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoEvidence {
    /// The commit checked out at the end.
    pub head: String,
    /// `head` is not the commit the run started from.
    pub head_moved: bool,
    /// Commits beyond the starting commit.
    pub commit_count: i64,
    /// The newest of those commits and its subject line.
    pub last_commit: Option<String>,
    pub last_subject: Option<String>,
    /// Paths changed or new and not committed, at most
    /// [`MAX_UNCOMMITTED_PATHS`].
    pub uncommitted: Vec<String>,
    pub uncommitted_count: i64,
    pub uncommitted_cut: bool,
    /// How many of them git does not track yet.
    pub untracked_count: i64,
}

/// Evidence in a form that is within its caps.
pub(crate) fn bounded(mut repo: RepoEvidence) -> RepoEvidence {
    repo.last_subject = repo
        .last_subject
        .map(|s| s.chars().take(MAX_SUBJECT_CHARS).collect());
    repo.uncommitted_cut |= repo.uncommitted.len() > MAX_UNCOMMITTED_PATHS;
    repo.uncommitted.truncate(MAX_UNCOMMITTED_PATHS);
    repo
}

/// The `outcome_detail` of a run as clients see it: what was stored at the end
/// plus the working copy's state, with `uncommitted` derived from it. `None`
/// when there is nothing to say.
pub(crate) fn detail(
    stored: Option<&str>,
    repo: Option<&str>,
    before: (Option<&str>, Option<&str>),
    branch: Option<&str>,
) -> Option<Value> {
    let mut out: Map<String, Value> = stored
        .and_then(|raw| serde_json::from_str(raw).ok())
        .unwrap_or_default();
    if let Some(repo) = repo.and_then(|raw| serde_json::from_str::<RepoEvidence>(raw).ok()) {
        out.insert("uncommitted".into(), json!(repo.uncommitted_count > 0));
        let mut after = json!(repo);
        if let Some(map) = after.as_object_mut() {
            map.insert("branch".into(), json!(branch));
        }
        out.insert(
            "repo".into(),
            json!({
                "before": { "head": before.0, "branch": before.1 },
                "after": after,
            }),
        );
    }
    (!out.is_empty()).then_some(Value::Object(out))
}
