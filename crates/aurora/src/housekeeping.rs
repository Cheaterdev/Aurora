//! What start-up reconciliation leaves for a person: working copies
//! the database does not account for, working copies it expects that are gone,
//! and what was found of each leftover process. Reporting never deletes a
//! folder, kills a process or starts a run; removing a kept copy is
//! [`crate::copies`].
//!
//! The report is computed when asked, from the run rows and
//! `<data folder>/worktrees/`. Paths are relative to the data folder, except
//! the file names inside a copy; an agent never sees any of this (the
//! endpoints are owner only).

use std::path::Path;
use std::time::Duration;

use aurora_store::auth::Principal;
use aurora_store::request_log::{self, Reply, Run};
use aurora_store::runs::{self, WorktreeState};
use aurora_store::rusqlite::Connection;
use aurora_store::{Rejection, Store, StoreError, copies, now_millis};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Serialize;

use crate::copies::Removal;
use crate::gitwork::{Git, Provider, scrub};
use crate::routes::ApiResult;
use crate::{idem, transcript};

/// At most this many entries of each list are returned.
const LIMIT: usize = 500;
/// How long looking into one copy may take.
const LOOK_LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct LeftoverProcess {
    pub run: i64,
    pub pid: Option<i64>,
    /// What start-up found: `killed leftover process <pid>`, `process already
    /// gone`, `pid reused, left alone`, `pid unknown`, ...
    pub note: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct UnknownCopy {
    /// Relative to the data folder, with forward slashes: `worktrees/<name>`.
    pub name: String,
    /// `folder` or `file`.
    pub kind: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct KeptCopy {
    pub run: i64,
    pub branch: Option<String>,
    /// `created` (a run is using it, or it was never settled) or `kept`.
    pub state: WorktreeState,
    /// Whether `worktrees/<run id>` is there.
    pub folder_exists: bool,
    /// Filled by [`report`] for a kept copy of this server.
    pub size_bytes: Option<u64>,
    pub holds: Option<Holds>,
}

/// At most this many uncommitted files of one copy are named.
const NAMED_FILES: usize = 20;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Holds {
    pub uncommitted_files: usize,
    /// The first of them.
    pub files: Vec<String>,
    /// Commits the base branch does not have; `None` when it cannot be told.
    pub unmerged_commits: Option<u64>,
    /// Why the copy cannot be removed, apart from uncommitted files.
    pub kept_because: Option<String>,
    /// Removing it loses nothing: unmerged commits stay on its branch.
    pub removable: bool,
}

impl Holds {
    pub fn summary(&self) -> String {
        if let Some(why) = &self.kept_because {
            return format!("Kept: {why}");
        }
        let commits = match self.unmerged_commits {
            Some(0) => "no commits outside the base branch".to_string(),
            Some(1) => "1 commit not in the base branch".to_string(),
            Some(n) => format!("{n} commits not in the base branch"),
            None => "commits not compared with a base branch".to_string(),
        };
        match self.uncommitted_files {
            0 => format!("No uncommitted files, {commits}"),
            1 => format!("1 uncommitted file, {commits}"),
            n => format!("{n} uncommitted files, {commits}"),
        }
    }
}

pub fn size_text(bytes: u64) -> String {
    const UNITS: [&str; 3] = ["KB", "MB", "GB"];
    let mut size = bytes as f64 / 1024.0;
    let mut unit = 0;
    while size >= 1024.0 && unit + 1 < UNITS.len() {
        size /= 1024.0;
        unit += 1;
    }
    format!("{size:.1} {}", UNITS[unit])
}

/// The bytes of the files under `path`; links are not followed.
fn folder_size(path: &Path) -> u64 {
    let mut total = 0;
    let mut folders = vec![path.to_path_buf()];
    while let Some(folder) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_dir() {
                folders.push(entry.path());
            } else {
                total += meta.len();
            }
        }
    }
    total
}

