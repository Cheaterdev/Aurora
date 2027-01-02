//! Runs: one start of an agent process on one issue.
//!
//! The store only keeps the record; the process itself is the runner's
//! business (`crates/aurora/src/runner`). A run goes
//! `[queued ->] starting -> running -> succeeded | failed | interrupted |
//! canceled`; a run that never got a process (the template is invalid, the
//! command is missing) goes `starting -> failed`, and one whose first message
//! cannot even be rendered is created already `failed`. `interrupted` is what a
//! crash or a stop of the server leaves behind for a run that was active
//! (`starting` or `running`); a `queued` run is never interrupted, it waits.
//!
//! # The queue
//!
//! [`create_run`] given [`Limits`] decides inside its own transaction whether
//! the run may start now: the number of `starting` and `running` runs must be
//! below the global limit and below the agent's `max_concurrent`, and no older
//! queued run may be eligible to go first. Otherwise the run is created
//! `queued`: it records who or what asked (reason, trigger event, actor,
//! comment, manual message and base branch) and holds **no process, key,
//! working copy or transcript**. [`schedule`] promotes queued runs oldest
//! first (an agent at its limit is skipped, not waited for) and re-checks each
//! one before it starts: a disabled agent, a removed project access or an
//! archived issue ends the queued run `canceled` with the reason. The first
//! message of a promoted run is rendered by the runner in the promoting
//! transaction, so it sees the issue as it is then.
//!
//! A queued run is the pending intent for its issue and counts as active for
//! the one-active-run rule: a second trigger for the issue is dropped, exactly
//! as for a running one. The cap on queued runs per agent is
//! [`Limits::max_queued_per_agent`]; a trigger beyond it is refused with
//! [`QUEUE_FULL`].
//!
//! # Rules the database and this module enforce
//!
//! * **One active run per issue**: a partial unique index over
//!   `status IN ('queued', 'starting', 'running')`. Creating a second is
//!   `Conflict`.
//! * **One run per (trigger event, agent)**: the runner is told about an event
//!   at least once, so a redelivered event finds its run
//!   ([`Created::duplicate`]) instead of making another.
//! * **The per-run key dies with the run.** [`create_run`] mints a write key
//!   for the agent's user named `run-<id>` in the same transaction as the row,
//!   and [`finish_run`] revokes it in the transaction that ends the run, so a
//!   run that is active always has a live key and a finished one never has.
//! * **`boot_id` names the server lifetime that owns an active run.**
//!   [`reconcile_startup`] marks every active run of another boot `interrupted`
//!   before the runner consumes anything.
//!
//! # Start-up reconciliation
//!
//! The runner first looks at the process of every leftover active run
//! ([`leftover_runs`]: pid and `pid_started_at`, kills it only when its creation
//! time still matches) and then calls [`reconcile_startup_with`] with what it
//! found. That one transaction marks each run `interrupted`, records `reaped`,
//! comments on the issue as the run's agent and moves a card that is still in a
//! `started` column back to the first `unstarted` one. Runs that end any other
//! way (cancel, timeout, failure, a clean shutdown) get none of this: a person
//! sees those happen. Nothing is ever restarted.
//!
//! # Secrets
//!
//! The first message and the captured output can hold secrets (a person's
//! edited message, whatever the process printed). They live in the row only:
//! [`Run`] has neither, [`RunDetail`] has both and is for owner and members.
//! **No event ever carries them.**
//!
//! # Events
//!
//! Entity kind `run`, the run's id as entity id, the issue's project on the
//! event, written in the transaction of the change. The actor is the person who
//! asked (a manual start, a cancel) and absent for the system:
//!
//! * `run.created` `{agent_id, issue: {number, identifier}, reason,
//!   trigger_event_id, template_source, branch, worktree_state, queued}`
//!   (`queued: true` for a run that waits; its `branch` is null until promoted)
//! * `run.promoted` `{branch, worktree_state}`: `queued` to `starting`, in the
//!   transaction that also mints the key and plans the working copy
//! * `run.started` `{pid}`
//! * `run.finished` `{status, exit_code, error?, worktree_state?, has_changes?,
//!   transcript_bytes?}` (`transcript_bytes` is the size of the transcript file
//!   when the runner finished it, absent when the run was canceled by a person:
//!   the cancel is committed before the process is stopped, see below). The
//!   replay reads only `status`, so the additive fields change nothing there.
//!   `duration_ms` (measured), `usage: {input_tokens, output_tokens,
//!   cost_micros}` (only what the agent reported) and `budget_stop: {limit,
//!   max, observed}` (a run the runner stopped over a budget limit, status
//!   `canceled`) are added when they exist.
//! * `run.limit_hit` `{agent_id, issue_id, reset_at, at}`: the model provider's
//!   usage limit ended the run (status `canceled`, `limit_hit: {reset_at}` also
//!   in `run.finished`). `reset_at` is milliseconds, or null when the provider
//!   did not say. Written in the transaction that ends the run, after
//!   `run.finished`; a consumer may see it twice and must tolerate that.
//!
//! The per-run key's own `key.created` and `key.revoked` events (actor: the
//! agent's user) are written in the same transactions.
//!
//! # The working copy
//!
//! A project with a repository gives each run of an agent without an explicit
//! `work_dir` its own git worktree. [`create_run`] only *plans* it, in the
//! transaction that creates the run: the path (`<data folder>/worktrees/<run
//! id>`) and the branch (`aurora/<KEY>-<n>-run<id>`, see [`branch_name`]) are
//! functions of the run's id, so the first message can name them before git
//! has run. The state is then `created`. The runner makes the worktree,
//! records the base it resolved ([`set_worktree_base`]) and, when the run
//! ends, inspects it and passes what it found in [`Outcome::worktree`], which
//! [`finish_run`] stores in the same transaction as the end of the run.
//! `removed` means it had no changes and was deleted; `kept` means it has
//! changes (or nobody could tell) and stays. **Nothing here ever decides to
//! delete a working copy that has changes.** A run that ends without anyone
//! having inspected its working copy (a crash, the shutdown sweep, a panic) is
//! recorded `kept` with a note, and start-up reconciliation turns every
//! leftover `created` into `kept` without touching the disk. A run canceled by
//! a person is finished before its process is stopped, so its working copy is
//! settled a moment later by [`record_worktree`] (no event; the row is the
//! authority).
//!
//! # The transcript
//!
//! The output of the process is kept in full, up to a cap, in an append-only
//! file per run ([`transcript_path`]) that the runner writes while the process
//! runs. The row only records what the file held when it was finished:
//! `transcript_bytes` and `transcript_truncated`, set by [`finish_run`] (from
//! [`Outcome::transcript`]) or, for a run a person canceled, a moment later by
//! [`record_transcript`]. **No event is written per chunk.** A crash leaves
//! the columns at 0 and the file as it was; nothing reconciles the file.

use std::collections::HashMap;

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params, params_from_iter};
use serde::Serialize;
use serde_json::json;

use crate::StoreError;
use crate::agents;
use crate::areas;
use crate::auth::{self, Principal, Role, Scope};
use crate::blocker_hold;
use crate::changes;
use crate::comments::{self, NewComment};
use crate::contexts;
use crate::coordinator;
use crate::cycles;
use crate::gates;
use crate::issues::{self, MoveTarget};
use crate::notifications;
use crate::outcome::{self, Refused, RepoEvidence, RunOutcome, Statement};
use crate::projects::{StateType, conflict, emit_as, invalid, not_found, refusal};
use crate::workflow_engine::{RunStep, step_columns, step_row};
use crate::workflow_marks::ItemMark;
use crate::workflow_plan::PlanVerdict;

/// Whether the agent `a` is at its limit of runs at once. A copy counts with
/// the agent it was copied from (`shares_limits_of`), under the lower limit. A
/// build of a team's base counts like a run.
macro_rules! agent_full {
    () => {
        "((SELECT COUNT(*) FROM run x JOIN agent xa ON xa.id = x.agent_id
           WHERE COALESCE(xa.shares_limits_of, xa.id) = COALESCE(a.shares_limits_of, a.id)
             AND x.status IN ('starting', 'running'))
          + (SELECT COUNT(*) FROM team_base_build y JOIN agent ya ON ya.id = y.agent_id
             WHERE COALESCE(ya.shares_limits_of, ya.id) = COALESCE(a.shares_limits_of, a.id)
               AND y.state = 'running')
          >= MIN(a.max_concurrent, COALESCE(
                 (SELECT h.max_concurrent FROM agent h WHERE h.id = a.shares_limits_of),
                 a.max_concurrent)))"
    };
}

/// The name of the cursor of the consumer that starts the runs events ask for.
pub const CONSUMER: &str = "runner";

/// The last this many bytes of output are kept.
pub const OUTPUT_TAIL_BYTES: usize = 64 * 1024;
/// A first message may be this long when a person edits it.
pub const MAX_MESSAGE_CHARS: usize = 200_000;
const MAX_ERROR_CHARS: usize = 500;
pub const DEFAULT_LIMIT: i64 = 50;
pub const MAX_LIMIT: i64 = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    Queued,
    Starting,
    Running,
    Succeeded,
    Failed,
    Interrupted,
    Canceled,
}

impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            RunStatus::Queued => "queued",
            RunStatus::Starting => "starting",
            RunStatus::Running => "running",
            RunStatus::Succeeded => "succeeded",
            RunStatus::Failed => "failed",
            RunStatus::Interrupted => "interrupted",
            RunStatus::Canceled => "canceled",
        }
    }

    pub fn parse(text: &str) -> Option<RunStatus> {
        Some(match text {
            "queued" => RunStatus::Queued,
            "starting" => RunStatus::Starting,
            "running" => RunStatus::Running,
            "succeeded" => RunStatus::Succeeded,
            "failed" => RunStatus::Failed,
            "interrupted" => RunStatus::Interrupted,
            "canceled" => RunStatus::Canceled,
            _ => return None,
        })
    }

    /// Not finished: queued, starting or running.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            RunStatus::Queued | RunStatus::Starting | RunStatus::Running
        )
    }

    /// Holds a slot of the limits: starting or running (a queued run does not).
    pub fn holds_slot(self) -> bool {
        matches!(self, RunStatus::Starting | RunStatus::Running)
    }
}

impl ToSql for RunStatus {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.as_str().to_sql()
    }
}

impl FromSql for RunStatus {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str()?;
        RunStatus::parse(text).ok_or_else(|| FromSqlError::Other(format!("status {text}").into()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunReason {
    Assigned,
    Mentioned,
    Manual,
}

impl RunReason {
    pub fn as_str(self) -> &'static str {
        match self {
            RunReason::Assigned => "assigned",
            RunReason::Mentioned => "mentioned",
            RunReason::Manual => "manual",
        }
    }

    pub fn parse(text: &str) -> Option<RunReason> {
        Some(match text {
            "assigned" => RunReason::Assigned,
            "mentioned" => RunReason::Mentioned,
            "manual" => RunReason::Manual,
            _ => return None,
        })
    }
}

impl ToSql for RunReason {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.as_str().to_sql()
    }
}

impl FromSql for RunReason {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str()?;
        RunReason::parse(text).ok_or_else(|| FromSqlError::Other(format!("reason {text}").into()))
    }
}

/// What became of a run's working copy; see the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WorktreeState {
    None,
    Created,
    Removed,
    Kept,
}

impl WorktreeState {
    pub fn as_str(self) -> &'static str {
        match self {
            WorktreeState::None => "none",
            WorktreeState::Created => "created",
            WorktreeState::Removed => "removed",
            WorktreeState::Kept => "kept",
        }
    }

    pub fn parse(text: &str) -> Option<WorktreeState> {
        Some(match text {
            "none" => WorktreeState::None,
            "created" => WorktreeState::Created,
            "removed" => WorktreeState::Removed,
            "kept" => WorktreeState::Kept,
            _ => return None,
        })
    }
}

impl ToSql for WorktreeState {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.as_str().to_sql()
    }
}

impl FromSql for WorktreeState {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        let text = value.as_str()?;
        WorktreeState::parse(text)
            .ok_or_else(|| FromSqlError::Other(format!("worktree state {text}").into()))
    }
}

/// What a run left in its working copy, found by the runner before the run is
/// finished. Counts are capped at [`MAX_COUNT`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeEnd {
    pub state: WorktreeState,
    pub has_changes: bool,
    pub changed_files: i64,
    pub ahead: i64,
    pub note: Option<String>,
    /// The files that were changed (repository-relative, `/` separators), at
    /// most [`areas::MAX_CHANGED_PATHS`]; empty when nobody listed them.
    pub files: Vec<String>,
    /// `files` is not the whole list: cut at its cap, or not all of it could
    /// be read.
    pub files_cut: bool,
    /// The state of the repository, when git could say.
    pub evidence: Option<RepoEvidence>,
}

/// Counts of changed files and commits are bounded.
pub const MAX_COUNT: i64 = 1_000_000;
const MAX_NOTE_CHARS: usize = 300;

/// The notes of a kept copy nobody has looked at.
const NOT_INSPECTED: &str = "the working copy was not inspected when the run ended";
const STOPPED_BEFORE_INSPECTION: &str = "the server stopped before the working copy was inspected";

/// The note of a copy [`record_inspection`] found nothing changed in.
pub const INSPECTED_CLEAN: &str = "inspected after the server restarted: no changes";

impl WorktreeEnd {
    /// There never was a working copy (it could not be created).
    pub fn none(note: impl Into<String>) -> WorktreeEnd {
        WorktreeEnd {
            state: WorktreeState::None,
            has_changes: false,
            changed_files: 0,
            ahead: 0,
            note: Some(note.into()),
            files: Vec::new(),
            files_cut: false,
            evidence: None,
        }
    }

    /// No changes: the folder and the branch were deleted.
    pub fn removed() -> WorktreeEnd {
        WorktreeEnd {
            state: WorktreeState::Removed,
            has_changes: false,
            changed_files: 0,
            ahead: 0,
            note: None,
            files: Vec::new(),
            files_cut: false,
            evidence: None,
        }
    }

    /// The folder and the branch stay. `has_changes` is false only when nobody
    /// could tell (then `note` says why).
    pub fn kept(
        has_changes: bool,
        changed_files: i64,
        ahead: i64,
        note: Option<String>,
    ) -> WorktreeEnd {
        WorktreeEnd {
            state: WorktreeState::Kept,
            has_changes,
            changed_files: changed_files.clamp(0, MAX_COUNT),
            ahead: ahead.clamp(0, MAX_COUNT),
            note,
            files: Vec::new(),
            files_cut: false,
            evidence: None,
        }
    }

    pub fn with_evidence(mut self, evidence: RepoEvidence) -> WorktreeEnd {
        self.evidence = Some(evidence);
        self
    }

    /// Adds the list of changed files (cut to [`areas::MAX_CHANGED_PATHS`]).
    pub fn with_files(mut self, mut files: Vec<String>, cut: bool) -> WorktreeEnd {
        self.files_cut = cut || files.len() > areas::MAX_CHANGED_PATHS;
        files.truncate(areas::MAX_CHANGED_PATHS);
        self.files = files;
        self
    }

    fn not_inspected() -> WorktreeEnd {
        WorktreeEnd::kept(false, 0, 0, Some(NOT_INSPECTED.to_string()))
    }
}

/// How many files a run changed against its base, committed ones included.
/// `changed_files` counts only what was left uncommitted; the list of paths has
/// both, but may be missing or cut.
pub(crate) fn files_in(listed: usize, uncommitted: i64) -> i64 {
    i64::try_from(listed)
        .unwrap_or(MAX_COUNT)
        .max(uncommitted)
        .min(MAX_COUNT)
}

impl Run {
    /// See [`files_in`]. `changed_files` alone stays the uncommitted count.
    pub fn files_changed(&self) -> i64 {
        files_in(
            self.changed_paths.as_ref().map_or(0, Vec::len),
            self.changed_files,
        )
    }
}

