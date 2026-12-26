//! Failpoints: named places in the write path where a test can kill the
//! process (as power loss would) to prove that no acknowledged change is lost
//! and no half-applied change is visible. This module is the one list of them.
//!
//! | name                           | where it fires                                                            | what a restart must show                                        |
//! |--------------------------------|---------------------------------------------------------------------------|-----------------------------------------------------------------|
//! | `before_commit`                | writer thread, change and event written, `COMMIT` not yet issued          | nothing of the change; a retry with the same request id applies |
//! | `after_commit`                 | writer thread, right after `COMMIT`, before the caller is told            | the whole change and its event, request id recorded             |
//! | `after_commit_before_response` | HTTP layer, change committed, response not yet written                    | same as `after_commit`; a retry is replayed, not applied twice  |
//! | `before_event_delivery`        | live stream / consumer poll: events read, none sent to the client yet     | events still in the log; a consumer that never acked sees them again |
//! | `mid_migration`                | inside a migration's transaction, SQL run, version row not recorded       | old schema intact; the next start migrates once, backup exists  |
//! | `mid_ack`                      | consumer ack transaction, cursor updated, `COMMIT` not yet issued         | the cursor where it was; the events are delivered again         |
//! | `backup_mid_copy`              | full backup, database and files copied into the `.tmp` folder, no manifest | no accepted backup: the folder keeps its `.tmp` name and is swept by the next backup |
//! | `restore_staged`               | restore, files copied into the staging folder, nothing placed yet         | no database file and no data folder; a second restore works     |
//!
//! | `run_after_create`             | runner, run row committed as `starting`, process not spawned              | the run is `interrupted`, key revoked, no second run for the event |
//! | `run_after_worktree`           | runner, working copy made and recorded, process not spawned               | the run is `interrupted`, working copy `kept` and still on disk |
//! | `run_after_spawn`              | runner, process spawned, run not yet marked `running`                     | same; the stray process is reaped at the next start             |
//! | `run_before_finish`            | runner, process exited, the finish not yet committed                      | same                                                            |
//! | `run_after_transcript_write`   | runner, a batch of output appended to the transcript, process still running; or a worker's batch appended, not yet recorded | same; the transcript file is readable up to its last complete line; a worker's batch is cut off and appended once when resent |
//! | `run_after_queue`              | runner, a run committed as `queued` (limits reached), nothing else done   | the run is still `queued`, no key, no process; it is promoted once, never twice |
//! | `run_after_promote`            | scheduler, a queued run committed as `starting` (key, plan), not spawned  | the run is `interrupted` (it was active), key revoked; nothing starts twice |
//! | `reconcile_after_kill`         | start-up, a leftover process was killed, the database not yet updated    | the next start finds it gone ("process already gone"); the run ends `interrupted` once, one comment, one card move |
//! | `extension_mid_register`       | registering an extension: user, key, record, cursor and event written, `COMMIT` not yet issued | no extension, no user, no key, no cursor, no event; registering again with the same request id applies once |
//! | `webhook_mid_step`             | webhook consumer: delivery rows written for a batch of events, cursor not yet moved, `COMMIT` not yet issued | no delivery rows and the cursor where it was; after the restart each matching event has exactly one delivery |
//! | `workflow_mid_write`           | saving a workflow: its row, nodes and links written, event not yet, `COMMIT` not yet issued | the definition as it was before (none, for a new one); a retry with the same request id applies once |
//! | `workflow_mid_fire`            | the workflow engine decided a due firing: run row, markers, firing state and event written, `COMMIT` not yet issued | the firing is still `pending`, no run; after the restart it is decided once |
//! | `workflow_mid_answer`          | confirming or rejecting a waiting firing: its state and event written, `COMMIT` not yet issued | the firing is still `waiting`; a retry with the same request id applies once |
//! | `idea_planner_mid_attention`   | the workflow engine read a planner run's end: the idea's attention row and its event written, cursor not yet moved, `COMMIT` not yet issued | no attention row and no event; after the restart the run's end is read again and recorded once |
//! | `gate_recheck_mid_step`        | the gate re-check read a batch of events: the new decisions written, cursor moved, `COMMIT` not yet issued | no new decision and the cursor where it was; after the restart each decision is written once |
//! | `worker_mid_change`            | pairing, revoking or changing the settings of a worker: the change and its event written, `COMMIT` not yet issued | nothing of it: no worker, user or key (the code still unused), or the worker and its settings as they were; a retry applies once |
//! | `change_mid_write`             | a run's end: the task's change and the new revision written, their events not yet, `COMMIT` not yet issued | nothing of the run's end: no change, no revision, no event; on restart the run is `interrupted`, then its kept copy is read and they are recorded together |
//! | `integration_after_provider`   | integrating a change: the attempt committed as `pending`, the provider answered (the base branch may have moved), nothing of the answer recorded | the attempt still `pending`, the change as it was; the base branch at its old or its new revision, never between; a repeat with the same request id records the outcome once, with no second merge |
//! | `integration_mid_finish`       | integrating a change: the attempt's outcome (and the change's new state) written, the outcome's event not yet, `COMMIT` not yet issued | the same as `integration_after_provider` |
//! | `review_mid_decision`          | recording a review decision: the decision and the review's new state written, the event not yet, `COMMIT` not yet issued | nothing of it: no decision, the review's state as it was, no event; a retry with the same request id applies once |
//! | `cycle_mid_state`              | changing a cycle's state: the new state written, the event not yet, `COMMIT` not yet issued | the cycle in its old state and no event; a retry with the same request id applies once |
//! | `artifact_mid_upload`          | storing an uploaded file: written to its temporary name and flushed, not yet renamed | no file under its final name, no row; the temporary name is not served or counted; the upload can be repeated |
//! | `artifact_before_row`          | an uploaded file is in place under its hash, the revision row not yet written | a whole file that no row points at, no row, no event; a retry with the same request id applies once |
//! | `artifact_before_delete`       | retention: rows marked as removed and committed, their files not yet deleted | the revisions read as removed and nothing is lost that was kept; the next start deletes the files |
//! | `copy_after_set_aside`         | removing a kept working copy: checked and renamed to `<run id>.removing`, nothing deleted or recorded | the run still says `kept`; the next start deletes what was set aside and records the removal once |
//! | `thread_mid_remove`            | retention: an old thread's rows deleted and its folder set aside, `COMMIT` not yet issued | the thread as it was; the next pass removes it |
//! | `thread_before_delete`         | retention: the removal committed, the set-aside folder not yet deleted    | no thread; the next pass deletes the folder |
//!
//! `before_commit` and `after_commit` are in [`crate::Store::write`], so they
//! cover every write of the server except the start-up and hourly purge of old
//! request ids (maintenance, deliberately left out so that a hit count counts
//! writes a client asked for).
//!
//! # Arming
//!
//! Set `AURORA_TEST_FAILPOINT=<name>` to abort on the first hit, or
//! `<name>:<n>` to abort on the n-th hit (n counts only hits of that point in
//! this process, starting at 1). Only one failpoint is armed per process. The
//! process ends with `std::process::abort`: no destructors, no flushing.
//!
//! # Not in release builds
//!
//! [`hit`] does something only when this crate is built for its own tests or
//! with the `failpoints` cargo feature (the `aurora` crate enables it for its
//! dev-dependency, i.e. for `cargo test`). A plain `cargo build` or
//! `cargo build --release` compiles `hit` to nothing and the environment
//! variable name is not in the binary (see docs/operations.md for the check).