/// [`scan`], with what each kept copy holds and how large it is.
pub async fn report<P: Provider>(
    store: &Store,
    provider: &P,
    data_dir: &Path,
) -> Result<Report, StoreError> {
    let dir = data_dir.to_path_buf();
    let (mut report, kept) = store
        .read(move |c| Ok((scan(c, &dir)?, copies::kept(c)?)))
        .await?;
    for entry in &mut report.kept_working_copies {
        let Some(copy) = kept.iter().find(|copy| copy.run == entry.run) else {
            continue;
        };
        if !crate::copies::is_ours(data_dir, copy) {
            continue;
        }
        let path = std::path::PathBuf::from(&copy.path);
        let held = provider
            .held(
                Path::new(&copy.repo),
                &path,
                &copy.branch,
                copy.base_ref.as_deref(),
                LOOK_LIMIT,
            )
            .await;
        entry.holds = Some(match held {
            Ok(held) => {
                let kept_because = if copy.card_busy {
                    Some("a run of the card is going".to_string())
                } else {
                    held.blocker
                };
                Holds {
                    removable: kept_because.is_none() && held.uncommitted.is_empty(),
                    uncommitted_files: held.uncommitted.len(),
                    files: held.uncommitted.into_iter().take(NAMED_FILES).collect(),
                    unmerged_commits: held.unmerged,
                    kept_because,
                }
            }
            Err(err) => Holds {
                uncommitted_files: 0,
                files: Vec::new(),
                unmerged_commits: None,
                kept_because: Some(scrub(&err.message, &copy.repo)),
                removable: false,
            },
        });
        if entry.folder_exists {
            entry.size_bytes = tokio::task::spawn_blocking(move || folder_size(&path))
                .await
                .ok();
        }
    }
    Ok(report)
}

