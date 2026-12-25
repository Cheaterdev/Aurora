//! The version-control provider interface: what the runner and a worker need
//! from a source-control system, independent of git. See
//! `docs/version-control.md` for the inventory it was drawn from and which
//! operations are used today.
//!
//! [`crate::git::Git`] is the git provider; the runner, a worker and the
//! project settings reach git only through this trait. The rules every
//! implementation keeps:
//!
//! * **Plain types in and out.** Paths, strings, revision ids, lists; no
//!   provider handle leaks out.
//! * **Every call has a time limit**, passed in as `limit`. A call that runs
//!   out returns [`ErrorKind::Timeout`] and leaves no half-made state that a
//!   repeat of the same call cannot finish or undo.
//! * **Every call is safe to repeat** with the same arguments: a repeat after
//!   success returns the same result, a repeat after a failure or a crash
//!   either finishes the work or fails the same way. Each method says what
//!   that means for it.
//! * **Revision ids are the only stable references.** Branch names go in to
//!   say where to work; what comes back, and what a caller stores, is a
//!   [`RevisionId`].
//! * **Platform differences stay out of this module.** An implementation keeps
//!   them in its own `platform` module chosen at build time (as `git` does),
//!   and must work on Windows without WSL.

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Longest revision id accepted, in bytes.
pub const MAX_REVISION_BYTES: usize = 256;

/// A revision as the provider names it (for git, a full commit SHA). Opaque
/// to the caller: compared and stored, never parsed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct RevisionId(String);

impl RevisionId {
    /// Refuses an empty id, one longer than [`MAX_REVISION_BYTES`], one with
    /// whitespace or control characters, and one starting with `-` (it would
    /// read as an option on a command line).
    pub fn new(id: impl Into<String>) -> Result<RevisionId, ProviderError> {
        let id = id.into();
        let valid = !id.is_empty()
            && id.len() <= MAX_REVISION_BYTES
            && !id.starts_with('-')
            && !id.chars().any(|c| c.is_whitespace() || c.is_control());
        if valid {
            Ok(RevisionId(id))
        } else {
            Err(ProviderError::new(
                ErrorKind::Invalid,
                format!("{id:?} is not a revision id"),
            ))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RevisionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How a file differs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileStatus {
    Added,
    Modified,
    Deleted,
    /// Moved from the path given.
    Renamed {
        from: String,
    },
    /// Copied from the path given.
    Copied {
        from: String,
    },
    /// Its kind changed (a file became a link, for example).
    TypeChanged,
    /// In the working copy and not known to the provider.
    Untracked,
}

/// One file that differs, its path relative to the working copy's top
/// folder with `/` between parts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub status: FileStatus,
}

impl ChangedFile {
    /// Refuses an empty path, an absolute one and one with a NUL; the same
    /// for the old path of a rename or copy.
    pub fn new(path: impl Into<String>, status: FileStatus) -> Result<ChangedFile, ProviderError> {
        let path = path.into();
        let from = match &status {
            FileStatus::Renamed { from } | FileStatus::Copied { from } => Some(from.as_str()),
            _ => None,
        };
        for candidate in std::iter::once(path.as_str()).chain(from) {
            if !is_relative_path(candidate) {
                return Err(ProviderError::new(
                    ErrorKind::Invalid,
                    format!("{candidate:?} is not a path inside the working copy"),
                ));
            }
        }
        Ok(ChangedFile { path, status })
    }

    /// Every path the change touches: the path, and the old one of a rename
    /// or copy.
    pub fn paths(&self) -> Vec<&str> {
        let mut out = vec![self.path.as_str()];
        if let FileStatus::Renamed { from } | FileStatus::Copied { from } = &self.status {
            out.push(from.as_str());
        }
        out
    }
}

fn is_relative_path(path: &str) -> bool {
    !path.is_empty()
        && !path.contains('\0')
        && !path.starts_with('/')
        && !path.starts_with('\\')
        // `C:...` on Windows.
        && !(path.len() >= 2 && path.as_bytes()[1] == b':')
}

/// Why two lines of work cannot be joined without a person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictKind {
    /// Both changed the same part of a file.
    Content,
    /// Both added a file at the same path.
    BothAdded,
    /// One deleted a file the other changed.
    DeletedAndChanged,
    /// A rename on one side clashes with the other side.
    Rename,
    /// Anything else the provider reports.
    Other,
}

/// One conflict and every file involved in it (more than one for a rename).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    pub kind: ConflictKind,
    /// Sorted, without repeats, never empty.
    pub files: Vec<String>,
}

