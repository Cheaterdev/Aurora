//! The completion policy of a project: what an *agent* must show before a card
//! reaches a column of the completed kind.
//!
//! Three rules, all off by default (no row means no rule):
//!
//! * `require_blockers_done`: every issue that blocks the card is in a completed
//!   column (an archived blocker does not count; a canceled one is not done).
//! * `require_artifacts_approved`: the newest revision of every artifact of the
//!   card is approved ([`crate::artifact_review`]); the refusal names them.
//! * `require_check`: a command configured on the project (an argument list, a
//!   working folder and a time limit) exits 0 on the card's newest work
//!   ([`Work`]). The store never runs it: the server does, outside the writer,
//!   and hands the result to [`settle_move`], which writes the final move in
//!   one short transaction.
//!
//! The rules bind agents only. A person can always move a card; when a rule
//! was on, the move event says `policy.bypassed`. Refused moves change nothing
//! but add one comment on the card and one `issue.completion_refused` event, in
//! the same transaction.
//!
//! [`crate::issues::move_issue`] enforces the rules too, as a second line: it
//! refuses an agent's move that needs a check unless it is given the
//! [`Passed`] token that only this module can make.

use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::StoreError;
use crate::artifact_review::{self, Unapproved};
use crate::auth::{Principal, Role};
use crate::comments::{self, NewComment};
use crate::confirmation;
use crate::intake::{self, Gate, Hold};
use crate::issues::{self, IssueDetail, MoveTarget, present};
use crate::move_rules::{self, Refused};
use crate::projects::{Project, StateType, conflict, emit, get_project, invalid};

pub const DEFAULT_TIMEOUT_SECONDS: i64 = 600;
pub const MAX_TIMEOUT_SECONDS: i64 = 3600;
/// How much of a check's output a refusal keeps (the end of it).
pub const MAX_OUTPUT_TAIL_BYTES: usize = 16 * 1024;
const MAX_COMMAND_ARGS: usize = 64;
const MAX_ARG_CHARS: usize = 1000;
const MAX_DIR_CHARS: usize = 1000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Policy {
    pub require_blockers_done: bool,
    /// The newest revision of every artifact of the card is approved
    /// ([`crate::artifact_review`]).
    pub require_artifacts_approved: bool,
    pub require_check: bool,
    /// The program, then its arguments.
    pub check_command: Option<Vec<String>>,
    pub check_dir: Option<String>,
    pub check_timeout_seconds: i64,
}

impl Default for Policy {
    fn default() -> Self {
        Policy {
            require_blockers_done: false,
            require_artifacts_approved: false,
            require_check: false,
            check_command: None,
            check_dir: None,
            check_timeout_seconds: DEFAULT_TIMEOUT_SECONDS,
        }
    }
}

impl Policy {
    pub fn active(&self) -> bool {
        self.require_blockers_done || self.require_artifacts_approved || self.require_check
    }

    /// What an agent may read: the rules, not the command or its folder.
    pub fn for_agents(&self) -> Value {
        json!({
            "require_blockers_done": self.require_blockers_done,
            "require_artifacts_approved": self.require_artifacts_approved,
            "require_check": self.require_check,
            "check_timeout_seconds": self.check_timeout_seconds,
        })
    }
}

/// Only the fields that are present change. Owners only.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyPatch {
    pub require_blockers_done: Option<bool>,
    pub require_artifacts_approved: Option<bool>,
    pub require_check: Option<bool>,
    /// `null` clears the command (which needs `require_check` off).
    #[serde(default, deserialize_with = "present")]
    pub check_command: Option<Option<Vec<String>>>,
    /// `null` or blank text clears the folder (the server's own folder is used).
    #[serde(default, deserialize_with = "present")]
    pub check_dir: Option<Option<String>>,
    pub check_timeout_seconds: Option<i64>,
}