/// A run without its message and output: safe to show to anyone who may see
/// the issue, an agent's key included.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Run {
    pub id: i64,
    pub agent_id: i64,
    /// The agent user's name.
    pub agent: String,
    /// The project key.
    pub project: String,
    /// `KEY-n`.
    pub issue: String,
    pub issue_number: i64,
    pub reason: RunReason,
    pub status: RunStatus,
    pub trigger_event_id: Option<i64>,
    pub pid: Option<i64>,
    pub template_source: Option<String>,
    pub template_id: Option<i64>,
    /// A person wrote or changed the first message.
    pub edited: bool,
    pub exit_code: Option<i64>,
    pub error: Option<String>,
    /// Output older than the last [`OUTPUT_TAIL_BYTES`] was dropped.
    pub output_truncated: bool,
    pub started: Option<i64>,
    pub finished: Option<i64>,
    pub created: i64,
    pub created_by: Option<i64>,
    /// The run's working copy: its folder (absolute), kept for the run's life
    /// and afterwards when it has changes. Empty when there is none.
    pub worktree_path: Option<String>,
    /// The git branch of the working copy.
    pub branch: Option<String>,
    /// The branch the working copy was made from, as resolved when it started.
    pub base_ref: Option<String>,
    /// The full SHA the working copy started from.
    pub base_commit: Option<String>,
    pub worktree_state: WorktreeState,
    /// The working copy had uncommitted or untracked files, or commits, when
    /// the run ended.
    pub has_changes: bool,
    pub changed_files: i64,
    /// Commits the branch is ahead of `base_commit`.
    pub ahead: i64,
    pub worktree_note: Option<String>,
    /// The size of the transcript file when the run ended; 0 when not recorded.
    pub transcript_bytes: i64,
    /// The transcript hit its size cap and the rest of the output is not in it.
    pub transcript_truncated: bool,
    /// When the run was queued; kept after it was promoted. `None` for a run
    /// that started at once.
    pub queued_at: Option<i64>,
    /// 1-based place among all queued runs, oldest first; `None` unless the
    /// run is `queued`. Computed when read.
    pub queue_position: Option<i64>,
    /// What start-up reconciliation found of this run's process when it
    /// marked the run `interrupted`: `killed leftover process <pid>`,
    /// `process already gone`, `pid reused, left alone` or `pid unknown`.
    /// `None` for every other run. Hidden from agents (it names a pid).
    pub reaped: Option<String>,
    /// Tokens the agent reported (all input tokens, cached ones included).
    /// `None` is "not reported", never 0.
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    /// The cost the agent reported, in millionths of a US dollar.
    pub cost_micros: Option<i64>,
    /// The duration the agent reported for itself.
    pub reported_duration_ms: Option<i64>,
    /// Start to end as the runner measured it; `None` for a run that never
    /// started.
    pub duration_ms: Option<i64>,
    /// The budget limit that stopped the run (`cost` or `duration`).
    pub budget_stop: Option<BudgetLimit>,
    /// The run ended because the model provider's usage limit was reached.
    pub limit_hit: bool,
    /// When the provider said that limit resets, milliseconds; `None` when it
    /// did not say.
    pub limit_reset_at: Option<i64>,
    /// The agent context the run used (see `contexts`); `None` for a run
    /// without one.
    pub context_id: Option<i64>,
    /// The run started from the context's saved session.
    pub context_resumed: bool,
    /// For a run in its team's thread on the card (see `threads`), the first
    /// run of that thread; `None` for a run without one.
    pub thread_first_run: Option<i64>,
    /// The run's thread was forked from its team's base.
    pub thread_forked: bool,
    /// Something to know about the run's context: a resume that failed and
    /// started fresh, instructions held back until a person approves them.
    pub context_note: Option<String>,
    /// Why this context: `chosen by hand`, `single-context agent`, a rule or
    /// `default context`.
    pub context_reason: Option<String>,
    /// The name of that context now (it may have been renamed since).
    pub context_name: Option<String>,
    pub project_context_id: Option<i64>,
    pub project_context_revision: Option<i64>,
    pub context_model: Option<String>,
    pub context_effort: Option<String>,
    /// A person released this run from an area hold (see `areas`).
    pub area_override: bool,
    /// The files the run's working copy changed, when they were listed (see
    /// `areas`); `None` when nobody looked.
    pub changed_paths: Option<Vec<String>>,
    /// `changed_paths` is not the whole list.
    pub changed_paths_cut: bool,
    /// How the run ended (see [`crate::outcome`]); `None` until it has.
    pub outcome: Option<RunOutcome>,
    /// A short fixed label saying why.
    pub outcome_reason: Option<String>,
    /// The evidence: `question`, `refused`, `reset_at`, `budget`,
    /// `uncommitted` and `repo`, each only when there is something to say.
    pub outcome_detail: Option<serde_json::Value>,
    /// What the run is doing or did, read from its output (see [`Progress`]).
    pub progress: Progress,
    /// The workflow link that started the run; `None` for every other run.
    pub workflow_step: Option<RunStep>,
    /// The remote worker that claimed the run; `None` for a run of the
    /// server's own runner (see [`crate::remote_runs`]).
    pub worker_id: Option<i64>,
    /// Until when the worker's lease holds, milliseconds.
    pub lease_until: Option<i64>,
    /// When a person asked the worker to stop the run, milliseconds.
    pub cancel_requested: Option<i64>,
    /// A queued run is not started before this time, milliseconds: the
    /// restart of a run that hit the usage limit waits for the reset.
    pub not_before: Option<i64>,
    /// The limited run this run restarts.
    pub restart_of: Option<i64>,
    /// How many restarts in a row this run is; 0 for any other run.
    pub restart_attempt: i64,
    /// The earlier run whose kept working copy this run continues.
    pub continues_run: Option<i64>,
    /// What the first message says about continuing earlier work, or why the
    /// run started fresh although it could have continued.
    pub continue_note: Option<String>,
    /// The files the run attached to its card; filled when one run is read
    /// ([`get_run`]), empty in a list.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<crate::artifacts::RunArtifact>,
}

/// A step of the plan an agent keeps while it works.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct PlanStep {
    pub text: String,
    /// `pending`, `in_progress` or `completed`.
    pub status: String,
}

impl PlanStep {
    pub fn done(&self) -> bool {
        self.status == "completed"
    }
}

/// What the runner read from a run's output while it went: the agent's plan,
/// the lines its file writes and edits changed, and what it did last.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Progress {
    /// `None` when the agent made no plan.
    pub plan: Option<Vec<PlanStep>>,
    pub lines_added: i64,
    pub lines_removed: i64,
    pub files_edited: i64,
    pub activity: Option<String>,
}

/// Plan steps kept, and the characters kept of a step and of the activity.
pub const MAX_PLAN_STEPS: usize = 50;
pub const MAX_PROGRESS_TEXT: usize = 200;

fn clip_text(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(MAX_PROGRESS_TEXT) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_string(),
    }
}

impl Progress {
    /// Within the limits the table keeps.
    fn sane(&self) -> Progress {
        Progress {
            plan: self.plan.as_ref().map(|steps| {
                steps
                    .iter()
                    .take(MAX_PLAN_STEPS)
                    .map(|step| PlanStep {
                        text: clip_text(&step.text),
                        status: match step.status.as_str() {
                            "completed" | "in_progress" => step.status.clone(),
                            _ => "pending".to_string(),
                        },
                    })
                    .collect()
            }),
            lines_added: self.lines_added.max(0),
            lines_removed: self.lines_removed.max(0),
            files_edited: self.files_edited.max(0),
            activity: self
                .activity
                .as_deref()
                .map(clip_text)
                .filter(|text| !text.is_empty()),
        }
    }

    /// The step being worked on (1-based) and the number of steps: the first
    /// step not done, or the last one when all are.
    pub fn plan_place(&self) -> Option<(usize, usize)> {
        let plan = self.plan.as_ref().filter(|steps| !steps.is_empty())?;
        let at = plan
            .iter()
            .position(|step| !step.done())
            .map_or(plan.len(), |i| i + 1);
        Some((at, plan.len()))
    }
}

/// Records what the runner read of a run's progress. Absolute values: a
/// repeated write changes nothing. Returns whether it changed the run.
pub fn record_progress(
    tx: &Transaction<'_>,
    run_id: i64,
    progress: &Progress,
) -> Result<bool, StoreError> {
    let progress = progress.sane();
    // Plain strings serialize without fail.
    let plan = progress
        .plan
        .as_ref()
        .and_then(|steps| serde_json::to_string(steps).ok());
    let changed = tx.execute(
        "UPDATE run SET plan_json = ?1, lines_added = ?2, lines_removed = ?3,
                        files_edited = ?4, activity = ?5
         WHERE id = ?6 AND (plan_json IS NOT ?1 OR lines_added IS NOT ?2
             OR lines_removed IS NOT ?3 OR files_edited IS NOT ?4 OR activity IS NOT ?5)",
        params![
            plan,
            progress.lines_added,
            progress.lines_removed,
            progress.files_edited,
            progress.activity,
            run_id
        ],
    )?;
    Ok(changed > 0)
}

/// A run with the sensitive text. Owner and members only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RunDetail {
    #[serde(flatten)]
    pub run: Run,
    /// The exact first message the process got.
    pub message: String,
    /// The last bytes of stdout and stderr together.
    pub output_tail: String,
}

const RUN_SELECT: &str = concat!(
    "SELECT r.id, r.agent_id, u.name, p.key, i.number, r.reason, r.status,
        r.trigger_event_id, r.pid, r.template_source, r.template_id, r.edited, r.exit_code,
        r.error, r.output_truncated, r.started, r.finished, r.created, r.created_by,
        r.worktree_path, r.branch, r.base_ref, r.base_commit, r.worktree_state, r.has_changes,
        r.changed_files, r.ahead, r.worktree_note,
        r.message, r.output_tail, r.transcript_bytes, r.transcript_truncated, r.queued_at,
        CASE WHEN r.status = 'queued' THEN
            (SELECT COUNT(*) FROM run q WHERE q.status = 'queued'
                AND (q.queued_at < r.queued_at OR (q.queued_at = r.queued_at AND q.id <= r.id)))
        END, r.reaped,
        r.input_tokens, r.output_tokens, r.cost_micros, r.reported_duration_ms, r.duration_ms,
        r.budget_stop, r.context_id, r.context_resumed, r.context_note, r.context_reason,
        COALESCE(r.project_context_name, CASE WHEN cx.project_owned = 0 THEN cx.name END,
                 'deleted context ' || r.context_deleted_name),
        r.limit_hit, r.limit_reset_at, r.area_override, r.changed_paths, r.changed_paths_cut,
        r.outcome, r.outcome_reason, r.outcome_detail, r.repo_evidence,
        r.plan_json, r.lines_added, r.lines_removed, r.files_edited, r.activity, ",
    step_columns!(),
    ", r.project_context_id, r.project_context_revision, r.context_model, r.context_effort,
        r.worker_id, r.lease_until, r.cancel_requested, r.not_before, r.restart_of,
        r.restart_attempt, r.continues_run, r.continue_note,
        (SELECT MIN(x.id) FROM run x JOIN card_thread t ON t.session_id = x.context_id
         WHERE x.context_id = r.context_id),
        EXISTS (SELECT 1 FROM card_thread t
         WHERE t.session_id = r.context_id AND t.base_session IS NOT NULL)
     FROM run r
     LEFT JOIN agent_context cx ON cx.id = r.context_id
     JOIN agent a ON a.id = r.agent_id
     JOIN user u ON u.id = a.user_id
     JOIN issue i ON i.id = r.issue_id
     JOIN project p ON p.id = r.project_id"
);

fn run_row(row: &Row<'_>) -> rusqlite::Result<RunDetail> {
    let key: String = row.get(3)?;
    let number: i64 = row.get(4)?;
    Ok(RunDetail {
        run: Run {
            id: row.get(0)?,
            agent_id: row.get(1)?,
            agent: row.get(2)?,
            issue: format!("{key}-{number}"),
            project: key,
            issue_number: number,
            reason: row.get(5)?,
            status: row.get(6)?,
            trigger_event_id: row.get(7)?,
            pid: row.get(8)?,
            template_source: row.get(9)?,
            template_id: row.get(10)?,
            edited: row.get(11)?,
            exit_code: row.get(12)?,
            error: row.get(13)?,
            output_truncated: row.get(14)?,
            started: row.get(15)?,
            finished: row.get(16)?,
            created: row.get(17)?,
            created_by: row.get(18)?,
            worktree_path: row.get(19)?,
            branch: row.get(20)?,
            base_ref: row.get(21)?,
            base_commit: row.get(22)?,
            worktree_state: row.get(23)?,
            has_changes: row.get(24)?,
            changed_files: row.get(25)?,
            ahead: row.get(26)?,
            worktree_note: row.get(27)?,
            transcript_bytes: row.get(30)?,
            transcript_truncated: row.get(31)?,
            queued_at: row.get(32)?,
            queue_position: row.get(33)?,
            reaped: row.get(34)?,
            input_tokens: row.get(35)?,
            output_tokens: row.get(36)?,
            cost_micros: row.get(37)?,
            reported_duration_ms: row.get(38)?,
            duration_ms: row.get(39)?,
            budget_stop: row.get(40)?,
            context_id: row.get(41)?,
            context_resumed: row.get(42)?,
            context_note: row.get(43)?,
            context_reason: row.get(44)?,
            context_name: row.get(45)?,
            limit_hit: row.get(46)?,
            limit_reset_at: row.get(47)?,
            area_override: row.get(48)?,
            changed_paths: row
                .get::<_, Option<String>>(49)?
                .and_then(|raw| serde_json::from_str(&raw).ok()),
            changed_paths_cut: row.get(50)?,
            outcome: row.get(51)?,
            outcome_reason: row.get(52)?,
            outcome_detail: outcome::detail(
                row.get::<_, Option<String>>(53)?.as_deref(),
                row.get::<_, Option<String>>(54)?.as_deref(),
                (
                    row.get::<_, Option<String>>(22)?.as_deref(),
                    row.get::<_, Option<String>>(21)?.as_deref(),
                ),
                row.get::<_, Option<String>>(20)?.as_deref(),
            ),
            progress: Progress {
                plan: row
                    .get::<_, Option<String>>(55)?
                    .and_then(|raw| serde_json::from_str(&raw).ok()),
                lines_added: row.get(56)?,
                lines_removed: row.get(57)?,
                files_edited: row.get(58)?,
                activity: row.get(59)?,
            },
            workflow_step: step_row(row, 60)?,
            project_context_id: row.get(67)?,
            project_context_revision: row.get(68)?,
            context_model: row.get(69)?,
            context_effort: row.get(70)?,
            worker_id: row.get(71)?,
            lease_until: row.get(72)?,
            cancel_requested: row.get(73)?,
            not_before: row.get(74)?,
            restart_of: row.get(75)?,
            restart_attempt: row.get(76)?,
            continues_run: row.get(77)?,
            continue_note: row.get(78)?,
            thread_first_run: row.get(79)?,
            thread_forked: row.get(80)?,
            artifacts: Vec::new(),
        },
        message: row.get(28)?,
        output_tail: row.get(29)?,
    })
}

pub fn get_run(conn: &Connection, id: i64) -> Result<RunDetail, StoreError> {
    let mut found = conn
        .query_row(&format!("{RUN_SELECT} WHERE r.id = ?1"), [id], run_row)
        .optional()?
        .ok_or_else(|| not_found("run"))?;
    found.run.artifacts = crate::artifacts::attached_by_run(conn, id)?;
    Ok(found)
}