impl Conflict {
    pub fn new(kind: ConflictKind, files: Vec<String>) -> Result<Conflict, ProviderError> {
        let mut files = files;
        if let Some(bad) = files.iter().find(|path| !is_relative_path(path)) {
            return Err(ProviderError::new(
                ErrorKind::Invalid,
                format!("{bad:?} is not a path inside the working copy"),
            ));
        }
        files.sort();
        files.dedup();
        if files.is_empty() {
            return Err(ProviderError::new(
                ErrorKind::Invalid,
                "a conflict names at least one file",
            ));
        }
        Ok(Conflict { kind, files })
    }
}

/// What went wrong, in terms a caller can act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// The provider's tool is not installed or cannot be started.
    Missing,
    /// The call ran out of its time limit.
    Timeout,
    /// An argument was refused before anything ran.
    Invalid,
    /// A repository, branch or revision does not exist.
    NotFound,
    /// The call would lose work or overwrite something it did not make, so
    /// nothing was done.
    Refused,
    /// The other side moved since the caller looked (an expected revision no
    /// longer matches).
    Stale,
    /// A remote could not be reached or would not answer.
    Unavailable,
    /// The tool ran and failed for another reason.
    Failed,
    /// This provider does not do this operation (yet); nothing was done.
    Unsupported,
}

/// A provider's error: a kind and a message fit to show a person. A message
/// never names a folder an agent must not learn; implementations scrub it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderError {
    pub kind: ErrorKind,
    pub message: String,
}

impl ProviderError {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> ProviderError {
        ProviderError {
            kind,
            message: message.into(),
        }
    }

    /// The same call may succeed later without anything else changing.
    pub fn is_retryable(&self) -> bool {
        matches!(self.kind, ErrorKind::Timeout | ErrorKind::Unavailable)
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProviderError {}

/// Where a run's working copy comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// A repository on this machine (the server's own runs).
    Local { repo: PathBuf },
    /// A remote address, kept in a local cache folder (a worker's clone).
    Remote { url: String, cache: PathBuf },
}

/// What [`Provider::prepare`] makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrepareRequest {
    pub source: Source,
    /// The working copy's folder; the caller decides it.
    pub path: PathBuf,
    /// The run's own new line of work.
    pub branch: String,
    /// The line to start from; `None`: the repository's default.
    pub base: Option<String>,
}

/// A working copy made for a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prepared {
    /// The name of the line it started from, as resolved.
    pub base_name: String,
    /// The revision it started from: what the caller stores.
    pub base: RevisionId,
}

/// What a working copy holds beyond the revision it started from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Changes {
    /// The revision checked out now.
    pub head: RevisionId,
    /// Revisions recorded beyond the base.
    pub ahead: u64,
    /// `head` is not the base (it may also have moved to another history).
    pub moved: bool,
    /// The one-line summary of `head`, when there are revisions beyond the base.
    pub subject: Option<String>,
    /// Files that differ between the base and `head`.
    pub recorded: Vec<ChangedFile>,
    /// `recorded` could not be read in full, so it says nothing about what
    /// did not change.
    pub unlisted: bool,
    /// Files changed in the folder and not recorded, untracked ones included.
    pub unrecorded: Vec<ChangedFile>,
}

impl Changes {
    pub fn has_changes(&self) -> bool {
        self.moved || self.ahead > 0 || !self.unrecorded.is_empty()
    }

    /// Files changed and not recorded, untracked ones included (a rename
    /// counts once).
    pub fn changed_files(&self) -> i64 {
        i64::try_from(self.unrecorded.len()).unwrap_or(i64::MAX)
    }

    /// How many of [`Changes::changed_files`] the provider does not track.
    pub fn untracked(&self) -> i64 {
        let count = self
            .unrecorded
            .iter()
            .filter(|file| file.status == FileStatus::Untracked)
            .count();
        i64::try_from(count).unwrap_or(i64::MAX)
    }

    /// Every path touched and not recorded (both names of a rename), sorted,
    /// without repeats.
    pub fn uncommitted(&self) -> Vec<String> {
        sorted_paths(&self.unrecorded)
    }