/// The places a test can kill the process; see the table in the module docs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Point {
    BeforeCommit,
    AfterCommit,
    AfterCommitBeforeResponse,
    BeforeEventDelivery,
    MidMigration,
    MidAck,
    BackupMidCopy,
    RestoreStaged,
    RunAfterCreate,
    RunAfterWorktree,
    RunAfterSpawn,
    RunBeforeFinish,
    RunAfterTranscriptWrite,
    RunAfterQueue,
    RunAfterPromote,
    ReconcileAfterKill,
    ExtensionMidRegister,
    WebhookMidStep,
    WorkflowMidWrite,
    WorkflowMidFire,
    WorkflowMidAnswer,
    IdeaPlannerMidAttention,
    GateRecheckMidStep,
    WorkerMidChange,
    ChangeMidWrite,
    IntegrationAfterProvider,
    IntegrationMidFinish,
    ReviewMidDecision,
    ArtifactMidUpload,
    ArtifactBeforeRow,
    ArtifactBeforeDelete,
    CopyAfterSetAside,
    CycleMidState,
    ThreadMidRemove,
    ThreadBeforeDelete,
}

impl Point {
    pub const ALL: [Point; 35] = [
        Point::BeforeCommit,
        Point::AfterCommit,
        Point::AfterCommitBeforeResponse,
        Point::BeforeEventDelivery,
        Point::MidMigration,
        Point::MidAck,
        Point::BackupMidCopy,
        Point::RestoreStaged,
        Point::RunAfterCreate,
        Point::RunAfterWorktree,
        Point::RunAfterSpawn,
        Point::RunBeforeFinish,
        Point::RunAfterTranscriptWrite,
        Point::RunAfterQueue,
        Point::RunAfterPromote,
        Point::ReconcileAfterKill,
        Point::ExtensionMidRegister,
        Point::WebhookMidStep,
        Point::WorkflowMidWrite,
        Point::WorkflowMidFire,
        Point::WorkflowMidAnswer,
        Point::IdeaPlannerMidAttention,
        Point::GateRecheckMidStep,
        Point::WorkerMidChange,
        Point::ChangeMidWrite,
        Point::IntegrationAfterProvider,
        Point::IntegrationMidFinish,
        Point::ReviewMidDecision,
        Point::ArtifactMidUpload,
        Point::ArtifactBeforeRow,
        Point::ArtifactBeforeDelete,
        Point::CopyAfterSetAside,
        Point::CycleMidState,
        Point::ThreadMidRemove,
        Point::ThreadBeforeDelete,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Point::BeforeCommit => "before_commit",
            Point::AfterCommit => "after_commit",
            Point::AfterCommitBeforeResponse => "after_commit_before_response",
            Point::BeforeEventDelivery => "before_event_delivery",
            Point::MidMigration => "mid_migration",
            Point::MidAck => "mid_ack",
            Point::BackupMidCopy => "backup_mid_copy",
            Point::RestoreStaged => "restore_staged",
            Point::RunAfterCreate => "run_after_create",
            Point::RunAfterWorktree => "run_after_worktree",
            Point::RunAfterSpawn => "run_after_spawn",
            Point::RunBeforeFinish => "run_before_finish",
            Point::RunAfterTranscriptWrite => "run_after_transcript_write",
            Point::RunAfterQueue => "run_after_queue",
            Point::RunAfterPromote => "run_after_promote",
            Point::ReconcileAfterKill => "reconcile_after_kill",
            Point::ExtensionMidRegister => "extension_mid_register",
            Point::WebhookMidStep => "webhook_mid_step",
            Point::WorkflowMidWrite => "workflow_mid_write",
            Point::WorkflowMidFire => "workflow_mid_fire",
            Point::WorkflowMidAnswer => "workflow_mid_answer",
            Point::IdeaPlannerMidAttention => "idea_planner_mid_attention",
            Point::GateRecheckMidStep => "gate_recheck_mid_step",
            Point::WorkerMidChange => "worker_mid_change",
            Point::ChangeMidWrite => "change_mid_write",
            Point::IntegrationAfterProvider => "integration_after_provider",
            Point::IntegrationMidFinish => "integration_mid_finish",
            Point::ReviewMidDecision => "review_mid_decision",
            Point::ArtifactMidUpload => "artifact_mid_upload",
            Point::ArtifactBeforeRow => "artifact_before_row",
            Point::ArtifactBeforeDelete => "artifact_before_delete",
            Point::CopyAfterSetAside => "copy_after_set_aside",
            Point::CycleMidState => "cycle_mid_state",
            Point::ThreadMidRemove => "thread_mid_remove",
            Point::ThreadBeforeDelete => "thread_before_delete",
        }
    }

    pub fn parse(name: &str) -> Option<Point> {
        Point::ALL.into_iter().find(|point| point.name() == name)
    }
}