/// A random id for one server lifetime; see the module docs.
pub fn new_boot_id() -> Result<String, StoreError> {
    let mut bytes = [0_u8; 8];
    getrandom::fill(&mut bytes).map_err(|_| StoreError::Random)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// What [`create_run`] needs. The first message is rendered by the caller
/// (`prompt::render_prompt`, or a person's own text) before the transaction.
#[derive(Debug, Clone)]
pub struct NewRun {
    pub agent_id: i64,
    /// The issue is `project` + `number`.
    pub project: String,
    pub number: i64,
    pub reason: RunReason,
    pub trigger_event_id: Option<i64>,
    /// The first message, or `None` when it is rendered in the same
    /// transaction with the run's id (see [`set_message`]).
    pub message: Option<String>,
    pub template_source: Option<String>,
    pub template_id: Option<i64>,
    pub edited: bool,
    pub boot_id: String,
    /// When set the run is recorded as `failed` with this reason and never
    /// gets a process or a key (the first message could not be rendered).
    pub failed: Option<String>,
    /// The server's data folder (absolute, UTF-8). A run of an agent without a
    /// `work_dir` in a project with a repository gets a working copy under it
    /// (see the module docs); `None` plans none.
    pub worktree_root: Option<String>,
    /// Start from this branch instead of the project's `base_branch`.
    pub base_branch: Option<String>,
    /// The comment the first message may refer to; kept on a queued run until
    /// it is promoted.
    pub comment_id: Option<i64>,
    /// `None`: no limits, the run always starts at once (store-level tests).
    pub limits: Option<Limits>,
}

/// What decides between starting a run at once and queueing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// At most this many runs `starting` or `running` at the same time.
    pub max_runs: i64,
    /// At most this many `queued` runs per agent.
    pub max_queued_per_agent: i64,
    /// Queued runs older than this many milliseconds are canceled; 0 for never.
    pub max_queue_wait_ms: i64,
}

impl Limits {
    pub const DEFAULT_MAX_RUNS: i64 = 4;
    pub const DEFAULT_MAX_QUEUED_PER_AGENT: i64 = 20;
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_runs: Limits::DEFAULT_MAX_RUNS,
            max_queued_per_agent: Limits::DEFAULT_MAX_QUEUED_PER_AGENT,
            max_queue_wait_ms: 0,
        }
    }
}

/// The start of the `Conflict` text of a trigger that found its agent's queue
/// full; see [`is_queue_full`].
pub const QUEUE_FULL: &str = "queue full";

/// Whether a `Conflict` text says the agent's queue was full.
pub fn is_queue_full(why: &str) -> bool {
    why.starts_with(QUEUE_FULL)
}

/// The longest branch name [`branch_name`] makes.
pub const MAX_RUN_BRANCH_CHARS: usize = 100;

/// The branch of a run's working copy: `aurora/<KEY>-<number>-run<id>`, every
/// character outside ASCII letters, digits, `-` and `_` in the key replaced by
/// `-`, at most [`MAX_RUN_BRANCH_CHARS`] long (a long key is cut, the number and
/// the run id never are), so it is always a valid git ref name.
pub fn branch_name(key: &str, number: i64, run_id: i64) -> String {
    let suffix = format!("-{number}-run{run_id}");
    let prefix = "aurora/";
    let room = MAX_RUN_BRANCH_CHARS.saturating_sub(prefix.len() + suffix.len());
    let mut key: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .take(room)
        .collect();
    if key.is_empty() {
        key.push('x');
    }
    format!("{prefix}{key}{suffix}")
}

/// The folder of a run's working copy under the data folder `root`.
pub fn worktree_dir(root: &str, run_id: i64) -> String {
    std::path::Path::new(root)
        .join("worktrees")
        .join(run_id.to_string())
        .to_string_lossy()
        .into_owned()
}

/// The result of [`create_run`].
pub struct Created {
    pub run: Run,
    /// The per-run key's secret, shown only here; `None` for a duplicate and
    /// for a run created `failed`.
    pub key: Option<String>,
    /// The (event, agent) pair already had a run: nothing was written.
    pub duplicate: bool,
}

impl std::fmt::Debug for Created {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Created")
            .field("run", &self.run)
            .field("key", &self.key.as_ref().map(|_| "[redacted]"))
            .field("duplicate", &self.duplicate)
            .finish()
    }
}

pub(crate) fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Whether a run of the card waits or works; a question's run is not work on it.
pub fn card_has_active(
    conn: &Connection,
    project_key: &str,
    number: i64,
) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run r
             JOIN issue i ON i.id = r.issue_id JOIN project p ON p.id = i.project_id
             WHERE p.key = ?1 AND i.number = ?2 AND r.question_id IS NULL
               AND r.status IN ('queued', 'starting', 'running'))",
        params![project_key, number],
        |row| row.get(0),
    )?)
}

/// Records a new run and mints its key. `actor` is the user who asked, `None`
/// for the system.
///
/// Errors: the agent does not exist (not found); the agent or its user is
/// disabled, the issue does not exist or its project is not on the agent's
/// allow-list, the message is empty or over [`MAX_MESSAGE_CHARS`] (invalid);
/// the issue already has an active run (conflict). A `(trigger event, agent)`
/// pair that already has a run is not an error: see [`Created::duplicate`].
pub fn create_run(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    new: NewRun,
) -> Result<Created, StoreError> {
    create_run_with(tx, now, actor, new, None)
}

/// [`create_run`] for a run that may use an agent context: `context` is the
/// one the request names (the agent's own and active, else invalid or a
/// conflict); without one a single-context agent uses its only context (see
/// `contexts::choose_context`). A run whose context has another run starting or
/// running waits in the queue (see [`QueueEntry::waiting_on`]) whatever the
/// limits say; one run at a time per context.
pub fn create_run_with(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    new: NewRun,
    context: Option<i64>,
) -> Result<Created, StoreError> {
    create_run_choosing(
        tx,
        now,
        actor,
        new,
        &context.map_or(contexts::Pick::Auto, contexts::Pick::Id),
    )
}

/// [`create_run_with`] where the context is chosen as `contexts::choose_context`
/// says: by a person's pick, else by the agent's rules, and the reason is kept
/// on the run. A rule that names an archived context makes the run `failed` at
/// once (nothing starts) with the reason as its error, and the issue gets one
/// comment from the agent saying so.
pub fn create_run_choosing(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    new: NewRun,
    pick: &contexts::Pick,
) -> Result<Created, StoreError> {
    create(tx, now, actor, new, pick, Kind::Work)
}

/// [`create_run_choosing`] for a run that answers the question of the comment
/// `new.comment_id` (see [`crate::questions`]).
pub fn create_question_run(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    new: NewRun,
    pick: &contexts::Pick,
) -> Result<Created, StoreError> {
    create(tx, now, actor, new, pick, Kind::Question)
}

/// [`create_question_run`] for a run that answers the message
/// `new.comment_id` of the chat `chat_id` (see [`crate::card_chats`]).
pub fn create_chat_run(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    new: NewRun,
    pick: &contexts::Pick,
    chat_id: i64,
) -> Result<Created, StoreError> {
    create(tx, now, actor, new, pick, Kind::Chat(chat_id))
}

/// What a run is for, as far as creating it goes.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Work,
    PlanCheck,
    WholeCheck,
    Question,
    Chat(i64),
}

/// [`create_run_choosing`] for the validator of a workflow's plan. It changes
/// nothing on its card, so it runs on a human team's card too.
pub fn create_plan_check_run(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    new: NewRun,
    pick: &contexts::Pick,
) -> Result<Created, StoreError> {
    create(tx, now, actor, new, pick, Kind::PlanCheck)
}

/// [`create_run_choosing`] for the check of a finished top card (see
/// [`crate::parents`]), the one run that works on a card with subtasks.
pub fn create_whole_check_run(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    new: NewRun,
    pick: &contexts::Pick,
) -> Result<Created, StoreError> {
    create(tx, now, actor, new, pick, Kind::WholeCheck)
}