/// The repository of the project of an issue.
pub fn repository_of(conn: &Connection, issue_id: i64) -> Result<Option<String>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT p.repo_path FROM issue i JOIN project p ON p.id = i.project_id
             WHERE i.id = ?1",
            [issue_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

pub fn get_policy(conn: &Connection, project_key: &str) -> Result<Policy, StoreError> {
    let project = get_project(conn, project_key)?;
    policy_of(conn, project.id)
}

pub(crate) fn policy_of(conn: &Connection, project_id: i64) -> Result<Policy, StoreError> {
    let row = conn
        .query_row(
            "SELECT require_blockers_done, require_check, check_command, check_dir,
                    check_timeout_seconds, require_artifacts_approved
             FROM completion_policy WHERE project_id = ?1",
            [project_id],
            |row| {
                Ok((
                    row.get::<_, bool>(0)?,
                    row.get::<_, bool>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, bool>(5)?,
                ))
            },
        )
        .optional()?;
    let Some((blockers, check, command, dir, timeout, artifacts)) = row else {
        return Ok(Policy::default());
    };
    let check_command = command
        .map(|text| serde_json::from_str::<Vec<String>>(&text))
        .transpose()
        .map_err(|_| StoreError::Panicked)?;
    Ok(Policy {
        require_blockers_done: blockers,
        require_artifacts_approved: artifacts,
        require_check: check,
        check_command,
        check_dir: dir,
        check_timeout_seconds: timeout,
    })
}

fn clean_command(command: &[String]) -> Result<Vec<String>, StoreError> {
    if command.is_empty() || command.len() > MAX_COMMAND_ARGS {
        return Err(invalid(format!(
            "check_command is the program followed by its arguments, 1-{MAX_COMMAND_ARGS} items"
        )));
    }
    if command[0].trim().is_empty() {
        return Err(invalid("check_command must start with the program to run"));
    }
    for arg in command {
        if arg.chars().count() > MAX_ARG_CHARS || arg.contains('\0') {
            return Err(invalid(format!(
                "each check_command item is at most {MAX_ARG_CHARS} characters and has no NUL"
            )));
        }
    }
    Ok(command.to_vec())
}

fn clean_dir(dir: Option<&str>) -> Result<Option<String>, StoreError> {
    let Some(dir) = dir.map(str::trim).filter(|d| !d.is_empty()) else {
        return Ok(None);
    };
    if dir.chars().count() > MAX_DIR_CHARS || dir.contains('\0') {
        return Err(invalid(format!(
            "check_dir is at most {MAX_DIR_CHARS} characters"
        )));
    }
    Ok(Some(dir.to_string()))
}

pub fn set_policy(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    patch: PolicyPatch,
) -> Result<Policy, StoreError> {
    if actor.role != Role::Owner {
        return Err(crate::Rejection::Forbidden(
            "only the owner can change the completion policy of a project".into(),
        )
        .into());
    }
    if patch.require_blockers_done.is_none()
        && patch.require_artifacts_approved.is_none()
        && patch.require_check.is_none()
        && patch.check_command.is_none()
        && patch.check_dir.is_none()
        && patch.check_timeout_seconds.is_none()
    {
        return Err(invalid(
            "give at least one of require_blockers_done, require_artifacts_approved, \
             require_check, check_command, check_dir and check_timeout_seconds",
        ));
    }
    let project = get_project(tx, project_key)?;
    let current = policy_of(tx, project.id)?;
    let mut next = current.clone();
    if let Some(on) = patch.require_blockers_done {
        next.require_blockers_done = on;
    }
    if let Some(on) = patch.require_artifacts_approved {
        next.require_artifacts_approved = on;
    }
    if let Some(on) = patch.require_check {
        next.require_check = on;
    }
    if let Some(command) = &patch.check_command {
        next.check_command = command.as_deref().map(clean_command).transpose()?;
    }
    if let Some(dir) = &patch.check_dir {
        next.check_dir = clean_dir(dir.as_deref())?;
    }
    if let Some(seconds) = patch.check_timeout_seconds {
        if !(1..=MAX_TIMEOUT_SECONDS).contains(&seconds) {
            return Err(invalid(format!(
                "check_timeout_seconds is 1-{MAX_TIMEOUT_SECONDS}"
            )));
        }
        next.check_timeout_seconds = seconds;
    }
    if next.require_check && next.check_command.is_none() {
        return Err(invalid(
            "require_check needs a check_command: set one first or in the same request",
        ));
    }
    if next == current {
        return Ok(current);
    }
    let command_json = next
        .check_command
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| StoreError::Panicked)?;
    tx.execute(
        "INSERT INTO completion_policy
             (project_id, require_blockers_done, require_check, check_command, check_dir,
              check_timeout_seconds, require_artifacts_approved)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT (project_id) DO UPDATE SET
             require_blockers_done = excluded.require_blockers_done,
             require_artifacts_approved = excluded.require_artifacts_approved,
             require_check = excluded.require_check,
             check_command = excluded.check_command,
             check_dir = excluded.check_dir,
             check_timeout_seconds = excluded.check_timeout_seconds",
        params![
            project.id,
            next.require_blockers_done,
            next.require_check,
            command_json,
            next.check_dir,
            next.check_timeout_seconds,
            next.require_artifacts_approved
        ],
    )?;
    // The command and folder may hold secrets: the log only says they changed.
    emit(
        tx,
        now,
        actor,
        project.id,
        "project",
        project.id,
        "completion_policy.updated",
        &json!({
            "require_blockers_done": next.require_blockers_done,
            "require_artifacts_approved": next.require_artifacts_approved,
            "require_check": next.require_check,
            "check_command": { "changed": next.check_command != current.check_command },
            "check_dir": { "changed": next.check_dir != current.check_dir },
            "check_timeout_seconds": next.check_timeout_seconds,
        }),
    )?;
    Ok(next)
}