/// `name` or `name:n` (n of 1 or more) to the point and the hit that kills.
pub fn parse_spec(spec: &str) -> Option<(Point, u64)> {
    let (name, hit) = match spec.split_once(':') {
        Some((name, count)) => (name, count.parse::<u64>().ok().filter(|n| *n >= 1)?),
        None => (spec, 1),
    };
    Some((Point::parse(name)?, hit))
}

/// `true` when this build can kill the process at a failpoint.
pub const fn compiled_in() -> bool {
    cfg!(any(test, feature = "failpoints"))
}

#[cfg(any(test, feature = "failpoints"))]
mod armed {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{Point, parse_spec};

    /// The environment variable that arms a failpoint, see the module docs.
    pub const ENV: &str = "AURORA_TEST_FAILPOINT";

    static ARMED: OnceLock<Option<(Point, u64)>> = OnceLock::new();
    static HITS: AtomicU64 = AtomicU64::new(0);

    pub fn hit(point: Point) {
        let armed = ARMED.get_or_init(|| std::env::var(ENV).ok().and_then(|s| parse_spec(&s)));
        let Some((wanted, nth)) = *armed else {
            return;
        };
        if wanted == point && HITS.fetch_add(1, Ordering::SeqCst) + 1 == nth {
            std::process::abort();
        }
    }
}

/// Kills the process here if `point` is armed and this is the hit asked for.
#[cfg(any(test, feature = "failpoints"))]
pub fn hit(point: Point) {
    armed::hit(point);
}

#[cfg(not(any(test, feature = "failpoints")))]
#[inline(always)]
pub fn hit(_point: Point) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn specs_name_a_point_and_an_optional_hit() {
        assert_eq!(
            parse_spec("after_commit"),
            Some((Point::AfterCommit, 1)),
            "no count means the first hit"
        );
        assert_eq!(parse_spec("mid_ack:17"), Some((Point::MidAck, 17)));
        assert_eq!(parse_spec("mid_ack:0"), None);
        assert_eq!(parse_spec("mid_ack:x"), None);
        assert_eq!(parse_spec("nope"), None);
        assert_eq!(parse_spec(""), None);
    }

    #[test]
    fn every_point_round_trips_through_its_name() {
        for point in Point::ALL {
            assert_eq!(Point::parse(point.name()), Some(point));
        }
    }

    #[test]
    fn the_module_docs_list_every_point() {
        let source = include_str!("failpoints.rs");
        for point in Point::ALL {
            assert!(
                source.contains(&format!("| `{}`", point.name())),
                "{point:?}"
            );
        }
    }
}