fn create(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    mut new: NewRun,
    pick: &contexts::Pick,
    kind: Kind,
) -> Result<Created, StoreError> {
    let plan_check = kind == Kind::PlanCheck;
    let chat_id = match kind {
        Kind::Chat(id) => Some(id),
        _ => None,
    };
    let question_id = new
        .comment_id
        .filter(|_| kind == Kind::Question || chat_id.is_some());
    if let Some(event) = new.trigger_event_id {
        let existing: Option<i64> = tx
            .query_row(
                "SELECT id FROM run WHERE trigger_event_id = ?1 AND agent_id = ?2",
                params![event, new.agent_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(id) = existing {
            return Ok(Created {
                run: get_run(tx, id)?.run,
                key: None,
                duplicate: true,
            });
        }
    }
    let agent = agents::agent_config(tx, new.agent_id)?;
    if !agent.enabled {
        return Err(invalid(format!("agent {} is disabled", agent.name)));
    }
    let user = auth::get_user(tx, agent.user_id)?;
    if user.disabled {
        return Err(invalid(format!(
            "the user of agent {} is disabled",
            agent.name
        )));
    }
    if !agent.projects.contains(&new.project) {
        return Err(invalid(format!(
            "agent {} may not access project {}",
            agent.name, new.project
        )));
    }
    let issue: Option<(i64, i64)> = tx
        .query_row(
            "SELECT i.id, p.id FROM issue i JOIN project p ON p.id = i.project_id
             WHERE p.key = ?1 AND i.number = ?2",
            params![new.project, new.number],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((issue_id, project_id)) = issue else {
        return Err(invalid(format!(
            "unknown issue {}-{}",
            new.project, new.number
        )));
    };
    // A mention or a review request asks the agent itself, and is answered.
    if !plan_check
        && kind != Kind::WholeCheck
        && new.reason != RunReason::Mentioned
        && let Some(why) = crate::teams::kept_for_people(tx, issue_id, agent.id)?
    {
        return Err(conflict(why));
    }
    // A question's run only reads and answers: that is talking about the card.
    if question_id.is_none()
        && let Some(why) = crate::idea_state::refusal(tx, issue_id)?
    {
        return Err(conflict(why));
    }
    if kind == Kind::Work
        && new.reason != RunReason::Mentioned
        && let Some(why) = crate::parents::refusal(tx, issue_id)?
    {
        return Err(conflict(why));
    }
    let identifier = format!("{}-{}", new.project, new.number);
    let trigger = new.trigger_event_id;
    if new.failed.is_none()
        && let Some(message) = &new.message
    {
        check_message(message)?;
    }
    let active: Option<i64> = tx
        .query_row(
            "SELECT id FROM run WHERE issue_id = ?1 AND status IN ('queued', 'starting', 'running')
             AND question_id IS NULL",
            [issue_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(active) = active.filter(|_| question_id.is_none()) {
        return Err(conflict(format!(
            "{identifier} already has an active run (run {active})"
        )));
    }

    let mut choice = contexts::Choice::default();
    let mut selected = crate::project_contexts::Selected::default();
    if new.failed.is_none() {
        if let Some(context) =
            crate::project_contexts::resolve(tx, now, actor, &agent, issue_id, project_id)?
        {
            if *pick != contexts::Pick::Auto {
                return Err(invalid(
                    "choose the context on the issue before starting a run",
                ));
            }
            choice.context = context.session_id;
            choice.reason = Some(context.reason.to_string());
            selected = context;
        } else {
            choice = contexts::choose_context(tx, now, actor, agent.id, issue_id, pick)?;
        }
        if let Some(problem) = &choice.problem {
            new.failed = Some(problem.clone());
        }
    }
    let context_id = choice.context;
    let mut queued = false;
    let mut hold: Option<String> = None;
    let mut gate_blocks: Vec<gates::Blocked> = Vec::new();
    if new.failed.is_none() {
        let context_busy = match context_id {
            Some(id) => context_is_busy(tx, id)?,
            None => false,
        } || crate::questions::team_busy(tx, issue_id, agent.id)?;
        let full = match &new.limits {
            Some(limits) => !has_capacity(tx, now, agent.id, limits)?,
            None => false,
        };
        // Like the limits, the gates only apply when the caller runs a queue.
        if new.limits.is_some() && question_id.is_none() {
            let subject = gates::Subject::Issue {
                project_id,
                issue_id,
            };
            let mut decision = gates::evaluate(tx, gates::Operation::StartRun, subject)?;
            // A question or a review request is answered even on a blocked card.
            if new.reason == RunReason::Mentioned {
                decision
                    .blocks
                    .retain(|b| b.gate != blocker_hold::BLOCKER_HOLD_GATE);
            }
            hold = decision.reason();
            gate_blocks = decision.blocks;
        }
        // A run of an agent placed on a worker always waits for a worker to
        // claim it (see `crate::remote_runs`).
        let remote = agent.placement == agents::PLACEMENT_WORKER;
        if context_busy || full || hold.is_some() || remote {
            // Runs waiting for blockers or for a cycle do not fill the queue: a
            // chain of blocked cards, or a planned cycle, can be assigned at once.
            let blocked = gate_blocks.iter().any(|b| {
                b.gate == blocker_hold::BLOCKER_HOLD_GATE || b.gate == cycles::CYCLE_HOLD_GATE
            });
            if let Some(limits) = &new.limits
                && !blocked
            {
                let waiting: i64 = tx.query_row(
                    &format!(
                        "SELECT COUNT(*) FROM run q JOIN agent qa ON qa.id = q.agent_id
                         WHERE COALESCE(qa.shares_limits_of, qa.id) =
                               (SELECT COALESCE(shares_limits_of, id) FROM agent WHERE id = ?1)
                           AND q.status = 'queued' AND NOT {} AND NOT {}",
                        blocker_hold::WAITS,
                        cycles::waits()
                    ),
                    [agent.id],
                    |row| row.get(0),
                )?;
                if waiting >= limits.max_queued_per_agent {
                    return Err(conflict(format!(
                        "{QUEUE_FULL}: agent {} already has {waiting} queued run(s), at most {} are kept",
                        agent.name, limits.max_queued_per_agent
                    )));
                }
            }
            queued = true;
        }
    }
    let (status, finished, error) = match &new.failed {
        Some(error) => (
            RunStatus::Failed,
            Some(now),
            Some(clip(error, MAX_ERROR_CHARS)),
        ),
        None if queued => (RunStatus::Queued, None, None),
        None => (RunStatus::Starting, None, None),
    };
    let (queued_at, comment, requested_branch) = if queued {
        // A chat's run answers no comment.
        let comment = new.comment_id.filter(|_| chat_id.is_none());
        (Some(now), comment, new.base_branch.clone())
    } else {
        (None, None, None)
    };
    tx.execute(
        "INSERT INTO run (agent_id, issue_id, project_id, trigger_event_id, reason, status,
                          boot_id, message, template_source, template_id, edited, error,
                          finished, created, created_by, queued_at, trigger_comment_id,
                          requested_base_branch, context_id, context_reason, project_context_id,
                          project_context_name, project_context_revision, context_model, context_effort,
                          question_id, chat_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
                 ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27)",
        params![
            agent.id,
            issue_id,
            project_id,
            new.trigger_event_id,
            new.reason,
            status,
            new.boot_id,
            redact_keys(new.message.as_deref().unwrap_or("")),
            new.template_source,
            new.template_id,
            new.edited,
            error,
            finished,
            now,
            actor,
            queued_at,
            comment,
            requested_branch,
            context_id,
            choice.reason,
            selected.id,
            selected.name,
            selected.revision,
            selected.model,
            selected.effort,
            question_id,
            chat_id,
        ],
    )
    .map_err(|err| {
        refusal(err, || {
            format!("{identifier} already has an active run, or this event already started one")
        })
    })?;
    let id = tx.last_insert_rowid();
    let tag: Option<i64> = tx.query_row(
        "SELECT context_id FROM issue WHERE id = ?1",
        [issue_id],
        |row| row.get(0),
    )?;
    let area = selected.id.or(tag);
    areas::keep_for_run(tx, id, issue_id, area)?;
    crate::write_limit::keep_for_run(tx, id, area)?;
    if let Some(event) = trigger {
        crate::workflow_engine::inherit_mark(tx, id, event)?;
    }
    // A run handed on while the workflow is paused, or on a card it holds,
    // waits in the queue.
    // The gates above looked at the card's folders, not at the team's own.
    let elsewhere = new.limits.is_some()
        && area != tag
        && !areas::hold_for(tx, project_id, issue_id, Some((now, id)))?.is_empty();
    if new.failed.is_none() && !queued && question_id.is_none() && (elsewhere || held_back(tx, id)?)
    {
        queued = true;
        tx.execute(
            "UPDATE run SET status = 'queued', queued_at = ?1, trigger_comment_id = ?2,
                            requested_base_branch = ?3
             WHERE id = ?4",
            params![now, new.comment_id, new.base_branch, id],
        )?;
    }

    let mut secret = None;
    let mut branch = None;
    let mut worktree_state = WorktreeState::None;
    if new.failed.is_none() && !queued {
        let armed = arm_run(
            tx,
            now,
            &agent,
            id,
            project_id,
            (&new.project, new.number),
            new.worktree_root
                .as_deref()
                .map(|root| CopySource { root, repo: None }),
            new.base_branch.as_deref(),
        )?;
        secret = Some(armed.secret);
        branch = armed.branch;
        worktree_state = armed.worktree_state;
    }
    emit_as(
        tx,
        now,
        actor,
        Some(project_id),
        "run",
        id,
        "run.created",
        &json!({
            "agent_id": agent.id,
            "issue": { "number": new.number, "identifier": identifier },
            "reason": new.reason,
            "trigger_event_id": new.trigger_event_id,
            "template_source": new.template_source,
            "branch": branch,
            "worktree_state": worktree_state,
            "queued": queued,
            "hold": hold,
            "context_id": selected.id.or(context_id),
            "question_id": question_id,
        }),
    )?;
    if !gate_blocks.is_empty() {
        // The card was asked before the run existed; the decision is the run's.
        let decision = gates::Decision {
            operation: gates::Operation::StartRun,
            subject: gates::Subject::Run {
                project_id,
                run_id: id,
            },
            blocks: gate_blocks,
        };
        gates::record(tx, now, actor, &decision, trigger)?;
    }
    if let Some(error) = &error {
        // This run never goes through `finish_run`.
        let reason = "the run could not be started";
        tx.execute(
            "UPDATE run SET outcome = ?1, outcome_reason = ?2 WHERE id = ?3",
            params![RunOutcome::Failed, reason, id],
        )?;
        notifications::add_for_run(tx, now, id, RunOutcome::Failed)?;
        emit_as(
            tx,
            now,
            actor,
            Some(project_id),
            "run",
            id,
            "run.finished",
            &json!({
                "status": "failed",
                "exit_code": null,
                "error": error,
                "outcome": RunOutcome::Failed,
                "outcome_reason": reason,
            }),
        )?;
    }
    if let Some(problem) = &choice.problem {
        comments::add_comment(
            tx,
            now,
            &Principal {
                user_id: agent.user_id,
                role: Role::Agent,
                scope: Scope::Write,
            },
            &new.project,
            new.number,
            NewComment {
                body: format!("[Aurora] Run {id} did not start: {problem}"),
                parent: None,
            },
        )?;
    }
    Ok(Created {
        run: get_run(tx, id)?.run,
        key: secret,
        duplicate: false,
    })
}

/// Replaces anything shaped like an API key (`aur_` and 64 hex digits) with
/// `aur_[redacted]`. The first message is stored as sent, so it must not keep
/// a key a person pasted into it or an issue quoted.
pub(crate) fn redact_keys(text: &str) -> String {
    const MARK: &str = "aur_";
    const KEY_HEX: usize = 64;
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(MARK) {
        out.push_str(&rest[..at]);
        let after = &rest[at + MARK.len()..];
        let hex = after.bytes().take_while(u8::is_ascii_hexdigit).count();
        if hex >= KEY_HEX {
            out.push_str("aur_[redacted]");
            rest = &after[hex..];
        } else {
            out.push_str(MARK);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Whether a run of `agent_id` may start now: both limits have room and no
/// older queued run that could start is waiting (it goes first; the scheduler
/// promotes it on its next pass).
pub(crate) fn has_capacity(
    conn: &Connection,
    now: i64,
    agent_id: i64,
    limits: &Limits,
) -> Result<bool, StoreError> {
    if local_running(conn)? >= limits.max_runs {
        return Ok(false);
    }
    let full: bool = conn.query_row(
        &format!("SELECT {} FROM agent a WHERE a.id = ?1", agent_full!()),
        [agent_id],
        |row| row.get(0),
    )?;
    if full {
        return Ok(false);
    }
    Ok(next_startable(conn, now)?.is_none())
}

/// Runs starting or running on the server itself: the global limit counts
/// these only, a remote worker has limits of its own. Builds of team bases
/// run here and count too.
fn local_running(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT (SELECT COUNT(*) FROM run
                 WHERE status IN ('starting', 'running') AND worker_id IS NULL)
              + (SELECT COUNT(*) FROM team_base_build
                 WHERE state = 'running' AND on_worker = 0)",
        [],
        |row| row.get(0),
    )?)
}

/// Whether the agent is below its limit of runs at once.
pub(crate) fn agent_has_room(conn: &Connection, agent_id: i64) -> Result<bool, StoreError> {
    let full: bool = conn.query_row(
        &format!("SELECT {} FROM agent a WHERE a.id = ?1", agent_full!()),
        [agent_id],
        |row| row.get(0),
    )?;
    Ok(!full)
}

/// A condition on a queued run `q` with its agent `a`: no paused workflow or
/// workflow hold keeps it back, and its agent is below `max_concurrent`.
pub(crate) const NOT_HELD_AND_AGENT_FREE: &str = concat!(
    "NOT EXISTS (SELECT 1 FROM workflow w
                 WHERE w.id = q.workflow_id
                   AND (w.paused_at IS NOT NULL
                        OR EXISTS (SELECT 1 FROM issue_label il
                                   WHERE il.issue_id = q.issue_id
                                     AND il.label_id = w.hold_label)))
     AND NOT ",
    agent_full!()
);

/// A condition on a queued run `q` with its agent `a` at time `now`: the run
/// is not waiting for a time (a restart waits for the usage limit to reset),
/// and, unless it is such a restart, its agent has not hit the usage limit with
/// a reset still ahead, so queued runs do not start only to hit it again.
pub(crate) fn not_waiting(now: i64) -> String {
    format!(
        "(q.not_before IS NULL OR q.not_before <= {now})
           AND (q.restart_of IS NOT NULL OR a.auto_restart = 0 OR NOT EXISTS (
                SELECT 1 FROM run l JOIN agent la ON la.id = l.agent_id
                WHERE COALESCE(la.shares_limits_of, la.id) = COALESCE(a.shares_limits_of, a.id)
                  AND l.limit_hit = 1 AND l.limit_reset_at > {now}))"
    )
}

/// The oldest queued run that could start now on the server: its agent is
/// placed on the server, its agent and context have room and no area hold
/// stops it. (The global limit is the caller's.)
fn next_startable(conn: &Connection, now: i64) -> Result<Option<i64>, StoreError> {
    let waiting = not_waiting(now);
    let mut stmt = conn.prepare(&format!(
        "SELECT q.id FROM run q JOIN agent a ON a.id = q.agent_id
         WHERE q.status = 'queued' AND a.placement = 'server' AND {CONTEXT_FREE}
           AND {NOT_HELD_AND_AGENT_FREE} AND {waiting}
         ORDER BY q.queued_at, q.id"
    ))?;
    let ids = stmt
        .query_map([], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for id in ids {
        if start_gates(conn, id)?.allowed() {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

/// What the execution gates say about starting the run now. Nothing holds a
/// question's run back: it changes nothing.
pub(crate) fn start_gates(conn: &Connection, run_id: i64) -> Result<gates::Decision, StoreError> {
    let project_id: i64 = conn.query_row(
        "SELECT project_id FROM run WHERE id = ?1",
        [run_id],
        |row| row.get(0),
    )?;
    let subject = gates::Subject::Run { project_id, run_id };
    if crate::questions::is_question(conn, run_id)? {
        return Ok(gates::Decision {
            operation: gates::Operation::StartRun,
            subject,
            blocks: Vec::new(),
        });
    }
    gates::evaluate(conn, gates::Operation::StartRun, subject)
}

/// A condition on a queued run `q`: its context (if any) has no run starting or
/// running, and its team none on its card. A run waiting only for that does not
/// hold the others back.
pub(crate) const CONTEXT_FREE: &str = "(q.context_id IS NULL OR NOT EXISTS (
        SELECT 1 FROM run cx WHERE cx.context_id = q.context_id
          AND cx.status IN ('starting', 'running')))
    AND NOT EXISTS (
        SELECT 1 FROM run tm WHERE tm.issue_id = q.issue_id AND tm.agent_id = q.agent_id
          AND tm.status IN ('starting', 'running'))";

/// Whether a run of this context is starting or running.
fn context_is_busy(conn: &Connection, context_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run WHERE context_id = ?1
                          AND status IN ('starting', 'running'))",
        [context_id],
        |row| row.get(0),
    )?)
}

/// What a queued run waits for, as shown to people.
pub const CONTEXT_BUSY: &str = "context busy";

/// What starting a run needs beyond its row: the per-run key and, for a
/// project with a repository, the planned working copy.
struct Armed {
    secret: String,
    branch: Option<String>,
    worktree_state: WorktreeState,
}

/// Where a run's working copy is planned: the folder its `worktrees/<id>`
/// goes under, and the repository it comes from (`None`: the project's
/// `repo_path`, for the server's own runs).
struct CopySource<'a> {
    root: &'a str,
    repo: Option<&'a str>,
}

#[allow(clippy::too_many_arguments)]
fn arm_run(
    tx: &Transaction<'_>,
    now: i64,
    agent: &agents::Agent,
    run_id: i64,
    project_id: i64,
    issue: (&str, i64),
    source: Option<CopySource<'_>>,
    base_branch: Option<&str>,
) -> Result<Armed, StoreError> {
    // A question's run reads: it gets no working copy and a key that writes
    // nothing.
    let question = crate::questions::is_question(tx, run_id)?;
    let principal = Principal {
        user_id: agent.user_id,
        role: Role::Agent,
        scope: Scope::Write,
    };
    let key = auth::create_key(
        tx,
        now,
        &principal,
        agent.user_id,
        &format!("run-{run_id}"),
        if question { Scope::Read } else { Scope::Write },
    )?;
    tx.execute(
        "UPDATE run SET key_id = ?1 WHERE id = ?2",
        params![key.info.id, run_id],
    )?;

    let fixed_folder = agent
        .private
        .as_ref()
        .is_none_or(|private| private.work_dir.is_some());
    let mut branch = None;
    let mut worktree_state = WorktreeState::None;
    if !fixed_folder
        && !question
        && let Some(source) = source
    {
        let repo: Option<(Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT repo_path, base_branch FROM project WHERE id = ?1",
                [project_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let repo =
            repo.map(|(path, configured)| (source.repo.map(str::to_string).or(path), configured));
        if let Some((Some(repo), configured)) = repo {
            let name = branch_name(issue.0, issue.1, run_id);
            tx.execute(
                "UPDATE run SET worktree_path = ?1, worktree_repo = ?2, branch = ?3,
                                base_ref = ?4, worktree_state = 'created'
                 WHERE id = ?5",
                params![
                    worktree_dir(source.root, run_id),
                    repo,
                    name,
                    base_branch.map(str::to_string).or(configured),
                    run_id
                ],
            )?;
            branch = Some(name);
            worktree_state = WorktreeState::Created;
        }
    }
    Ok(Armed {
        secret: key.key,
        branch,
        worktree_state,
    })
}

/// A queued run that [`schedule`] started: its row is `starting`, its key is
/// minted and its working copy planned. The first message is still the
/// caller's to render (unless `run.edited`: a person's text is kept).
#[derive(Debug)]
pub struct Promotion {
    pub created: Created,
    /// The comment the template may refer to.
    pub comment_id: Option<i64>,
    /// Who asked for the run when it was queued (the event's actor or the
    /// person who started it).
    pub actor: Option<i64>,
}

/// What one [`schedule`] pass did.
#[derive(Debug, Default)]
pub struct Scheduled {
    pub promoted: Vec<Promotion>,
    /// Queued runs that ended `canceled` instead of starting, with the reason.
    pub canceled: Vec<(i64, String)>,
}

/// Whether the run belongs to a workflow that is paused, or that holds the
/// run's card.
fn held_back(conn: &Connection, run_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM run r JOIN workflow w ON w.id = r.workflow_id
                        WHERE r.id = ?1
                          AND (w.paused_at IS NOT NULL
                               OR EXISTS (SELECT 1 FROM issue_label il
                                          WHERE il.issue_id = r.issue_id
                                            AND il.label_id = w.hold_label)))",
        [run_id],
        |row| row.get(0),
    )?)
}

/// Why a queued run may no longer start, if so.
pub(crate) fn queued_problem(tx: &Transaction<'_>, id: i64) -> Result<Option<String>, StoreError> {
    let (agent_id, project, issue_id): (i64, String, i64) = tx.query_row(
        "SELECT r.agent_id, p.key, r.issue_id FROM run r JOIN project p ON p.id = r.project_id
         WHERE r.id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let agent = agents::agent_config(tx, agent_id)?;
    if !agent.enabled {
        return Ok(Some("agent disabled".to_string()));
    }
    if auth::get_user(tx, agent.user_id)?.disabled {
        return Ok(Some("agent user disabled".to_string()));
    }
    if !agent.projects.contains(&project) {
        return Ok(Some(format!(
            "agent no longer has access to project {project}"
        )));
    }
    // The card may have been given to people while the run waited. A plan
    // check has the empty workflow link.
    let does_the_card: bool = tx.query_row(
        "SELECT reason <> 'mentioned' AND workflow_link IS NOT '' FROM run WHERE id = ?1",
        [id],
        |row| row.get(0),
    )?;
    // The card may have been split while the run waited.
    if does_the_card && !crate::parents::is_checking(tx, issue_id)? {
        if let Some(why) = crate::teams::kept_for_people(tx, issue_id, agent_id)? {
            return Ok(Some(why));
        }
        if let Some(why) = crate::parents::refusal(tx, issue_id)? {
            return Ok(Some(why));
        }
    }
    if !crate::questions::is_question(tx, id)?
        && let Some(why) = crate::idea_state::refusal(tx, issue_id)?
    {
        return Ok(Some(why));
    }
    let archived: bool = tx.query_row(
        "SELECT archived <> 0 FROM issue WHERE id = ?1",
        [issue_id],
        |row| row.get(0),
    )?;
    if archived {
        return Ok(Some("issue archived".to_string()));
    }
    let context_archived: bool = tx.query_row(
        "SELECT EXISTS (SELECT 1 FROM run r JOIN agent_context c ON c.id = r.context_id
                        WHERE r.id = ?1 AND c.status = 'archived')",
        [id],
        |row| row.get(0),
    )?;
    if context_archived {
        return Ok(Some("context archived".to_string()));
    }
    let restart_of: Option<i64> =
        tx.query_row("SELECT restart_of FROM run WHERE id = ?1", [id], |row| {
            row.get(0)
        })?;
    if let Some(original) = restart_of {
        return crate::run_restart::problem(tx, original, Some(id));
    }
    Ok(None)
}

/// One pass of the scheduler, in the caller's transaction:
///
/// 1. queued runs older than `limits.max_queue_wait_ms` (when set) are
///    canceled ("queue wait exceeded");
/// 2. every queued run is checked again: a disabled agent or user, a project
///    the agent may no longer access and an archived issue cancel it with that
///    reason, so a queue never starts what is no longer allowed;
/// 3. queued runs are promoted oldest first while the global limit has room,
///    skipping a run whose agent is at its own limit (it does not hold the
///    others back).
///
/// Nothing is promoted when `start` is false (the server is stopping).
pub fn schedule(
    tx: &Transaction<'_>,
    now: i64,
    boot_id: &str,
    worktree_root: Option<&str>,
    limits: &Limits,
    start: bool,
) -> Result<Scheduled, StoreError> {
    let mut out = Scheduled::default();
    let waiting: Vec<(i64, i64)> = {
        let mut stmt = tx.prepare(
            // A restart waiting for a time is old only from that time on.
            "SELECT id, COALESCE(MAX(queued_at, not_before), queued_at) FROM run
             WHERE status = 'queued' ORDER BY queued_at, id",
        )?;
        let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        rows.collect::<Result<_, _>>()?
    };
    for &(id, queued_at) in &waiting {
        let why = if limits.max_queue_wait_ms > 0
            && now - queued_at >= limits.max_queue_wait_ms
            && !held_back(tx, id)?
            && !cycles::queued_waits(tx, id)?
            && !coordinator::queued_waits(tx, id)?
            && blocker_hold::queue_age_from(tx, id, queued_at)?
                .is_some_and(|from| now - from >= limits.max_queue_wait_ms)
        {
            Some("queue wait exceeded".to_string())
        } else {
            queued_problem(tx, id)?
        };
        if let Some(why) = why {
            let outcome = Outcome::new(RunStatus::Canceled).error(why.clone());
            if finish_run(tx, now, None, id, outcome)? {
                out.canceled.push((id, why));
            }
        }
    }
    // After the cancellations, which can lift holds: a hold that started or
    // ended since the last pass is written down; an unchanged one writes nothing.
    for (id, _) in waiting {
        let still: bool = tx.query_row(
            "SELECT status = 'queued' FROM run WHERE id = ?1",
            [id],
            |row| row.get(0),
        )?;
        if still {
            gates::record(tx, now, None, &start_gates(tx, id)?, None)?;
        }
    }
    // `while start` would never change `start`; the loop ends by `break`.
    loop {
        if !start {
            break;
        }
        if local_running(tx)? >= limits.max_runs {
            break;
        }
        let Some(id) = next_startable(tx, now)? else {
            break;
        };
        out.promoted
            .push(promote(tx, now, id, boot_id, worktree_root, None)?);
    }
    Ok(out)
}

/// The worker and lease a remote run is promoted under.
pub(crate) struct Lease<'a> {
    pub worker_id: i64,
    pub lease_id: &'a str,
    pub lease_until: i64,
    /// Where the worker clones the project's repository from; `None`: the
    /// run gets no working copy.
    pub clone_url: Option<&'a str>,
    /// The worker's working folder from its settings; `None`: the worker's
    /// own default, and the planned folder is relative to it until the
    /// worker reports where it made the copy.
    pub work_dir: Option<&'a str>,
}