// ---- deciding ----

/// What the server has to run for a check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckSpec {
    pub command: Vec<String>,
    pub dir: Option<String>,
    pub timeout_seconds: i64,
    /// The card's work in a repository; `None` when it has none, and the
    /// command then runs in the configured folder.
    pub work: Option<Work>,
}

/// Where the newest work of a card is, for the check to run on a copy of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    /// The run asking for the move works on another machine.
    Elsewhere,
    Here {
        issue_id: i64,
        repo: String,
        /// The working copy of the run asking for the move, and the commit it
        /// started from.
        run: Option<(String, Option<String>)>,
        /// The newest revision of the card's change that is not integrated.
        recorded: Option<String>,
    },
}

fn work_of(
    conn: &Connection,
    actor: &Principal,
    project: &Project,
    issue_id: i64,
) -> Result<Option<Work>, StoreError> {
    let configured: Option<String> = conn.query_row(
        "SELECT repo_path FROM project WHERE id = ?1",
        [project.id],
        |row| row.get(0),
    )?;
    let asking = conn
        .query_row(
            "SELECT r.worker_id IS NOT NULL, r.worktree_state, r.worktree_repo,
                    r.worktree_path, r.base_commit
             FROM run r JOIN agent a ON a.id = r.agent_id
             WHERE r.issue_id = ?1 AND a.user_id = ?2 AND r.status IN ('starting', 'running')",
            [issue_id, actor.user_id],
            |row| {
                Ok((
                    row.get::<_, bool>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                ))
            },
        )
        .optional()?;
    let mut run = None;
    let mut run_repo = None;
    if let Some((remote, state, repo, path, base)) = asking {
        if remote && (repo.is_some() || configured.is_some()) {
            return Ok(Some(Work::Elsewhere));
        }
        if state == "created"
            && let (Some(repo), Some(path)) = (repo, path)
        {
            run = Some((path, base));
            run_repo = Some(repo);
        }
    }
    let recorded: Option<String> = conn
        .query_row(
            "SELECT r.revision FROM change c JOIN change_revision r ON r.change_id = c.id
             WHERE c.issue_id = ?1 AND c.state IN ('open', 'published')
             ORDER BY r.id DESC LIMIT 1",
            [issue_id],
            |row| row.get(0),
        )
        .optional()?;
    if run.is_none() && recorded.is_none() {
        return Ok(None);
    }
    Ok(run_repo.or(configured).map(|repo| Work::Here {
        issue_id,
        repo,
        run,
        recorded,
    }))
}