/// `POST /api/v1/admin/housekeeping/copies/{run}/remove`. Owner only. A repeat
/// after the removal answers as the first call did.
pub(crate) async fn remove_copy(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    axum::extract::Path(run): axum::extract::Path<i64>,
) -> ApiResult<Response> {
    if !principal.is_owner() {
        return Err(StoreError::from(Rejection::Forbidden(
            "only the owner can remove a working copy".into(),
        ))
        .into());
    }
    // Looked up before the disk is touched: a repeat does nothing, and an id
    // used for another request is refused.
    let request = idem::request_key();
    if let Some(key) = request.clone() {
        let retention = store.request_retention();
        let seen = store
            .write(move |tx| request_log::claim(tx, &key, now_millis(), retention))
            .await?;
        if let Some(replayed) = seen {
            return Ok(idem::respond(Run::Replayed(replayed)));
        }
    }
    let dir = transcript::data_dir(&store);
    let git = Git::system();
    let actor = principal.user_id;
    let done = crate::copies::remove_for_owner(&store, &git, &dir, run, actor, request).await?;
    let branch_kept = match done {
        Some(Removal::Removed { branch_kept }) => {
            let body = crate::copies::removed_body(run, branch_kept);
            return Ok(idem::respond(Run::Fresh(Reply::new(200, body))));
        }
        Some(Removal::Kept(why)) => {
            return Err(StoreError::from(Rejection::Conflict(why)).into());
        }
        None => {
            let found = store.read(move |c| runs::get_run(c, run)).await?.run;
            match found.worktree_note {
                Some(note) if note.starts_with(copies::REMOVED_LATER) => {
                    note.contains("stay on the branch")
                }
                _ => {
                    return Err(StoreError::from(Rejection::Conflict(
                        "the run has no kept working copy".into(),
                    ))
                    .into());
                }
            }
        }
    };
    // Removed before this request: only its id is left to record.
    idem::json(&store, StatusCode::OK, move |_| {
        Ok(serde_json::json!({ "run": run, "branch_kept": branch_kept }))
    })
    .await
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Report {
    pub leftover_processes: Vec<LeftoverProcess>,
    pub unknown_working_copies: Vec<UnknownCopy>,
    pub kept_working_copies: Vec<KeptCopy>,
    pub checked_at: i64,
}

/// Runs only ever have a working copy under this folder of the data folder.
pub fn worktrees_dir(data_dir: &Path) -> std::path::PathBuf {
    data_dir.join("worktrees")
}

/// Builds the report. Blocking (reads a directory): call it from a database
/// read closure or a blocking thread.
pub fn scan(conn: &Connection, data_dir: &Path) -> Result<Report, StoreError> {
    let mut stmt = conn.prepare(
        "SELECT id, pid, reaped FROM run WHERE reaped IS NOT NULL ORDER BY id DESC LIMIT ?1",
    )?;
    let leftover_processes = stmt
        .query_map([LIMIT as i64], |row| {
            Ok(LeftoverProcess {
                run: row.get(0)?,
                pid: row.get(1)?,
                note: row.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let root = worktrees_dir(data_dir);
    let mut stmt = conn.prepare(
        "SELECT id, branch, worktree_state FROM run
         WHERE worktree_state IN ('created', 'kept') ORDER BY id DESC LIMIT ?1",
    )?;
    let kept_working_copies = stmt
        .query_map([LIMIT as i64], |row| {
            let id: i64 = row.get(0)?;
            Ok(KeptCopy {
                run: id,
                branch: row.get(1)?,
                state: row.get(2)?,
                folder_exists: root.join(id.to_string()).is_dir(),
                size_bytes: None,
                holds: None,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut known = std::collections::HashSet::new();
    let mut stmt =
        conn.prepare("SELECT id FROM run WHERE worktree_state IN ('created', 'kept')")?;
    for id in stmt.query_map([], |row| row.get::<_, i64>(0))? {
        known.insert(id?.to_string());
    }
    let mut unknown_working_copies = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&root) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            // A removal in progress belongs to its run.
            if known.contains(name.strip_suffix(".removing").unwrap_or(&name)) {
                continue;
            }
            let kind = if entry.file_type().is_ok_and(|t| t.is_dir()) {
                "folder"
            } else {
                "file"
            };
            unknown_working_copies.push(UnknownCopy {
                name: format!("worktrees/{name}"),
                kind,
            });
        }
    }
    unknown_working_copies.sort_by(|a, b| a.name.cmp(&b.name));
    unknown_working_copies.truncate(LIMIT);

    Ok(Report {
        leftover_processes,
        unknown_working_copies,
        kept_working_copies,
        checked_at: now_millis(),
    })
}

/// One log line per finding, at start-up (after reconciliation). Nothing is
/// changed. A problem reading is logged and ignored: this is a courtesy.
pub async fn log_at_startup(store: &Store, data_dir: &Path) {
    let dir = data_dir.to_path_buf();
    let report = store.read(move |c| scan(c, &dir)).await;
    let report = match report {
        Ok(report) => report,
        Err(err) => {
            tracing::warn!(error = %err, "could not look for unknown working copies");
            return;
        }
    };
    for copy in &report.unknown_working_copies {
        tracing::warn!(
            entry = %copy.name,
            "unknown working copy: not matched by any run; left alone (see docs/operations.md, Housekeeping)"
        );
    }
    for copy in report
        .kept_working_copies
        .iter()
        .filter(|c| !c.folder_exists)
    {
        tracing::warn!(
            run = copy.run,
            state = copy.state.as_str(),
            "a working copy the database expects is missing from the data folder"
        );
    }
    let kept = report
        .kept_working_copies
        .iter()
        .filter(|c| c.folder_exists)
        .count();
    tracing::info!(
        unknown = report.unknown_working_copies.len(),
        kept,
        "working copies checked; nothing was deleted"
    );
}

/// `GET /api/v1/admin/housekeeping`. Owner only.
pub(crate) async fn get_report(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
) -> ApiResult<Response> {
    if !principal.is_owner() {
        return Err(StoreError::from(Rejection::Forbidden(
            "only the owner can read the housekeeping report".into(),
        ))
        .into());
    }
    let dir = transcript::data_dir(&store);
    let report = report(&store, &Git::system(), &dir).await?;
    Ok(Json(report).into_response())
}