/// `queued` to `starting`: the key is minted and the working copy planned,
/// with `run.promoted`. A remote run's copy is planned on the worker: its
/// `worktree_repo` is the clone address and its folder is under the
/// worker's working folder.
pub(crate) fn promote(
    tx: &Transaction<'_>,
    now: i64,
    id: i64,
    boot_id: &str,
    worktree_root: Option<&str>,
    remote: Option<&Lease<'_>>,
) -> Result<Promotion, StoreError> {
    #[allow(clippy::type_complexity)]
    let (agent_id, project_id, project, number, comment_id, actor, base_branch): (
        i64,
        i64,
        String,
        i64,
        Option<i64>,
        Option<i64>,
        Option<String>,
    ) = tx.query_row(
        "SELECT r.agent_id, r.project_id, p.key, i.number, r.trigger_comment_id, r.created_by,
                r.requested_base_branch
         FROM run r JOIN project p ON p.id = r.project_id JOIN issue i ON i.id = r.issue_id
         WHERE r.id = ?1",
        [id],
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
    let changed = tx.execute(
        "UPDATE run SET status = 'starting', boot_id = ?1 WHERE id = ?2 AND status = 'queued'",
        params![boot_id, id],
    )?;
    if changed == 0 {
        return Err(conflict("the run is not queued"));
    }
    let mut payload = json!({});
    if let Some(lease) = remote {
        tx.execute(
            "UPDATE run SET worker_id = ?1, lease_id = ?2, lease_until = ?3 WHERE id = ?4",
            params![lease.worker_id, lease.lease_id, lease.lease_until, id],
        )?;
        payload = json!({ "worker_id": lease.worker_id, "lease_until": lease.lease_until });
    }
    let agent = agents::agent_config(tx, agent_id)?;
    let source = match remote {
        Some(lease) => lease.clone_url.map(|url| CopySource {
            root: lease.work_dir.unwrap_or(""),
            repo: Some(url),
        }),
        None => worktree_root.map(|root| CopySource { root, repo: None }),
    };
    let armed = arm_run(
        tx,
        now,
        &agent,
        id,
        project_id,
        (&project, number),
        source,
        base_branch.as_deref(),
    )?;
    if let Some(map) = payload.as_object_mut() {
        map.insert("branch".into(), json!(armed.branch));
        map.insert("worktree_state".into(), json!(armed.worktree_state));
    }
    emit_as(
        tx,
        now,
        None,
        Some(project_id),
        "run",
        id,
        "run.promoted",
        &payload,
    )?;
    Ok(Promotion {
        created: Created {
            run: get_run(tx, id)?.run,
            key: Some(armed.secret),
            duplicate: false,
        },
        comment_id,
        actor,
    })
}

/// How many runs are queued.
pub fn queued_count(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM run WHERE status = 'queued'",
        [],
        |row| row.get(0),
    )?)
}

/// One queued run in the queue view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueEntry {
    pub run_id: i64,
    pub agent_id: i64,
    pub agent: String,
    pub project: String,
    /// `KEY-n`.
    pub issue: String,
    pub queued_at: i64,
    /// 1-based among all queued runs, oldest first, whoever may see them.
    pub position: i64,
    /// `context`: another run of the same agent context is going (the one run
    /// at a time per context rule); `agent`: its agent is at its own limit;
    /// `global`: the overall limit (or an older run that goes first) holds it
    /// back; `worker`: its agent is placed on a worker and none may take it
    /// now; `blocked`: its card's blockers are not done; `cycle`: its card is
    /// not in the open cycle and the project asks for that.
    pub waiting_on: &'static str,
    /// The same in words: `blocked by TRK-n` (waiting on `blocked`),
    /// `context busy`, `touches the same code as TRK-n`
    /// (waiting on `area`), `agent at its limit`, `waiting for a free slot`, or
    /// for `worker` why no worker takes it (`no online worker with codex`).
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct QueueView {
    /// Runs `starting` or `running` (of the readable projects).
    pub running: i64,
    pub queued: Vec<QueueEntry>,
}

/// The queue, oldest first. `allowed` limits it to runs of those projects
/// (`None`: every project, an empty list: none); `agent_id` to one agent.
pub fn queue_view(
    conn: &Connection,
    allowed: Option<&[String]>,
    agent_id: Option<i64>,
) -> Result<QueueView, StoreError> {
    let visible = |project: &str, agent: i64| {
        allowed.is_none_or(|keys| keys.iter().any(|key| key == project))
            && agent_id.is_none_or(|wanted| wanted == agent)
    };
    let mut stmt = conn.prepare(concat!(
        "SELECT r.id, r.agent_id, u.name, p.key, i.number, r.queued_at, ",
        agent_full!(),
        ",
                r.context_id IS NOT NULL AND EXISTS (
                    SELECT 1 FROM run cx WHERE cx.context_id = r.context_id
                      AND cx.status IN ('starting', 'running')),
                a.placement = 'worker'
         FROM run r
         JOIN agent a ON a.id = r.agent_id
         JOIN user u ON u.id = a.user_id
         JOIN issue i ON i.id = r.issue_id
         JOIN project p ON p.id = r.project_id
         WHERE r.status = 'queued' ORDER BY r.queued_at, r.id"
    ))?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, i64>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, bool>(6)?,
            row.get::<_, bool>(7)?,
            row.get::<_, bool>(8)?,
        ))
    })?;
    let now = crate::now_millis();
    let mut queued = Vec::new();
    for (index, row) in rows.enumerate() {
        let (run_id, agent, name, project, number, queued_at, agent_full, context_busy, remote) =
            row?;
        if visible(&project, agent) {
            let decision = start_gates(conn, run_id)?;
            let hold = decision.reason();
            let blocked = decision
                .blocks
                .iter()
                .any(|b| b.gate == blocker_hold::BLOCKER_HOLD_GATE);
            let cycle = decision
                .blocks
                .iter()
                .any(|b| b.gate == cycles::CYCLE_HOLD_GATE);
            let paused = decision
                .blocks
                .iter()
                .any(|b| b.gate == coordinator::COORDINATOR_GATE);
            let (waiting_on, reason) = if let Some(hold) = hold.as_ref().filter(|_| cycle) {
                ("cycle", hold.clone())
            } else if let Some(hold) = hold.as_ref().filter(|_| paused) {
                ("coordinator", hold.clone())
            } else if let Some(hold) = hold.as_ref().filter(|_| blocked) {
                ("blocked", hold.clone())
            } else if context_busy {
                ("context", CONTEXT_BUSY.to_string())
            } else if let Some(hold) = hold {
                ("area", hold)
            } else if agent_full {
                ("agent", "agent at its limit".to_string())
            } else if remote {
                (
                    "worker",
                    crate::remote_runs::wait_reason(conn, now, run_id)?,
                )
            } else {
                ("global", "waiting for a free slot".to_string())
            };
            queued.push(QueueEntry {
                run_id,
                agent_id: agent,
                agent: name,
                issue: format!("{project}-{number}"),
                project,
                queued_at,
                position: i64::try_from(index).unwrap_or(i64::MAX - 1) + 1,
                waiting_on,
                reason,
            });
        }
    }
    let mut stmt = conn.prepare(
        "SELECT p.key, r.agent_id FROM run r JOIN project p ON p.id = r.project_id
         WHERE r.status IN ('starting', 'running')",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;
    let mut running = 0;
    for row in rows {
        let (project, agent) = row?;
        if visible(&project, agent) {
            running += 1;
        }
    }
    Ok(QueueView { running, queued })
}

fn check_message(message: &str) -> Result<(), StoreError> {
    if message.trim().is_empty() || message.contains('\0') {
        return Err(invalid("the message must not be empty or contain NUL"));
    }
    if message.chars().count() > MAX_MESSAGE_CHARS {
        return Err(invalid(format!(
            "the message must be at most {MAX_MESSAGE_CHARS} characters"
        )));
    }
    Ok(())
}

/// Stores the rendered first message of a run that is still `starting`, in
/// the transaction that created it (the text needs the run's id).
pub fn set_message(
    tx: &Transaction<'_>,
    run_id: i64,
    message: &str,
    template_source: &str,
    template_id: Option<i64>,
) -> Result<(), StoreError> {
    check_message(message)?;
    let changed = tx.execute(
        "UPDATE run SET message = ?1, template_source = ?2, template_id = ?3
         WHERE id = ?4 AND status = 'starting'",
        params![redact_keys(message), template_source, template_id, run_id],
    )?;
    if changed == 0 {
        return Err(conflict("the run is not starting"));
    }
    Ok(())
}

/// Adds to the first message of a run that has not ended what only became
/// known once its working copy was made.
pub fn append_message(tx: &Transaction<'_>, run_id: i64, text: &str) -> Result<(), StoreError> {
    let message: String =
        tx.query_row("SELECT message FROM run WHERE id = ?1", [run_id], |row| {
            row.get(0)
        })?;
    let whole = format!("{}\n\n{}", message.trim_end(), redact_keys(text));
    check_message(&whole)?;
    tx.execute(
        "UPDATE run SET message = ?1 WHERE id = ?2 AND status IN ('starting', 'running')",
        params![whole, run_id],
    )?;
    Ok(())
}

/// What a run does with its context, stored when the run starts (its first
/// message is rendered in the same transaction): whether it continues the
/// saved session, and a note when something about the context needs saying.
/// Also records the context as used by this run, so a late report of an older
/// run cannot take it over. A run without a context does nothing.
pub fn set_context_state(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    resumed: bool,
    note: Option<&str>,
) -> Result<(), StoreError> {
    let context: Option<i64> = tx
        .query_row(
            "SELECT context_id FROM run WHERE id = ?1",
            [run_id],
            |row| row.get(0),
        )
        .optional()?
        .flatten();
    let Some(context) = context else {
        return Ok(());
    };
    tx.execute(
        "UPDATE run SET context_resumed = ?1, context_note = ?2 WHERE id = ?3",
        params![resumed, note.map(|n| clip(n, MAX_ERROR_CHARS)), run_id],
    )?;
    contexts::record_use(tx, now, context, run_id, None)?;
    Ok(())
}

/// A resume failed inside a running run and the run starts the context fresh
/// (the caller has just restarted the context, see `contexts::restart_context`,
/// in the same transaction): the run records `note` and, unless a person wrote
/// its first message, a new first message that matches a fresh session, and
/// the issue gets one comment from the run's agent saying so. One transaction,
/// so a crash never leaves the session dropped without the explanation.
/// `Conflict` when the run is no longer running (a cancel got there first).
pub fn record_fresh_start(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    note: &str,
    message: Option<&str>,
) -> Result<(), StoreError> {
    if let Some(message) = message {
        check_message(message)?;
    }
    let found: Option<(Option<i64>, RunStatus, String, i64, i64)> = tx
        .query_row(
            "SELECT r.context_id, r.status, p.key, i.number, a.user_id
             FROM run r JOIN project p ON p.id = r.project_id JOIN issue i ON i.id = r.issue_id
             JOIN agent a ON a.id = r.agent_id WHERE r.id = ?1",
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
    let Some((Some(_), RunStatus::Running, project, number, user_id)) = found else {
        return Err(conflict("the run is not running with a context"));
    };
    tx.execute(
        "UPDATE run SET context_resumed = 0, context_note = ?1, message = COALESCE(?2, message)
         WHERE id = ?3",
        params![
            clip(note, MAX_ERROR_CHARS),
            message.map(redact_keys),
            run_id
        ],
    )?;
    let actor = Principal {
        user_id,
        role: Role::Agent,
        scope: Scope::Write,
    };
    comments::add_comment(
        tx,
        now,
        &actor,
        &project,
        number,
        NewComment {
            body: format!("[Aurora] Run {run_id}: {note}"),
            parent: None,
        },
    )?;
    Ok(())
}

/// Records the process of a second start inside a running run (see
/// [`record_fresh_start`]). `Conflict` when the run is no longer running.
pub fn set_process(
    tx: &Transaction<'_>,
    run_id: i64,
    pid: i64,
    pid_started_at: Option<i64>,
) -> Result<(), StoreError> {
    let changed = tx.execute(
        "UPDATE run SET pid = ?1, pid_started_at = ?2 WHERE id = ?3 AND status = 'running'",
        params![pid, pid_started_at, run_id],
    )?;
    if changed == 0 {
        return Err(conflict("the run is not running"));
    }
    Ok(())
}

/// `starting` to `running` once the process exists. `Conflict` when the run is
/// no longer starting (it was canceled meanwhile): the caller must stop the
/// process.
pub fn mark_running(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    pid: i64,
) -> Result<(), StoreError> {
    mark_running_process(tx, now, run_id, pid, None)
}

/// [`mark_running`] that also records when the process was created (see
/// `pid_started_at` in migration 0018), so a later start-up can tell this
/// process from a new one that got the same pid. `None` when the system would
/// not say.
pub fn mark_running_process(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    pid: i64,
    pid_started_at: Option<i64>,
) -> Result<(), StoreError> {
    let changed = tx.execute(
        "UPDATE run SET status = 'running', pid = ?1, started = ?2, pid_started_at = ?3
         WHERE id = ?4 AND status = 'starting'",
        params![pid, now, pid_started_at, run_id],
    )?;
    if changed == 0 {
        get_run(tx, run_id)?;
        return Err(conflict("the run is not starting"));
    }
    let project_id: i64 =
        tx.query_row("SELECT project_id FROM run WHERE id = ?1", [run_id], |r| {
            r.get(0)
        })?;
    emit_as(
        tx,
        now,
        None,
        Some(project_id),
        "run",
        run_id,
        "run.started",
        &json!({ "pid": pid }),
    )
}

/// Which of an agent's budget limits ended a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BudgetLimit {
    Cost,
    Duration,
}