    /// Every path that differs from the base, recorded or not, sorted,
    /// without repeats.
    pub fn files(&self) -> Vec<String> {
        let mut all: Vec<ChangedFile> = self.unrecorded.clone();
        all.extend(self.recorded.iter().cloned());
        sorted_paths(&all)
    }
}

fn sorted_paths(files: &[ChangedFile]) -> Vec<String> {
    let mut out: Vec<String> = files
        .iter()
        .flat_map(|file| file.paths().into_iter().map(str::to_string))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The difference between two revisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diff {
    pub files: Vec<ChangedFile>,
    /// Lines added and removed per file, by the file's (new) path; never cut.
    pub counts: Vec<LineCount>,
    /// The patch text, cut at the caller's limit. Its files come in the
    /// order of `files`.
    pub patch: String,
    /// `patch` was cut.
    pub truncated: bool,
}

/// Lines added and removed in one file of a [`Diff`]; both `None` for a file
/// the provider holds as binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineCount {
    pub path: String,
    pub added: Option<u64>,
    pub removed: Option<u64>,
}

impl LineCount {
    pub fn binary(&self) -> bool {
        self.added.is_none() && self.removed.is_none()
    }
}

/// The result of [`Provider::integrate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Integration {
    /// The target now contains the work, at this revision.
    Integrated(RevisionId),
    /// Nothing was changed; these must be resolved first.
    Conflicts(Vec<Conflict>),
}

/// What a kept working copy holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Held {
    /// Whether the folder is there.
    pub present: bool,
    /// Changed and new files that are not committed; ignored ones not counted.
    pub uncommitted: Vec<String>,
    /// Commits of the copy and its line of work that the base line does not
    /// have; `None` when it cannot be told.
    pub unmerged: Option<u64>,
    /// Another reason why the copy must stay.
    pub blocker: Option<String>,
}

/// Where a working copy is while it is being removed.
pub fn aside_of(copy: &Path) -> PathBuf {
    let mut name = copy.file_name().unwrap_or_default().to_os_string();
    name.push(".removing");
    copy.with_file_name(name)
}

/// A source-control system as the runner sees it. Methods return futures
/// that are `Send`, so a caller can run them on any task.
pub trait Provider: Send + Sync {
    /// Checks that `repo` is a usable repository and returns its canonical top
    /// folder. Used today (project settings). Read only.
    fn check_repository(
        &self,
        repo: &str,
        limit: Duration,
    ) -> impl Future<Output = Result<PathBuf, ProviderError>> + Send;

    /// Checks that the line `name` exists in `repo`. Used today. Read only.
    fn check_base(
        &self,
        repo: &Path,
        name: &str,
        limit: Duration,
    ) -> impl Future<Output = Result<(), ProviderError>> + Send;

    /// Makes the run's working copy on its own new line, from the base
    /// (fetching a [`Source::Remote`] first). Used today. A repeat with the
    /// same request returns the same [`Prepared`] when the copy is already
    /// there on that branch at that base, untouched; anything else at `path`
    /// or on `branch` is [`ErrorKind::Refused`] and left alone.
    fn prepare(
        &self,
        request: &PrepareRequest,
        limit: Duration,
    ) -> impl Future<Output = Result<Prepared, ProviderError>> + Send;

    /// [`Provider::prepare`] for a run that continues the work of an earlier
    /// working copy `from` of the same repository: the new copy starts on its
    /// own new line from the revision `from` has checked out (so everything
    /// `from` recorded is in it), and the files `from` holds changed and not
    /// recorded, new ones included, are carried over as unrecorded changes.
    /// `from` and its line are only read, never changed. On any failure what
    /// this call made is removed again and the error says why, so the caller
    /// can start fresh. `base` of the request is not used. Returns the line and
    /// revision the new copy started from. New. Without it a provider is
    /// [`ErrorKind::Unsupported`].
    fn prepare_continuing(
        &self,
        request: &PrepareRequest,
        from: &Path,
        limit: Duration,
    ) -> impl Future<Output = Result<Prepared, ProviderError>> + Send {
        let _ = (request, from, limit);
        async {
            Err(ProviderError::new(
                ErrorKind::Unsupported,
                "this provider cannot continue earlier work",
            ))
        }
    }