/// A blocker that is not done.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpenBlocker {
    pub identifier: String,
    pub title: String,
    pub column: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckOutcome {
    Passed,
    Failed {
        exit_code: Option<i64>,
    },
    TimedOut,
    /// The command could not be started; the text says why.
    NotStarted(String),
}

/// What running the check gave.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    pub outcome: CheckOutcome,
    /// The end of the output, at most [`MAX_OUTPUT_TAIL_BYTES`].
    pub tail: String,
    /// Output before `tail` was dropped.
    pub truncated: bool,
}

/// Why a move was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    Blockers(Vec<OpenBlocker>),
    /// The newest revision of these artifacts is not approved.
    Artifacts(Vec<Unapproved>),
    Check {
        outcome: CheckOutcome,
        tail: String,
        truncated: bool,
    },
    /// The card needs a person; it is now ready for confirmation. `note` is
    /// what the agent said to look at (empty until the move is settled).
    Confirmation {
        note: String,
    },
    /// The intake gate of the project held the card back.
    Readiness(Hold),
    /// `refuse_move` blocks of workflows that are on. They bind people too.
    Workflow(Vec<Refused>),
    /// The agent is working on this very card: it reports a result and does
    /// not complete it.
    OwnCard,
}

impl Refusal {
    pub fn rule(&self) -> &'static str {
        match self {
            Refusal::Blockers(_) => "blockers_done",
            Refusal::Artifacts(_) => "artifacts_approved",
            Refusal::Check { .. } => "check",
            Refusal::Confirmation { .. } => "confirmation",
            Refusal::Readiness(_) => "readiness",
            Refusal::Workflow(_) => "workflow",
            Refusal::OwnCard => "own_card",
        }
    }

    /// The machine-readable reason, as the API and the tools answer with it.
    pub fn to_json(&self) -> Value {
        match self {
            Refusal::Readiness(hold) => hold.to_json(),
            Refusal::Blockers(blockers) => json!({
                "refused": true,
                "rule": self.rule(),
                "blockers": blockers,
            }),
            Refusal::Artifacts(artifacts) => json!({
                "refused": true,
                "rule": self.rule(),
                "artifacts": artifacts,
            }),
            Refusal::Workflow(blocks) => json!({
                "refused": true,
                "rule": self.rule(),
                "blocks": blocks,
            }),
            Refusal::OwnCard => json!({
                "refused": true,
                "rule": self.rule(),
            }),
            Refusal::Confirmation { note } => json!({
                "refused": true,
                "rule": self.rule(),
                "state": "ready_for_confirmation",
                "note": note,
            }),
            Refusal::Check {
                outcome,
                tail,
                truncated,
            } => {
                let (name, exit_code, detail) = match outcome {
                    CheckOutcome::Passed => ("passed", None, None),
                    CheckOutcome::Failed { exit_code } => ("failed", *exit_code, None),
                    CheckOutcome::TimedOut => ("timed_out", None, None),
                    CheckOutcome::NotStarted(why) => ("not_started", None, Some(why.as_str())),
                };
                json!({
                    "refused": true,
                    "rule": self.rule(),
                    "outcome": name,
                    "exit_code": exit_code,
                    "detail": detail,
                    "output_tail": tail,
                    "output_truncated": truncated,
                })
            }
        }
    }

    fn summary(&self) -> String {
        match self {
            Refusal::Readiness(hold) => hold.message(),
            Refusal::Workflow(blocks) => move_rules::words(blocks),
            Refusal::Blockers(blockers) => {
                let list: Vec<String> = blockers
                    .iter()
                    .map(|b| format!("{} \"{}\" (in {})", b.identifier, b.title, b.column))
                    .collect();
                format!("these blockers are not done yet: {}", list.join(", "))
            }
            Refusal::Artifacts(artifacts) => {
                let list: Vec<String> = artifacts.iter().map(Unapproved::describe).collect();
                format!(
                    "the newest revision of these artifacts is not approved: {}",
                    list.join(", ")
                )
            }
            Refusal::Confirmation { .. } => {
                "only a person can confirm this card; it is now ready for confirmation".to_string()
            }
            Refusal::OwnCard => "an agent does not complete the card it is working on; leave it \
                                 where it is and end your answer with FINISHED, or with \
                                 NOT_FINISHED: and why"
                .to_string(),
            Refusal::Check { outcome, .. } => match outcome {
                CheckOutcome::Passed => "the build check passed".to_string(),
                CheckOutcome::Failed {
                    exit_code: Some(code),
                } => format!("the build check failed (exit code {code})"),
                CheckOutcome::Failed { exit_code: None } => {
                    "the build check failed (it ended without an exit code)".to_string()
                }
                CheckOutcome::TimedOut => "the build check timed out and was stopped".to_string(),
                CheckOutcome::NotStarted(why) => {
                    format!("the build check could not be started: {why}")
                }
            },
        }
    }

    /// One line for errors.
    pub fn message(&self) -> String {
        match self {
            Refusal::Readiness(hold) => hold.message(),
            Refusal::Workflow(_) => format!("move refused: {}", self.summary()),
            _ => format!("completion refused: {}", self.summary()),
        }
    }

    fn comment(&self, identifier: &str, column: &str) -> String {
        if let Refusal::Confirmation { note } = self {
            return format!(
                "[Aurora] {identifier} is ready for confirmation. Only a person can move it to \
                 {column}; the card stays where it is.\n\nWhat to look at:\n{note}"
            );
        }
        let mut body = format!(
            "[Aurora] Moving {identifier} to {column} was refused: {}. The card stays where it is.",
            self.summary()
        );
        if let Refusal::Check {
            tail, truncated, ..
        } = self
            && !tail.trim().is_empty()
        {
            body.push_str(if *truncated {
                "\n\nEnd of the output:\n```\n"
            } else {
                "\n\nOutput:\n```\n"
            });
            body.push_str(tail.trim_end());
            body.push_str("\n```");
        }
        body
    }
}