impl BudgetLimit {
    pub fn as_str(self) -> &'static str {
        match self {
            BudgetLimit::Cost => "cost",
            BudgetLimit::Duration => "duration",
        }
    }
}

impl ToSql for BudgetLimit {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.as_str().to_sql()
    }
}

impl FromSql for BudgetLimit {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_str()? {
            "cost" => Ok(BudgetLimit::Cost),
            "duration" => Ok(BudgetLimit::Duration),
            _ => Err(FromSqlError::InvalidType),
        }
    }
}

/// A budget limit that was exceeded. `max` and `observed` are in the limit's
/// unit: millionths of a dollar for `Cost`, milliseconds for `Duration`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BudgetStop {
    pub limit: BudgetLimit,
    pub max: i64,
    pub observed: i64,
}

/// The model provider's usage limit ended a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitHit {
    /// When the provider said the limit resets, milliseconds since the epoch.
    pub reset_at: Option<i64>,
}

/// What an agent reported about a run. Every field is optional: an agent that
/// says nothing leaves the run without usage.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    pub input_tokens: Option<i64>,
    pub output_tokens: Option<i64>,
    /// Millionths of a US dollar.
    pub cost_micros: Option<i64>,
    pub duration_ms: Option<i64>,
}

impl Usage {
    pub fn is_empty(&self) -> bool {
        *self == Usage::default()
    }

    /// Negative numbers are not usage; they are dropped.
    fn sane(self) -> Usage {
        let keep = |v: Option<i64>| v.filter(|v| *v >= 0);
        Usage {
            input_tokens: keep(self.input_tokens),
            output_tokens: keep(self.output_tokens),
            cost_micros: keep(self.cost_micros),
            duration_ms: keep(self.duration_ms),
        }
    }
}

/// How a run ended.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// What the agent reported, if anything.
    pub usage: Option<Usage>,
    /// Set when the runner stopped the run because a budget limit was
    /// exceeded; the status is then `canceled` and no person is the actor.
    pub budget_stop: Option<BudgetStop>,
    /// Set when the provider's usage limit ended the run; the status is then
    /// `canceled`, so it is never counted as a failure.
    pub limit_hit: Option<LimitHit>,
    /// `succeeded`, `failed`, `interrupted` or `canceled`.
    pub status: RunStatus,
    pub exit_code: Option<i64>,
    pub error: Option<String>,
    pub output_tail: String,
    pub truncated: bool,
    /// What the runner found in the working copy. `None`: nobody looked; a run
    /// that ends this way and is not a cancel gets its working copy recorded as
    /// `kept` (see the module docs), a cancel is settled later.
    pub worktree: Option<WorktreeEnd>,
    /// What the transcript file held when the runner finished it; `None` when
    /// there is none (or, for a cancel, it is recorded later).
    pub transcript: Option<TranscriptEnd>,
    /// The question the agent ended with, asking for a person.
    pub question: Option<String>,
    /// The ready answers offered under that question.
    pub choices: crate::asked::Choices,
    /// Actions the agent's final report says it was refused.
    pub refused: Vec<Refused>,
    /// What the agent's last line said about a workflow's plan.
    pub plan_verdict: Option<PlanVerdict>,
    /// What the agent's last lines said about the items of a batch.
    pub item_marks: Vec<ItemMark>,
    /// What the agent said at its end; kept only for a question's run.
    pub answer: Option<String>,
    /// Whether the agent says it finished the task; `None` when nobody read
    /// its answer.
    pub statement: Option<Statement>,
}

/// The state of a finished transcript file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranscriptEnd {
    /// The file's size in bytes, after the runner's last write and sync.
    pub bytes: i64,
    /// The size cap was reached.
    pub truncated: bool,
}

/// The transcript file of a run under the data folder `root`:
/// `<root>/transcripts/<run id>.log`.
pub fn transcript_path(root: &std::path::Path, run_id: i64) -> std::path::PathBuf {
    root.join("transcripts").join(format!("{run_id}.log"))
}

impl Outcome {
    pub fn new(status: RunStatus) -> Outcome {
        Outcome {
            usage: None,
            budget_stop: None,
            limit_hit: None,
            status,
            exit_code: None,
            error: None,
            output_tail: String::new(),
            truncated: false,
            worktree: None,
            transcript: None,
            question: None,
            choices: crate::asked::Choices::default(),
            refused: Vec::new(),
            plan_verdict: None,
            item_marks: Vec::new(),
            answer: None,
            statement: None,
        }
    }

    pub fn error(mut self, text: impl Into<String>) -> Outcome {
        self.error = Some(text.into());
        self
    }
}

/// Ends an active run and revokes its key in the same transaction. Returns
/// `false`, changing nothing, when the run was already finished, so a cancel
/// racing an exit is harmless. `actor` is the person who canceled, if any.
pub fn finish_run(
    tx: &Transaction<'_>,
    now: i64,
    actor: Option<i64>,
    run_id: i64,
    outcome: Outcome,
) -> Result<bool, StoreError> {
    if outcome.status.is_active() {
        return Err(invalid("a run can only finish with a final status"));
    }
    if outcome.limit_hit.is_some() && outcome.status != RunStatus::Canceled {
        return Err(invalid("a run stopped by a usage limit ends canceled"));
    }
    // Status, key id, the agent's user, project and start time.
    type Row = (RunStatus, Option<i64>, i64, i64, Option<i64>);
    let found: Option<Row> = tx
        .query_row(
            "SELECT r.status, r.key_id, a.user_id, r.project_id, r.started
             FROM run r JOIN agent a ON a.id = r.agent_id WHERE r.id = ?1",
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
    let Some((status, key_id, user_id, project_id, started)) = found else {
        return Err(not_found("run"));
    };
    if !status.is_active() {
        return Ok(false);
    }
    let question = crate::questions::is_question(tx, run_id)?;
    let error = outcome.error.as_deref().map(|e| clip(e, MAX_ERROR_CHARS));
    let duration_ms = started.map(|at| (now - at).max(0));
    let usage = outcome.usage.map(Usage::sane).unwrap_or_default();
    tx.execute(
        "UPDATE run SET status = ?1, exit_code = ?2, error = ?3, output_tail = ?4,
                        output_truncated = ?5, finished = ?6, transcript_bytes = ?7,
                        transcript_truncated = ?8, duration_ms = ?10, input_tokens = ?11,
                        output_tokens = ?12, cost_micros = ?13, reported_duration_ms = ?14,
                        budget_stop = ?15, limit_hit = ?16, limit_reset_at = ?17
         WHERE id = ?9",
        params![
            outcome.status,
            outcome.exit_code,
            error,
            outcome.output_tail,
            outcome.truncated,
            now,
            outcome.transcript.map_or(0, |t| t.bytes.max(0)),
            outcome
                .transcript
                .is_some_and(|t| t.truncated && t.bytes > 0),
            run_id,
            duration_ms,
            usage.input_tokens,
            usage.output_tokens,
            usage.cost_micros,
            usage.duration_ms,
            outcome.budget_stop.map(|stop| stop.limit),
            outcome.limit_hit.is_some(),
            outcome.limit_hit.and_then(|hit| hit.reset_at)
        ],
    )?;
    if let Some(key_id) = key_id {
        let principal = Principal {
            user_id,
            role: Role::Agent,
            scope: Scope::Write,
        };
        auth::revoke_key(tx, now, &principal, key_id)?;
    }
    // What the run asked with the tool stands before a line it ended with.
    let asked = crate::asked::of_run(tx, run_id)?;
    let mut report = report_of(&outcome);
    if let Some(asked) = &asked {
        report.question = Some(asked.question.clone());
    }
    let review_of: Option<i64> =
        tx.query_row("SELECT review_of FROM run WHERE id = ?1", [run_id], |row| {
            row.get(0)
        })?;
    report.works = !question && review_of.is_none() && works_on_card(tx, run_id)?;
    // Work its own agent calls unfinished is not put up for review.
    let unfinished = outcome.status == RunStatus::Succeeded
        && report.works
        && report.result() == Some(RESULT_NOT_FINISHED);
    let settled = match &outcome.worktree {
        Some(end) => Some(end.clone()),
        None if outcome.status != RunStatus::Canceled => Some(WorktreeEnd::not_inspected()),
        None => None,
    };
    let mut worktree = None;
    if let Some(end) = settled
        && apply_worktree_end(tx, run_id, &end, false, !unfinished)?
    {
        worktree = Some(end);
    }
    let mut payload = json!({ "status": outcome.status, "exit_code": outcome.exit_code });
    if let (Some(error), Some(map)) = (&error, payload.as_object_mut()) {
        map.insert("error".into(), json!(error));
    }
    if let (Some(end), Some(map)) = (&worktree, payload.as_object_mut()) {
        map.insert("worktree_state".into(), json!(end.state));
        map.insert("has_changes".into(), json!(end.has_changes));
    }
    if let (Some(transcript), Some(map)) = (outcome.transcript, payload.as_object_mut()) {
        map.insert("transcript_bytes".into(), json!(transcript.bytes.max(0)));
    }
    if let Some(map) = payload.as_object_mut() {
        if let Some(ms) = duration_ms {
            map.insert("duration_ms".into(), json!(ms));
        }
        if !usage.is_empty() {
            map.insert(
                "usage".into(),
                json!({
                    "input_tokens": usage.input_tokens,
                    "output_tokens": usage.output_tokens,
                    "cost_micros": usage.cost_micros,
                }),
            );
        }
        if let Some(stop) = outcome.budget_stop {
            map.insert(
                "budget_stop".into(),
                json!({ "limit": stop.limit, "max": stop.max, "observed": stop.observed }),
            );
        }
    }
    if let (Some(hit), Some(map)) = (outcome.limit_hit, payload.as_object_mut()) {
        map.insert("limit_hit".into(), json!({ "reset_at": hit.reset_at }));
    }
    // A limited run that is restarted is not yet a matter for a person; the
    // Inbox hears of it when the restarts end.
    // A question is not asked again by itself: its answer says why it failed.
    let restart = match outcome.limit_hit {
        Some(hit) if !question => crate::run_restart::plan(tx, now, run_id, hit.reset_at)?,
        _ => None,
    };
    if let Some(ending) = RunOutcome::classify(
        outcome.status,
        outcome.limit_hit.is_some(),
        outcome.budget_stop.is_some(),
        report.needs_person(),
    ) {
        let reason = outcome_reason(ending, &outcome, &report);
        let mut detail = serde_json::Map::new();
        let result = report
            .result()
            .filter(|_| outcome.status == RunStatus::Succeeded && report.works);
        if let Some(result) = result {
            detail.insert("result".into(), json!(result));
            match &report.statement {
                Some(Statement::NotFinished(why)) if !why.is_empty() => {
                    detail.insert("why".into(), json!(why));
                }
                Some(Statement::Silent) if report.question.is_none() => {
                    detail.insert("why".into(), json!("the agent stated no result"));
                }
                _ => {}
            }
        }
        if ending == RunOutcome::NeedsPerson && crate::run_restart::had_second_try(tx, run_id)? {
            detail.insert("second_try".into(), json!(true));
        }
        if let Some(question) = &report.question {
            detail.insert("question".into(), json!(question));
        }
        // The answers belong to the question: the tool's or the line's.
        let mut choices = match &asked {
            Some(asked) => asked.choices.clone(),
            None => outcome.choices.clone(),
        };
        if report.question.is_some() && !choices.suggestions.is_empty() {
            for suggestion in &mut choices.suggestions {
                *suggestion = redact_keys(suggestion);
            }
            detail.insert("suggestions".into(), json!(choices.suggestions));
            if choices.multiple {
                detail.insert("multiple".into(), json!(true));
            }
        }
        if !report.refused.is_empty() {
            detail.insert("refused".into(), json!(report.refused));
        }
        if let Some(hit) = outcome.limit_hit {
            detail.insert("reset_at".into(), json!(hit.reset_at));
        }
        match &outcome.plan_verdict {
            Some(PlanVerdict::Ok) => {
                detail.insert("plan_verdict".into(), json!("ok"));
            }
            Some(PlanVerdict::NeedsReplan(reasons)) => {
                let reasons = clip(
                    &redact_keys(&reasons.replace('\0', "")),
                    outcome::MAX_QUESTION_CHARS,
                );
                detail.insert("plan_verdict".into(), json!("needs_replan"));
                detail.insert("plan_reasons".into(), json!(reasons));
            }
            None => {}
        }
        if !outcome.item_marks.is_empty() {
            let marks: Vec<_> = outcome
                .item_marks
                .iter()
                .map(|mark| ItemMark {
                    reason: clip(
                        &redact_keys(&mark.reason.replace('\0', "")),
                        outcome::MAX_QUESTION_CHARS,
                    ),
                    ..mark.clone()
                })
                .collect();
            detail.insert("batch_marks".into(), json!(marks));
        }
        if let Some(stop) = outcome.budget_stop {
            detail.insert(
                "budget".into(),
                json!({ "limit": stop.limit, "max": stop.max, "observed": stop.observed }),
            );
        }
        tx.execute(
            "UPDATE run SET outcome = ?1, outcome_reason = ?2, outcome_detail = ?3 WHERE id = ?4",
            params![
                ending,
                reason,
                (!detail.is_empty()).then(|| serde_json::Value::Object(detail).to_string()),
                run_id
            ],
        )?;
        if let Some(map) = payload.as_object_mut() {
            // Counts and a commit id only: paths and the agent's words stay on
            // the run.
            let repo = worktree.as_ref().and_then(|end| end.evidence.as_ref());
            map.insert("outcome".into(), json!(ending));
            map.insert("outcome_reason".into(), json!(reason));
            map.insert(
                "evidence".into(),
                json!({
                    "head_moved": repo.map(|r| r.head_moved),
                    "commit": repo.and_then(|r| r.last_commit.as_deref()),
                    "uncommitted_count": repo.map(|r| r.uncommitted_count),
                    "refused_count": report.refused.len(),
                }),
            );
        }
        // What the agent can put right itself gets one more try; a question
        // goes to a person at once.
        let again = result.is_some()
            && matches!(report.statement, Some(Statement::NotFinished(_)))
            && report.question.is_none()
            && crate::run_restart::try_again(tx, now, run_id)?;
        if ending.notifies() && restart.is_none() && !again && !question {
            notifications::add_for_run(tx, now, run_id, ending)?;
        }
        match result {
            Some(RESULT_FINISHED) if ending == RunOutcome::Success => {
                let head_moved = worktree
                    .as_ref()
                    .and_then(|end| end.evidence.as_ref())
                    .is_some_and(|repo| repo.head_moved);
                crate::reviews::open_when_finished(tx, now, run_id)?;
                crate::card_review::start(tx, now, actor, run_id, head_moved)?;
            }
            // Silence takes nothing back: an earlier run's finished work
            // still waits for its person.
            Some(RESULT_NOT_FINISHED)
                if report.question.is_some()
                    || matches!(report.statement, Some(Statement::NotFinished(_))) =>
            {
                crate::confirmation::unfinished(tx, now, run_id)?;
            }
            _ => {}
        }
    }
    emit_as(
        tx,
        now,
        actor,
        Some(project_id),
        "run",
        run_id,
        "run.finished",
        &payload,
    )?;
    if question && crate::card_chats::of_run(tx, run_id)?.is_some() {
        let said = outcome.answer.as_deref();
        crate::card_chats::answer(tx, now, run_id, outcome.status, said)?;
    } else if question {
        crate::questions::answer(
            tx,
            now,
            run_id,
            outcome.status,
            outcome.limit_hit.is_some(),
            outcome.answer.as_deref(),
            error.as_deref(),
        )?;
    }
    if let Some(hit) = outcome.limit_hit {
        // Its own event, so a consumer that only wants to pause delegation
        // until `reset_at` does not have to read every run's end.
        let (agent_id, issue_id): (i64, i64) = tx.query_row(
            "SELECT agent_id, issue_id FROM run WHERE id = ?1",
            [run_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        emit_as(
            tx,
            now,
            actor,
            Some(project_id),
            "run",
            run_id,
            "run.limit_hit",
            &json!({
                "agent_id": agent_id,
                "issue_id": issue_id,
                "reset_at": hit.reset_at,
                "at": now,
            }),
        )?;
    }
    if let Some(review) = review_of
        && restart.is_none()
    {
        let why = match &report.statement {
            Some(Statement::NotFinished(why)) if !why.is_empty() => Some(why.as_str()),
            _ => report.question.as_deref().or(error.as_deref()),
        };
        crate::card_review::review_run_ended(tx, now, run_id, review, why)?;
    }
    if let Some(plan) = restart
        && crate::run_restart::queue(tx, now, run_id, plan)?.is_none()
        && let Some(review) = review_of
    {
        let why = "its run could not be started again";
        crate::card_review::review_run_ended(tx, now, run_id, review, Some(why))?;
    }
    Ok(true)
}

const RESULT_FINISHED: &str = "finished";
const RESULT_NOT_FINISHED: &str = "not_finished";

/// What the agent said at its end, within the caps and without keys.
struct Report {
    question: Option<String>,
    refused: Vec<Refused>,
    statement: Option<Statement>,
    /// The run works on its card, so it owes a result. One that answers a
    /// question, checks a plan or checks a whole card does not.
    works: bool,
}

impl Report {
    /// The agent's own statement decides; refused actions count only when
    /// there is none to go by.
    fn needs_person(&self) -> bool {
        match &self.statement {
            Some(Statement::Finished) => self.question.is_some(),
            Some(Statement::NotFinished(_)) => true,
            Some(Statement::Silent) if self.works => true,
            _ => self.question.is_some() || !self.refused.is_empty(),
        }
    }

    fn result(&self) -> Option<&'static str> {
        self.statement.as_ref().map(|said| {
            if *said == Statement::Finished && self.question.is_none() {
                RESULT_FINISHED
            } else {
                RESULT_NOT_FINISHED
            }
        })
    }
}

fn works_on_card(conn: &Connection, run_id: i64) -> Result<bool, StoreError> {
    Ok(conn.query_row(
        "SELECT workflow_link IS NOT ?2
             AND NOT EXISTS (SELECT 1 FROM whole_check w
                             WHERE w.issue_id = run.issue_id AND w.state = 'running')
         FROM run WHERE id = ?1",
        params![run_id, crate::workflow_check::CHECK_LINK],
        |row| row.get(0),
    )?)
}

fn report_of(outcome: &Outcome) -> Report {
    let tidy = |text: &str, max: usize| clip(&redact_keys(&text.replace('\0', "")), max);
    Report {
        works: false,
        statement: outcome.statement.clone().map(|said| match said {
            Statement::NotFinished(why) => {
                Statement::NotFinished(tidy(why.trim(), outcome::MAX_QUESTION_CHARS))
            }
            other => other,
        }),
        question: outcome
            .question
            .as_deref()
            .map(|q| tidy(q.trim(), outcome::MAX_QUESTION_CHARS))
            .filter(|q| !q.is_empty()),
        refused: outcome
            .refused
            .iter()
            .take(outcome::MAX_REFUSED)
            .map(|r| Refused {
                tool: tidy(&r.tool, outcome::MAX_REFUSED_CHARS),
                target: tidy(&r.target, outcome::MAX_REFUSED_CHARS),
            })
            .collect(),
    }
}

/// A label built only from what the runner itself knows.
fn outcome_reason(ending: RunOutcome, outcome: &Outcome, report: &Report) -> String {
    let text = match ending {
        RunOutcome::Success => "the process ended successfully",
        RunOutcome::Failed => match (outcome.error.as_deref(), outcome.exit_code) {
            (Some(error), _) if error.starts_with("timed out") => "the run timed out",
            (_, Some(code)) => return format!("the process exited with code {code}"),
            _ => "the run could not be completed",
        },
        RunOutcome::Interrupted => "the server stopped or restarted during the run",
        RunOutcome::Canceled => "the run was canceled",
        RunOutcome::StoppedByBudget => match outcome.budget_stop.map(|stop| stop.limit) {
            Some(BudgetLimit::Duration) => "the time budget was reached",
            _ => "the cost budget was reached",
        },
        RunOutcome::NeedsPerson => match (&report.question, report.refused.len()) {
            (Some(_), 0) => "the agent asked for a decision",
            (Some(_), n) => {
                return format!("the agent asked for a decision and was refused {n} action(s)");
            }
            (None, n) => match report.statement {
                Some(Statement::NotFinished(_)) => "the agent could not finish the task",
                Some(Statement::Silent) if report.works => "the agent stated no result",
                _ => return format!("the agent was refused {n} action(s)"),
            },
        },
        RunOutcome::LimitReached => "the provider's usage limit was reached",
    };
    text.to_string()
}

/// Stores what was found in a working copy that is still `created` or, with
/// `uninspected`, kept without anyone having looked at it. `false` (nothing
/// changed) for any other state, so a repeat or a late settle never
/// overwrites a result.
fn apply_worktree_end(
    tx: &Transaction<'_>,
    run_id: i64,
    end: &WorktreeEnd,
    uninspected: bool,
    review: bool,
) -> Result<bool, StoreError> {
    if end.state == WorktreeState::Created {
        return Err(invalid("a working copy cannot be settled as created"));
    }
    let note = end.note.as_deref().map(|n| clip(n, MAX_NOTE_CHARS));
    let evidence = end
        .evidence
        .clone()
        .map(|repo| json!(outcome::bounded(repo)).to_string());
    let changed = tx.execute(
        "UPDATE run SET worktree_state = ?1, has_changes = ?2, changed_files = ?3,
                        ahead = ?4, worktree_note = ?5, changed_paths = ?7,
                        changed_paths_cut = ?8, repo_evidence = ?9
         WHERE id = ?6 AND (worktree_state = 'created'
               OR (?10 AND worktree_state = 'kept' AND worktree_note IN (?11, ?12)))",
        params![
            end.state,
            end.has_changes,
            end.changed_files.clamp(0, MAX_COUNT),
            end.ahead.clamp(0, MAX_COUNT),
            note,
            run_id,
            if end.files.is_empty() {
                None
            } else {
                areas::encode_paths(&end.files)
            },
            end.files_cut,
            evidence,
            uninspected,
            NOT_INSPECTED,
            STOPPED_BEFORE_INSPECTION
        ],
    )?;
    if changed == 0 {
        return Ok(false);
    }
    if let Some(found) = &end.evidence {
        crate::threads::note_seen(tx, run_id, &found.head)?;
    }
    // Before the revision: what reads it expects the check done.
    crate::write_limit::record_outside(tx, run_id, &end.files)?;
    changes::record_run_end(tx, run_id, end, review)?;
    Ok(true)
}

/// Settles the working copy of a run that was finished before anyone looked at
/// it (a cancel finishes the run first and stops the process after). `false`
/// when the working copy was settled already.
pub fn record_worktree(
    tx: &Transaction<'_>,
    run_id: i64,
    end: &WorktreeEnd,
) -> Result<bool, StoreError> {
    apply_worktree_end(tx, run_id, end, false, true)
}

/// The interrupted runs of this server whose kept copy nobody has looked at
/// and that a next run could still continue: no later run of the card has
/// started, so a revision found now is still the newest work.
pub fn uninspected_copies(conn: &Connection) -> Result<Vec<i64>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT p.id FROM run p
         WHERE p.status = 'interrupted' AND p.worker_id IS NULL AND p.worktree_state = 'kept'
           AND p.worktree_note IN (?1, ?2) AND p.base_commit IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM run l WHERE l.issue_id = p.issue_id
                           AND l.id > p.id AND l.started IS NOT NULL AND l.question_id IS NULL)
         ORDER BY p.id",
    )?;
    let rows = stmt.query_map([NOT_INSPECTED, STOPPED_BEFORE_INSPECTION], |row| row.get(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// [`record_worktree`] for a copy of [`uninspected_copies`].
pub fn record_inspection(
    tx: &Transaction<'_>,
    run_id: i64,
    end: &WorktreeEnd,
) -> Result<bool, StoreError> {
    apply_worktree_end(tx, run_id, end, true, true)
}

/// Records the base the runner resolved and made the working copy from.
pub fn set_worktree_base(
    tx: &Transaction<'_>,
    run_id: i64,
    base_ref: &str,
    base_commit: &str,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE run SET base_ref = ?1, base_commit = ?2
         WHERE id = ?3 AND worktree_state = 'created'",
        params![base_ref, base_commit, run_id],
    )?;
    Ok(())
}

/// What the runner needs to make, inspect and remove a run's working copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeTarget {
    pub repo: String,
    pub path: String,
    pub branch: String,
    /// The branch asked for (the run's override or the project's setting);
    /// `None` when the repository's default is to be used.
    pub base_ref: Option<String>,
    pub base_commit: Option<String>,
    pub state: WorktreeState,
}