    /// [`Provider::prepare`] for a run that goes on from `revision`: the new
    /// copy starts there on its own new line. `base` of the request is only
    /// reported back as the name of the line. A `revision` that is not in the
    /// repository is [`ErrorKind::NotFound`]. New. Without it a provider is
    /// [`ErrorKind::Unsupported`].
    fn prepare_at(
        &self,
        request: &PrepareRequest,
        revision: &RevisionId,
        limit: Duration,
    ) -> impl Future<Output = Result<Prepared, ProviderError>> + Send {
        let _ = (request, revision, limit);
        async {
            Err(ProviderError::new(
                ErrorKind::Unsupported,
                "this provider cannot start from a revision",
            ))
        }
    }

    /// Whether the history of `revision` holds `earlier`. `false` when
    /// `earlier` is not in `repo`. New. Read only. Without it a provider is
    /// [`ErrorKind::Unsupported`].
    fn contains(
        &self,
        repo: &Path,
        revision: &RevisionId,
        earlier: &RevisionId,
        limit: Duration,
    ) -> impl Future<Output = Result<bool, ProviderError>> + Send {
        let _ = (repo, revision, earlier, limit);
        async {
            Err(ProviderError::new(
                ErrorKind::Unsupported,
                "this provider cannot compare histories",
            ))
        }
    }

    /// Makes a throwaway copy of `revision` at `path`, on no line of its own:
    /// for running commands against exactly that revision. A revision that is
    /// not in `repo` is [`ErrorKind::NotFound`]. New. Without it a provider is
    /// [`ErrorKind::Unsupported`].
    fn checkout(
        &self,
        repo: &Path,
        path: &Path,
        revision: &RevisionId,
        limit: Duration,
    ) -> impl Future<Output = Result<(), ProviderError>> + Send {
        let _ = (repo, path, revision, limit);
        async {
            Err(ProviderError::new(
                ErrorKind::Unsupported,
                "this provider cannot check out a revision",
            ))
        }
    }

    /// Deletes a [`Provider::checkout`] copy and whatever was written into it.
    /// A repeat once it is gone does nothing. New.
    fn discard(
        &self,
        repo: &Path,
        path: &Path,
        limit: Duration,
    ) -> impl Future<Output = Result<(), ProviderError>> + Send {
        let _ = (repo, path, limit);
        async {
            Err(ProviderError::new(
                ErrorKind::Unsupported,
                "this provider cannot discard a checkout",
            ))
        }
    }

    /// What the working copy holds beyond `base`. Used today (run end, the
    /// changed files checked against declared areas). Read only.
    fn changes(
        &self,
        copy: &Path,
        base: &RevisionId,
        limit: Duration,
    ) -> impl Future<Output = Result<Changes, ProviderError>> + Send;

    /// The difference between two revisions, the patch cut at `max_bytes`;
    /// a moved file is one entry ([`FileStatus::Renamed`]). Read only.
    fn diff(
        &self,
        copy: &Path,
        from: &RevisionId,
        to: &RevisionId,
        max_bytes: usize,
        limit: Duration,
    ) -> impl Future<Output = Result<Diff, ProviderError>> + Send;

    /// Brings the local repository of `source` up to date with its remote
    /// (for a [`Source::Remote`], cloned into its cache when not there yet)
    /// and checks that `revision`, when given, is then present. `None` is a
    /// worker's whole-clone fetch, used today; a [`Source::Local`] has no
    /// remote to fetch and is only checked. A repeat does no harm.
    fn fetch(
        &self,
        source: &Source,
        revision: Option<&RevisionId>,
        limit: Duration,
    ) -> impl Future<Output = Result<(), ProviderError>> + Send;

    /// Sends the line `branch` of the working copy to its remote, expected at
    /// `revision`, and returns the revision the remote now has. New. A repeat
    /// once the remote has `revision` does nothing; a remote line that moved
    /// elsewhere is [`ErrorKind::Stale`].
    fn publish(
        &self,
        copy: &Path,
        branch: &str,
        revision: &RevisionId,
        limit: Duration,
    ) -> impl Future<Output = Result<RevisionId, ProviderError>> + Send;

    /// Brings the working copy's line up to date with `base` (the newest
    /// revision of the line it started from), returning the new head, or the
    /// conflicts and nothing changed. New. A repeat when `base` is in the
    /// line already returns the current head.
    fn update(
        &self,
        copy: &Path,
        base: &RevisionId,
        limit: Duration,
    ) -> impl Future<Output = Result<Integration, ProviderError>> + Send;