/// Proof that the check passed for one move; only [`settle_move`] makes it.
#[derive(Debug)]
pub struct Passed(());

impl Passed {
    /// For the move that follows a review: Aurora checked before it merged.
    pub(crate) fn by_review() -> Passed {
        Passed(())
    }
}

/// Which rule, other than the check, keeps the card from being completed.
pub(crate) fn unmet(
    conn: &Connection,
    project: &Project,
    issue_id: i64,
    policy: &Policy,
) -> Result<Option<String>, StoreError> {
    if policy.require_blockers_done && !open_blockers(conn, project, issue_id)?.is_empty() {
        return Ok(Some("cards that block this one are not done".into()));
    }
    if policy.require_artifacts_approved && !artifact_review::unapproved(conn, issue_id)?.is_empty()
    {
        return Ok(Some("artifacts of the card are not approved".into()));
    }
    Ok(None)
}

/// What deciding a move came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// No rule applies.
    Free,
    /// A person moves the card and a rule was on: it goes through, flagged.
    Bypass,
    Refuse(Refusal),
    /// The agent may move the card once this check passes.
    Check(CheckSpec),
}

struct Column {
    name: String,
    state: StateType,
}

fn column_of(conn: &Connection, id: i64) -> Result<Option<Column>, StoreError> {
    Ok(conn
        .query_row(
            "SELECT name, state_type FROM \"column\" WHERE id = ?1",
            [id],
            |row| {
                Ok(Column {
                    name: row.get(0)?,
                    state: row.get(1)?,
                })
            },
        )
        .optional()?)
}