/// The working copy of a run, if it has one planned or made.
pub fn worktree_target(
    conn: &Connection,
    run_id: i64,
) -> Result<Option<WorktreeTarget>, StoreError> {
    let found = conn
        .query_row(
            "SELECT worktree_repo, worktree_path, branch, base_ref, base_commit, worktree_state
             FROM run WHERE id = ?1",
            [run_id],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, WorktreeState>(5)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| not_found("run"))?;
    Ok(match found {
        (Some(repo), Some(path), Some(branch), base_ref, base_commit, state) => {
            Some(WorktreeTarget {
                repo,
                path,
                branch,
                base_ref,
                base_commit,
                state,
            })
        }
        _ => None,
    })
}

/// A run canceled by a person is finished (and its key revoked) before the
/// process has been stopped; once it has, the supervisor adds what it
/// captured. Changes nothing for any other run, and nothing already captured.
pub fn record_output(
    tx: &Transaction<'_>,
    run_id: i64,
    exit_code: Option<i64>,
    output_tail: &str,
    truncated: bool,
) -> Result<(), StoreError> {
    tx.execute(
        "UPDATE run SET output_tail = ?1, output_truncated = ?2, exit_code = ?3
         WHERE id = ?4 AND status = 'canceled' AND output_tail = '' AND exit_code IS NULL",
        params![output_tail, truncated, exit_code, run_id],
    )?;
    Ok(())
}

/// Records what the transcript file held for a run that is already finished
/// (a cancel finishes the run before the process is stopped, and a run that
/// exited at the same moment is finished by the cancel). Changes nothing for
/// an active run or one whose transcript is recorded already, so a repeat is
/// harmless. Returns whether it recorded.
pub fn record_transcript(
    tx: &Transaction<'_>,
    run_id: i64,
    end: TranscriptEnd,
) -> Result<bool, StoreError> {
    if end.bytes <= 0 {
        return Ok(false);
    }
    let changed = tx.execute(
        "UPDATE run SET transcript_bytes = ?1, transcript_truncated = ?2
         WHERE id = ?3 AND status NOT IN ('starting', 'running') AND transcript_bytes = 0",
        params![end.bytes, end.truncated, run_id],
    )?;
    Ok(changed > 0)
}

/// Records what the agent reported for a run that is already finished (a
/// person's cancel finishes the run before the process has ended, and the
/// final report arrives after that). Absolute values, written only while the
/// run has no usage yet, so a repeated report changes nothing and nothing is
/// counted twice. Returns whether it recorded.
pub fn record_usage(tx: &Transaction<'_>, run_id: i64, usage: Usage) -> Result<bool, StoreError> {
    let usage = usage.sane();
    if usage.is_empty() {
        return Ok(false);
    }
    let changed = tx.execute(
        "UPDATE run SET input_tokens = ?1, output_tokens = ?2, cost_micros = ?3,
                        reported_duration_ms = ?4
         WHERE id = ?5 AND status NOT IN ('queued', 'starting', 'running')
           AND input_tokens IS NULL AND output_tokens IS NULL AND cost_micros IS NULL
           AND reported_duration_ms IS NULL",
        params![
            usage.input_tokens,
            usage.output_tokens,
            usage.cost_micros,
            usage.duration_ms,
            run_id
        ],
    )?;
    Ok(changed > 0)
}

/// Sums of what runs reported and took. A run that reported nothing adds to
/// `runs` and `duration_ms` only: usage it did not report is never counted as
/// zero, and the `runs_with_*` counts say how many runs the sums are of.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UsageTotals {
    pub runs: i64,
    pub runs_with_cost: i64,
    pub runs_with_tokens: i64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    /// Millionths of a US dollar, over the runs that reported a cost.
    pub cost_micros: i64,
    /// The runner-measured durations, over the runs that started.
    pub duration_ms: i64,
    /// Runs the model provider's usage limit ended.
    pub limit_hits: i64,
}

/// One line of a usage report: a project key, an agent name (with its id) or a
/// UTC day, and its sums.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageGroup {
    pub name: String,
    pub agent_id: Option<i64>,
    #[serde(flatten)]
    pub totals: UsageTotals,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UsageReport {
    pub from: String,
    pub to: String,
    pub total: UsageTotals,
    pub by_project: Vec<UsageGroup>,
    pub by_agent: Vec<UsageGroup>,
    pub by_day: Vec<UsageGroup>,
}

pub(crate) const TOTALS_SELECT: &str = "COUNT(*),
        COUNT(r.cost_micros),
        COUNT(CASE WHEN r.input_tokens IS NOT NULL OR r.output_tokens IS NOT NULL THEN 1 END),
        COALESCE(SUM(r.input_tokens), 0), COALESCE(SUM(r.output_tokens), 0),
        COALESCE(SUM(r.cost_micros), 0), COALESCE(SUM(r.duration_ms), 0),
        COALESCE(SUM(r.limit_hit), 0)";

pub(crate) fn totals_at(row: &Row<'_>, at: usize) -> rusqlite::Result<UsageTotals> {
    Ok(UsageTotals {
        runs: row.get(at)?,
        runs_with_cost: row.get(at + 1)?,
        runs_with_tokens: row.get(at + 2)?,
        input_tokens: row.get(at + 3)?,
        output_tokens: row.get(at + 4)?,
        cost_micros: row.get(at + 5)?,
        duration_ms: row.get(at + 6)?,
        limit_hits: row.get(at + 7)?,
    })
}

/// How many runs of an issue ended `failed`. A run stopped by a usage limit
/// ends `canceled`, so it is not one of them.
pub fn failed_runs(conn: &Connection, issue_id: i64) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM run WHERE issue_id = ?1 AND status = 'failed'
         AND question_id IS NULL",
        [issue_id],
        |row| row.get(0),
    )?)
}