    /// The newest revision of the line `name` in `repo`: what a caller passes
    /// as `expected` to [`Provider::integrate`]. [`ErrorKind::NotFound`] when
    /// there is no such line. Read only.
    fn tip(
        &self,
        repo: &Path,
        name: &str,
        limit: Duration,
    ) -> impl Future<Output = Result<RevisionId, ProviderError>> + Send;

    /// The line [`Provider::integrate`] into `name` (`None`: the repository's
    /// default line) would refuse because a working copy has it checked out,
    /// so a caller can say so beforehand; `None` when nothing holds it. New.
    /// Read only. Without it a provider is [`ErrorKind::Unsupported`].
    fn checked_out_line(
        &self,
        repo: &Path,
        name: Option<&str>,
        limit: Duration,
    ) -> impl Future<Output = Result<Option<String>, ProviderError>> + Send {
        let _ = (repo, name, limit);
        async {
            Err(ProviderError::new(
                ErrorKind::Unsupported,
                "this provider cannot tell what is checked out",
            ))
        }
    }

    /// Joins `revision` into the line `target`, only if `target` is still at
    /// `expected`; else [`ErrorKind::Stale`] and nothing changes. A join that
    /// would conflict changes nothing and returns the conflicts. The line
    /// moves in one step, so a crash leaves it at `expected` or at the joined
    /// revision, never in between. A line that a working copy has checked out
    /// is [`ErrorKind::Refused`] (moving it would leave that copy behind its
    /// own line). A repeat once `target` contains `revision` returns its
    /// current revision.
    fn integrate(
        &self,
        repo: &Path,
        target: &str,
        expected: &RevisionId,
        revision: &RevisionId,
        limit: Duration,
    ) -> impl Future<Output = Result<Integration, ProviderError>> + Send;

    /// The conflicts joining `theirs` into `ours` would have, found without
    /// touching any working copy. New. Read only.
    fn conflicts(
        &self,
        repo: &Path,
        ours: &RevisionId,
        theirs: &RevisionId,
        limit: Duration,
    ) -> impl Future<Output = Result<Vec<Conflict>, ProviderError>> + Send;

    /// Removes the working copy and its line, only when [`Provider::changes`]
    /// finds none; else [`ErrorKind::Refused`] and it is kept. Used today. A
    /// repeat once it is gone does nothing.
    fn release(
        &self,
        source: &Source,
        copy: &Path,
        branch: &str,
        base: &RevisionId,
        limit: Duration,
    ) -> impl Future<Output = Result<(), ProviderError>> + Send;

    /// What the kept working copy at `copy` holds, against the line `base`.
    /// Read only. Without it a provider is [`ErrorKind::Unsupported`].
    fn held(
        &self,
        repo: &Path,
        copy: &Path,
        branch: &str,
        base: Option<&str>,
        limit: Duration,
    ) -> impl Future<Output = Result<Held, ProviderError>> + Send {
        let _ = (repo, copy, branch, base, limit);
        async { Err(cannot_remove()) }
    }

    /// The first step of removing a kept copy: checks it and moves it to
    /// [`aside_of`] in one step. [`ErrorKind::Refused`] and untouched when it
    /// has uncommitted files, or, unless `keep_line`, commits that `base`
    /// does not have. A copy that is gone already is fine.
    fn set_aside(
        &self,
        repo: &Path,
        copy: &Path,
        branch: &str,
        base: Option<&str>,
        keep_line: bool,
        limit: Duration,
    ) -> impl Future<Output = Result<(), ProviderError>> + Send {
        let _ = (repo, copy, branch, base, keep_line, limit);
        async { Err(cannot_remove()) }
    }

    /// Deletes what [`Provider::set_aside`] moved, and the line `branch` when
    /// `base` holds all of it; returns whether the line was kept. Safe to
    /// repeat after a crash.
    fn finish_removal(
        &self,
        repo: &Path,
        copy: &Path,
        branch: &str,
        base: Option<&str>,
        limit: Duration,
    ) -> impl Future<Output = Result<bool, ProviderError>> + Send {
        let _ = (repo, copy, branch, base, limit);
        async { Err(cannot_remove()) }
    }
}

fn cannot_remove() -> ProviderError {
    ProviderError::new(
        ErrorKind::Unsupported,
        "this provider cannot remove a kept working copy",
    )
}

#[cfg(test)]
mod tests;