fn open_blockers(
    conn: &Connection,
    project: &Project,
    issue_id: i64,
) -> Result<Vec<OpenBlocker>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT b.number, b.title, c.name
         FROM issue_link l
         JOIN issue b ON b.id = l.from_issue_id
         JOIN \"column\" c ON c.id = b.column_id
         WHERE l.kind = 'blocks' AND l.to_issue_id = ?1
           AND b.archived = 0 AND c.state_type <> 'completed'
         ORDER BY b.number",
    )?;
    let rows = stmt
        .query_map([issue_id], |row| {
            Ok(OpenBlocker {
                identifier: format!("{}-{}", project.key, row.get::<_, i64>(0)?),
                title: row.get(1)?,
                column: row.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Whether a run of `actor` is at work on the card right now.
fn working_on(conn: &Connection, actor: &Principal, issue_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run r JOIN agent a ON a.id = r.agent_id
                        WHERE r.issue_id = ?1 AND a.user_id = ?2 AND r.question_id IS NULL
                          AND r.status IN ('starting', 'running'))",
        [issue_id, actor.user_id],
        |row| row.get(0),
    )?)
}

/// Decides whether `actor` may move `issue_id` from `from_column` to
/// `to_column`. Only a move *into* a completed column from outside one is
/// governed.
fn plan(
    conn: &Connection,
    actor: &Principal,
    project: &Project,
    issue_id: i64,
    from_column: i64,
    to_column: i64,
) -> Result<Plan, StoreError> {
    let (Some(to), Some(from)) = (column_of(conn, to_column)?, column_of(conn, from_column)?)
    else {
        return Ok(Plan::Free);
    };
    // First, so that no check is run and no person is asked for a move a
    // workflow refuses anyway.
    let refused = move_rules::refusing_move(
        conn,
        project.id,
        issue_id,
        from_column,
        to_column,
        actor.user_id,
    )?;
    if !refused.is_empty() {
        return Ok(Plan::Refuse(Refusal::Workflow(refused)));
    }
    if to.state != StateType::Completed || from.state == StateType::Completed {
        return Ok(Plan::Free);
    }
    let policy = policy_of(conn, project.id)?;
    if actor.role != Role::Agent {
        return Ok(if policy.active() {
            Plan::Bypass
        } else {
            Plan::Free
        });
    }
    // A card a person must confirm goes on below instead: it is refused too,
    // and the agent's note on what to look at is kept.
    if working_on(conn, actor, issue_id)?
        && !confirmation::stops_move(conn, actor, project.id, issue_id, from_column, to_column)?
    {
        return Ok(Plan::Refuse(Refusal::OwnCard));
    }
    if policy.require_blockers_done {
        let open = open_blockers(conn, project, issue_id)?;
        if !open.is_empty() {
            return Ok(Plan::Refuse(Refusal::Blockers(open)));
        }
    }
    if policy.require_artifacts_approved {
        let open = artifact_review::unapproved(conn, issue_id)?;
        if !open.is_empty() {
            return Ok(Plan::Refuse(Refusal::Artifacts(open)));
        }
    }
    if policy.require_check
        && let Some(command) = policy.check_command
    {
        // The check comes first so a person is only asked to look at work that builds.
        return Ok(Plan::Check(CheckSpec {
            command,
            dir: policy.check_dir,
            timeout_seconds: policy.check_timeout_seconds,
            work: work_of(conn, actor, project, issue_id)?,
        }));
    }
    if confirmation::stops_move(conn, actor, project.id, issue_id, from_column, to_column)? {
        return Ok(Plan::Refuse(Refusal::Confirmation {
            note: String::new(),
        }));
    }
    Ok(Plan::Free)
}

/// What the server should do before it writes the move of `number`: nothing,
/// refuse, or run a check. A read; the answer is re-derived by
/// [`settle_move`] in the transaction that writes.
pub fn plan_move(
    conn: &Connection,
    actor: &Principal,
    project_key: &str,
    number: i64,
    to_column: i64,
) -> Result<(Plan, i64), StoreError> {
    let project = get_project(conn, project_key)?;
    let (issue_id, from_column) = issue_at(conn, &project, number)?;
    let plan = plan(conn, actor, &project, issue_id, from_column, to_column)?;
    Ok((plan, from_column))
}

fn issue_at(conn: &Connection, project: &Project, number: i64) -> Result<(i64, i64), StoreError> {
    conn.query_row(
        "SELECT id, column_id FROM issue WHERE project_id = ?1 AND number = ?2",
        [project.id, number],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .optional()?
    .ok_or_else(|| crate::projects::not_found("issue"))
}

/// Used by [`issues::move_issue_with`]: the note for the move event, or the
/// refusal as an error when the move may not happen without more evidence.
#[allow(clippy::too_many_arguments)]
pub(crate) fn guard_move(
    conn: &Connection,
    now: i64,
    actor: &Principal,
    project: &Project,
    issue_id: i64,
    from_column: i64,
    to_column: i64,
    passed: Option<Passed>,
) -> Result<Option<Value>, StoreError> {
    let mut note = match plan(conn, actor, project, issue_id, from_column, to_column)? {
        Plan::Free => None,
        Plan::Bypass if passed.is_some() => Some(json!({ "review": "passed" })),
        Plan::Bypass => Some(json!({ "bypassed": true })),
        Plan::Refuse(refusal) => return Err(conflict(refusal.message())),
        Plan::Check(_) => match passed {
            Some(Passed(())) => {
                if confirmation::stops_move(
                    conn,
                    actor,
                    project.id,
                    issue_id,
                    from_column,
                    to_column,
                )? {
                    return Err(conflict(
                        Refusal::Confirmation {
                            note: String::new(),
                        }
                        .message(),
                    ));
                }
                Some(json!({ "check": "passed" }))
            }
            None => {
                return Err(conflict(
                    "completion refused: the project requires a passing build check \
                     before an agent completes a card",
                ));
            }
        },
    };
    if actor.role != Role::Agent
        && entering_completed(conn, from_column, to_column)?
        && confirmation::confirmed_by_move(conn, now, issue_id)?
    {
        let map = note.get_or_insert_with(|| json!({}));
        if let Some(map) = map.as_object_mut() {
            map.insert("confirmed".into(), json!(true));
        }
    }
    Ok(note)
}

fn entering_completed(conn: &Connection, from: i64, to: i64) -> Result<bool, StoreError> {
    let into = column_of(conn, to)?.is_some_and(|c| c.state == StateType::Completed);
    let out_of = column_of(conn, from)?.is_some_and(|c| c.state == StateType::Completed);
    Ok(into && !out_of)
}

/// A new card cannot have passed a check: an agent may not create one in a
/// completed column while the check is required.
pub(crate) fn guard_create(
    conn: &Connection,
    actor: &Principal,
    project: &Project,
    column_id: i64,
) -> Result<(), StoreError> {
    if actor.role != Role::Agent {
        return Ok(());
    }
    let completed = column_of(conn, column_id)?.is_some_and(|c| c.state == StateType::Completed);
    if completed && policy_of(conn, project.id)?.require_check {
        return Err(conflict(
            "completion refused: the project requires a passing build check; \
             create the card in another column and move it",
        ));
    }
    Ok(())
}

/// The evidence a check gave for moving a card that was in `from_column`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Evidence {
    pub from_column: i64,
    pub result: CheckResult,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Settled {
    Moved(Box<IssueDetail>),
    Refused(Refusal),
}

/// Writes the outcome of a move in one transaction: the move when the rules
/// are met, or the refusal (a comment and an event) when they are not. The
/// decision is made again here, so a card that was edited, moved or got a new
/// blocker while a check ran is judged as it is now. `evidence` is what a
/// check gave; without it a move that needs a check is a conflict, as is
/// evidence for a card that has moved since.
#[allow(clippy::too_many_arguments)]
pub fn settle_move(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project_key: &str,
    number: i64,
    target: MoveTarget,
    evidence: Option<Evidence>,
    note: Option<&str>,
) -> Result<Settled, StoreError> {
    let project = get_project(tx, project_key)?;
    let (issue_id, from_column) = issue_at(tx, &project, number)?;
    let mut passed = None;
    let gate = intake::judge(
        tx,
        actor,
        &project,
        issue_id,
        Some(from_column),
        target.column_id,
        target.skip_reason.as_deref(),
    )?;
    if let Gate::Held(hold) = &gate {
        intake::record(
            tx,
            now,
            actor,
            project.id,
            issue_id,
            target.column_id,
            &gate,
        )?;
        return Ok(Settled::Refused(Refusal::Readiness(hold.clone())));
    }
    let ask_person = |tx: &Transaction<'_>| -> Result<Settled, StoreError> {
        let note = confirmation::clean_note(note)?;
        confirmation::mark_ready(tx, now, issue_id, &note)?;
        let refusal = Refusal::Confirmation { note };
        record_refusal(
            tx,
            now,
            actor,
            &project,
            issue_id,
            number,
            target.column_id,
            &refusal,
        )?;
        Ok(Settled::Refused(refusal))
    };
    match plan(tx, actor, &project, issue_id, from_column, target.column_id)? {
        Plan::Refuse(Refusal::Confirmation { .. }) => return ask_person(tx),
        Plan::Refuse(refusal) => {
            record_refusal(
                tx,
                now,
                actor,
                &project,
                issue_id,
                number,
                target.column_id,
                &refusal,
            )?;
            return Ok(Settled::Refused(refusal));
        }
        Plan::Check(_) => {
            let Some(evidence) = evidence else {
                return Err(conflict(
                    "the project's completion rules changed; repeat the request",
                ));
            };
            if evidence.from_column != from_column {
                return Err(conflict(
                    "the card was moved while its check ran; repeat the request",
                ));
            }
            match evidence.result.outcome {
                CheckOutcome::Passed => {
                    if confirmation::stops_move(
                        tx,
                        actor,
                        project.id,
                        issue_id,
                        from_column,
                        target.column_id,
                    )? {
                        return ask_person(tx);
                    }
                    passed = Some(Passed(()));
                }
                outcome => {
                    let refusal = Refusal::Check {
                        outcome,
                        tail: evidence.result.tail,
                        truncated: evidence.result.truncated,
                    };
                    record_refusal(
                        tx,
                        now,
                        actor,
                        &project,
                        issue_id,
                        number,
                        target.column_id,
                        &refusal,
                    )?;
                    return Ok(Settled::Refused(refusal));
                }
            }
        }
        Plan::Free | Plan::Bypass => {}
    }
    let detail = issues::move_issue_with(tx, now, actor, project_key, number, target, passed)?;
    Ok(Settled::Moved(Box::new(detail)))
}

#[allow(clippy::too_many_arguments)]
fn record_refusal(
    tx: &Transaction<'_>,
    now: i64,
    actor: &Principal,
    project: &Project,
    issue_id: i64,
    number: i64,
    to_column: i64,
    refusal: &Refusal,
) -> Result<(), StoreError> {
    let column = column_of(tx, to_column)?.map_or_else(String::new, |c| c.name);
    let identifier = format!("{}-{number}", project.key);
    // A person is told in the answer; only an agent leaves a comment.
    if !matches!(refusal, Refusal::Workflow(_)) || actor.role == Role::Agent {
        comments::add_comment(
            tx,
            now,
            actor,
            &project.key,
            number,
            NewComment {
                body: refusal.comment(&identifier, &column),
                parent: None,
            },
        )?;
    }
    let mut payload = refusal.to_json();
    if let Some(map) = payload.as_object_mut() {
        // The output is in the comment; the log keeps the facts.
        map.remove("output_tail");
        map.insert("to_column_id".into(), json!(to_column));
    }
    emit(
        tx,
        now,
        actor,
        project.id,
        "issue",
        issue_id,
        match refusal {
            Refusal::Confirmation { .. } => "issue.ready_for_confirmation",
            Refusal::Workflow(_) => "issue.move_refused",
            _ => "issue.completion_refused",
        },
        &payload,
    )
}