/// What every run of an issue reported and took, finished or not.
pub fn issue_usage(conn: &Connection, key: &str, number: i64) -> Result<UsageTotals, StoreError> {
    Ok(conn.query_row(
        &format!(
            "SELECT {TOTALS_SELECT} FROM run r
             JOIN issue i ON i.id = r.issue_id JOIN project p ON p.id = r.project_id
             WHERE p.key = ?1 AND i.number = ?2"
        ),
        params![key, number],
        |row| totals_at(row, 0),
    )?)
}

/// Sums of the runs that finished on the UTC days `from` to `to` (both
/// `YYYY-MM-DD`, inclusive; default: the last 30 days up to today), per project, per agent and per day, oldest day
/// first. `allowed_projects` limits it to those projects (`None`: no limit).
pub fn usage_report(
    conn: &Connection,
    from: Option<&str>,
    to: Option<&str>,
    allowed_projects: Option<&[String]>,
) -> Result<UsageReport, StoreError> {
    let day = |text: &str, what: &str| -> Result<String, StoreError> {
        let well_formed = text.len() == 10
            && text.char_indices().all(|(i, c)| {
                if i == 4 || i == 7 {
                    c == '-'
                } else {
                    c.is_ascii_digit()
                }
            });
        let parsed: Option<String> = if well_formed {
            conn.query_row("SELECT date(?1)", [text], |row| row.get(0))?
        } else {
            None
        };
        match parsed {
            Some(parsed) if parsed == text => Ok(parsed),
            _ => Err(invalid(format!("{what} must be a date like 2026-01-31"))),
        }
    };
    let to = match to {
        Some(text) => day(text, "to")?,
        None => conn.query_row("SELECT date('now')", [], |row| row.get(0))?,
    };
    let from = match from {
        Some(text) => day(text, "from")?,
        None => conn.query_row("SELECT date(?1, '-29 days')", [&to], |row| row.get(0))?,
    };
    if from > to {
        return Err(invalid("from must not be after to"));
    }
    let mut filter = String::from(
        "r.finished IS NOT NULL AND date(r.finished / 1000, 'unixepoch') BETWEEN ?1 AND ?2",
    );
    let mut values: Vec<rusqlite::types::Value> = vec![from.clone().into(), to.clone().into()];
    if let Some(allowed) = allowed_projects {
        let marks = vec!["?"; allowed.len()].join(", ");
        filter.push_str(&format!(" AND p.key IN ({marks})"));
        values.extend(allowed.iter().map(|key| key.clone().into()));
    }
    let from_where = format!(
        "FROM run r JOIN project p ON p.id = r.project_id
         JOIN agent a ON a.id = r.agent_id JOIN user u ON u.id = a.user_id
         WHERE {filter}"
    );
    let grouped = |select: &str, group: &str| -> Result<Vec<UsageGroup>, StoreError> {
        let mut stmt = conn.prepare(&format!(
            "SELECT {select}, {TOTALS_SELECT} {from_where} GROUP BY {group} ORDER BY {group}"
        ))?;
        let rows = stmt.query_map(params_from_iter(values.iter()), |row| {
            Ok(UsageGroup {
                name: row.get(0)?,
                agent_id: row.get(1)?,
                totals: totals_at(row, 2)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    };
    let total = conn.query_row(
        &format!("SELECT {TOTALS_SELECT} {from_where}"),
        params_from_iter(values.iter()),
        |row| totals_at(row, 0),
    )?;
    Ok(UsageReport {
        total,
        by_project: grouped("p.key, NULL", "p.key")?,
        by_agent: grouped("u.name, a.id", "a.id")?,
        by_day: grouped("date(r.finished / 1000, 'unixepoch'), NULL", "1")?,
        from,
        to,
    })
}

/// Selects what [`list_runs`] returns.
#[derive(Debug, Clone, Default)]
pub struct RunFilter {
    /// The issue, as project key and number.
    pub issue: Option<(String, i64)>,
    pub agent_id: Option<i64>,
    pub status: Option<RunStatus>,
    /// Only runs of these projects (`None`: no limit, an empty list: none).
    pub allowed_projects: Option<Vec<String>>,
    /// `Some(true)`: only runs that left changes in their working copy.
    pub has_changes: Option<bool>,
    pub outcome: Option<RunOutcome>,
    pub limit: Option<i64>,
    pub offset: Option<i64>,
}

/// Newest first. `limit` defaults to 50 and is clamped to 1..=200.
pub fn list_runs(conn: &Connection, filter: &RunFilter) -> Result<Vec<Run>, StoreError> {
    let mut conditions = vec!["1 = 1".to_string()];
    let mut values: Vec<rusqlite::types::Value> = Vec::new();
    if let Some((key, number)) = &filter.issue {
        conditions.push("p.key = ? AND i.number = ?".into());
        values.push(key.clone().into());
        values.push((*number).into());
    }
    if let Some(agent) = filter.agent_id {
        conditions.push("r.agent_id = ?".into());
        values.push(agent.into());
    }
    if let Some(status) = filter.status {
        conditions.push("r.status = ?".into());
        values.push(status.as_str().to_string().into());
    }
    if let Some(outcome) = filter.outcome {
        conditions.push("r.outcome = ?".into());
        values.push(outcome.as_str().to_string().into());
    }
    if let Some(changes) = filter.has_changes {
        conditions.push("r.has_changes = ?".into());
        values.push(i64::from(changes).into());
    }
    if let Some(allowed) = &filter.allowed_projects {
        let marks = vec!["?"; allowed.len()].join(", ");
        conditions.push(format!("p.key IN ({marks})"));
        values.extend(allowed.iter().map(|key| key.clone().into()));
    }
    let limit = filter.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let offset = filter.offset.unwrap_or(0).max(0);
    values.push(limit.into());
    values.push(offset.into());
    let mut stmt = conn.prepare(&format!(
        "{RUN_SELECT} WHERE {} ORDER BY r.id DESC LIMIT ? OFFSET ?",
        conditions.join(" AND ")
    ))?;
    let rows = stmt.query_map(params_from_iter(values.iter()), run_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?.run);
    }
    Ok(out)
}

/// Every run that is starting or running, oldest first.
pub fn active_runs(conn: &Connection) -> Result<Vec<Run>, StoreError> {
    let mut stmt = conn.prepare(&format!(
        "{RUN_SELECT} WHERE r.status IN ('starting', 'running') ORDER BY r.id"
    ))?;
    let rows = stmt.query_map([], run_row)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?.run);
    }
    Ok(out)
}

fn interrupt(
    tx: &Transaction<'_>,
    now: i64,
    ids: Vec<i64>,
    error: &str,
) -> Result<Vec<i64>, StoreError> {
    let mut done = Vec::new();
    for id in ids {
        let outcome = Outcome::new(RunStatus::Interrupted).error(error);
        if finish_run(tx, now, None, id, outcome)? {
            done.push(id);
        }
    }
    Ok(done)
}

fn ids_of(tx: &Transaction<'_>, sql: &str, boot_id: &str) -> Result<Vec<i64>, StoreError> {
    let mut stmt = tx.prepare(sql)?;
    let rows = stmt.query_map([boot_id], |row| row.get::<_, i64>(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// An active run of an earlier boot and what is known of its process: what
/// start-up reconciliation has to look at before it marks the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leftover {
    pub run_id: i64,
    pub pid: Option<i64>,
    /// The process's creation time as recorded when it started; see migration
    /// 0018.
    pub pid_started_at: Option<i64>,
}

/// Every `starting` or `running` run of the server's own runner that does not
/// belong to `boot_id`, oldest first. A remote run is not the server's child:
/// its worker keeps it going, and its lease decides (see
/// [`crate::remote_runs`]).
pub fn leftover_runs(conn: &Connection, boot_id: &str) -> Result<Vec<Leftover>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, pid, pid_started_at FROM run
         WHERE status IN ('starting', 'running') AND boot_id <> ?1 AND worker_id IS NULL
         ORDER BY id",
    )?;
    let rows = stmt.query_map([boot_id], |row| {
        Ok(Leftover {
            run_id: row.get(0)?,
            pid: row.get(1)?,
            pid_started_at: row.get(2)?,
        })
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The note recorded when the caller found out nothing about a process.
pub const NOT_CHECKED: &str = "process not checked";

/// [`reconcile_startup_with`] for a caller that did not look at any process.
pub fn reconcile_startup(
    tx: &Transaction<'_>,
    now: i64,
    boot_id: &str,
) -> Result<Vec<i64>, StoreError> {
    reconcile_startup_with(tx, now, boot_id, &HashMap::new())
}

/// At start-up, before anything consumes events: every active run that
/// belongs to another boot was orphaned by a crash. Each becomes
/// `interrupted` ("server restarted") and its key is revoked, in one
/// transaction, which also
///
/// * records in `reaped` what the caller found of its process (`notes`, by run
///   id; [`NOT_CHECKED`] without one),
/// * adds a comment on the issue, written as the run's agent and starting with
///   `[Aurora]` (it says what happened and names the working copy's branch,
///   never a path or a secret), and
/// * when the issue's card is in a column of the `started` kind, moves it to
///   the end of the project's first `unstarted` column (a card a person
///   already moved is left where it is; with no such column the comment says
///   the card stayed).
///
/// A run is only reconciled while it is active, so a second start-up finds
/// nothing to do and adds no second comment or move. Returns the ids. The
/// processes themselves are the runner's business (`runner::reap`): this
/// function never touches one.
///
/// A run a remote worker holds is left alone: its process is not the
/// server's and may still be going. Its lease is extended to at least a full
/// lease from now ([`crate::remote_runs::extend_after_restart`]), so a worker
/// that could not reach the server while it was down has time to report.
pub fn reconcile_startup_with(
    tx: &Transaction<'_>,
    now: i64,
    boot_id: &str,
    notes: &HashMap<i64, String>,
) -> Result<Vec<i64>, StoreError> {
    let ids = ids_of(
        tx,
        "SELECT id FROM run WHERE status IN ('starting', 'running') AND boot_id <> ?1
                              AND worker_id IS NULL ORDER BY id",
        boot_id,
    )?;
    let mut done = Vec::new();
    for id in ids {
        let outcome = Outcome::new(RunStatus::Interrupted).error("server restarted");
        if !finish_run(tx, now, None, id, outcome)? {
            continue;
        }
        let note = notes.get(&id).map_or(NOT_CHECKED, String::as_str);
        tx.execute(
            "UPDATE run SET reaped = ?1 WHERE id = ?2",
            params![clip(note, MAX_REAPED_CHARS), id],
        )?;
        explain_interruption(
            tx,
            now,
            id,
            "the server restarted",
            &format!("Process: {note}."),
        )?;
        done.push(id);
    }
    crate::remote_runs::extend_after_restart(tx, now)?;
    // A working copy still `created` under another boot was never looked at
    // (a crash, or a cancel whose process was still being stopped). Without
    // touching the disk, the safe reading is "may have changes".
    tx.execute(
        "UPDATE run SET worktree_state = 'kept', worktree_note = ?2
         WHERE worktree_state = 'created' AND boot_id <> ?1 AND status NOT IN ('starting', 'running')",
        params![boot_id, STOPPED_BEFORE_INSPECTION],
    )?;
    Ok(done)
}

const MAX_REAPED_CHARS: usize = 200;

/// The comment and the card move of [`reconcile_startup_with`] for one run
/// that was just interrupted, written as its agent's user: "Run n was
/// interrupted because `cause`. `detail`".
pub(crate) fn explain_interruption(
    tx: &Transaction<'_>,
    now: i64,
    run_id: i64,
    cause: &str,
    detail: &str,
) -> Result<(), StoreError> {
    type Found = (
        i64,
        String,
        i64,
        i64,
        Option<String>,
        WorktreeState,
        StateType,
    );
    let (project_id, project, number, user_id, branch, worktree, column): Found = tx.query_row(
        "SELECT p.id, p.key, i.number, a.user_id, r.branch, r.worktree_state, c.state_type
         FROM run r
         JOIN issue i ON i.id = r.issue_id
         JOIN project p ON p.id = r.project_id
         JOIN agent a ON a.id = r.agent_id
         JOIN \"column\" c ON c.id = i.column_id
         WHERE r.id = ?1",
        [run_id],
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
    let actor = Principal {
        user_id,
        role: Role::Agent,
        scope: Scope::Write,
    };
    let mut body = format!("[Aurora] Run {run_id} was interrupted because {cause}. {detail}");
    if let (WorktreeState::Kept, Some(branch)) = (worktree, branch) {
        body.push_str(&format!(" Working copy: kept on branch {branch}."));
    }
    // A plan check did not take the card: it stays where its work is waiting.
    // Neither did the check of a whole card, whose column follows its subtasks.
    let check: bool = tx.query_row(
        "SELECT workflow_link IS ?2
             OR EXISTS (SELECT 1 FROM whole_check w
                        WHERE w.issue_id = run.issue_id AND w.state = 'running')
         FROM run WHERE id = ?1",
        params![run_id, crate::workflow_check::CHECK_LINK],
        |row| row.get(0),
    )?;
    // Moving a workflow's own card back asks for no new check of its plan.
    let own = crate::workflow_check::before_run_write(tx, run_id)?;
    if column == StateType::Started && !check {
        let target: Option<(i64, String)> = tx
            .query_row(
                "SELECT id, name FROM \"column\"
                 WHERE project_id = ?1 AND state_type = 'unstarted' ORDER BY position, id LIMIT 1",
                [project_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        match target {
            Some((column_id, name)) => {
                let moved = issues::move_issue(
                    tx,
                    now,
                    &actor,
                    &project,
                    number,
                    MoveTarget {
                        column_id,
                        ..MoveTarget::default()
                    },
                );
                match moved {
                    Ok(_) => body.push_str(&format!(" The card was moved back to {name}.")),
                    // A workflow's rule keeps the card; the run still ends. The
                    // refusal comes before the move writes anything.
                    Err(StoreError::Rejected(crate::projects::Rejection::Conflict(why)))
                        if why.starts_with("move refused:") =>
                    {
                        body.push_str(&format!(" The card stays where it is: {why}."));
                    }
                    Err(err) => return Err(err),
                }
            }
            None => body.push_str(
                " The card stays where it is: the project has no column of the unstarted kind.",
            ),
        }
    }
    if let Some(own) = own {
        crate::workflow_plan::keep(tx, &own)?;
    }
    comments::add_comment(
        tx,
        now,
        &actor,
        &project,
        number,
        NewComment { body, parent: None },
    )?;
    Ok(())
}

/// At shutdown, after the run tasks stopped: whatever of this boot is still
/// active (created but never launched) becomes `interrupted` ("server
/// stopped").
pub fn interrupt_boot(
    tx: &Transaction<'_>,
    now: i64,
    boot_id: &str,
) -> Result<Vec<i64>, StoreError> {
    // A remote run goes on without this server; its lease decides.
    let ids = ids_of(
        tx,
        "SELECT id FROM run WHERE status IN ('starting', 'running') AND boot_id = ?1
                              AND worker_id IS NULL ORDER BY id",
        boot_id,
    )?;
    let done = interrupt(tx, now, ids, "server stopped")?;
    tx.execute(
        "UPDATE run SET worktree_state = 'kept', worktree_note = ?2
         WHERE worktree_state = 'created' AND boot_id = ?1 AND status NOT IN ('starting', 'running')",
        params![boot_id, STOPPED_BEFORE_INSPECTION],
    )?;
    Ok(done)
}

/// Active runs of the server's own runner that do not belong to `boot_id`:
/// when a live server checks itself after [`reconcile_startup`] there are
/// none. A remote run may outlive the boot that saw it claimed.
pub fn foreign_active_runs(conn: &Connection, boot_id: &str) -> Result<Vec<String>, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT 'run ' || id || ' is ' || status || ' under boot ' || boot_id || ', not the current ' || ?1
         FROM run WHERE status IN ('starting', 'running') AND boot_id <> ?1 AND worker_id IS NULL",
    )?;
    let rows = stmt.query_map([boot_id], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}
