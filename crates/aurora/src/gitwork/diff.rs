//! A task's change, read: the files a revision changed and the diff between
//! two revisions of the change (or a revision against its run's base), made
//! through the provider in the project's repository. Read only.
//!
//! * Revisions never change, so a computed pair is kept (the newest
//!   [`CACHED`] pairs) and a repeat costs nothing.
//! * The patch is cut at [`MAX_PATCH_BYTES`]; one file's part over
//!   [`MAX_FILE_BYTES`] and a binary file carry a note instead of content.
//! * The text is returned as it is in the repository; whoever shows it
//!   escapes it.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use aurora_exec::vcs::{ErrorKind, FileStatus, LineCount};
use aurora_store::changes::{Change, Revision};
use aurora_store::{Store, StoreError};
use serde::Serialize;

use super::{Git, Provider, RevisionId, TIMEOUT};

/// What `from` may say instead of a revision: the base of `to`'s run.
pub const BASE: &str = "base";
/// The most patch text asked of the provider for one pair.
pub const MAX_PATCH_BYTES: usize = 2 * 1024 * 1024;
/// The most patch text shown for one file.
pub const MAX_FILE_BYTES: usize = 256 * 1024;
/// Pairs kept.
pub const CACHED: usize = 64;

/// Why a file's content is not shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Note {
    /// The provider holds it as binary.
    Binary,
    /// Its part of the patch is over [`MAX_FILE_BYTES`].
    TooLarge,
    /// The patch was cut at [`MAX_PATCH_BYTES`] before or inside it.
    Cut,
}

impl Note {
    pub fn text(self) -> &'static str {
        match self {
            Note::Binary => "Binary file, not shown.",
            Note::TooLarge => "Too large to show here.",
            Note::Cut => "Not shown in full: the diff is over the size limit.",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileDiff {
    pub path: String,
    /// The old path of a moved or copied file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// `added`, `modified`, `deleted`, `renamed`, `copied` or `type_changed`.
    pub status: &'static str,
    /// Lines added and removed; `null` for a binary file.
    pub added: Option<u64>,
    pub removed: Option<u64>,
    pub binary: bool,
    pub note: Option<Note>,
    /// This file's hunks (from the first `@@`), when shown.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub patch: Option<String>,
}

/// The difference between two revisions of a change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ChangeDiff {
    /// The revision diffed from, and what was asked for (`base` or the id).
    pub from: String,
    pub from_label: String,
    pub to: String,
    pub files: Vec<FileDiff>,
    pub added: u64,
    pub removed: u64,
    /// Some file's content was cut or left out for the size limit.
    pub truncated: bool,
}

impl ChangeDiff {
    /// The same without any patch text: a file summary.
    pub fn summary(&self) -> ChangeDiff {
        let mut out = self.clone();
        for file in &mut out.files {
            file.patch = None;
        }
        out
    }
}

#[derive(Debug)]
pub enum DiffError {
    Store(StoreError),
    /// The task has no change.
    NoChange,
    /// Not a revision of this change (nor `base`).
    UnknownRevision(String),
    /// The run of the revision recorded no base.
    NoBase,
    /// The project has no repository on this server.
    NoRepository,
    /// The provider does not have a revision here (a worker made it, or it
    /// was removed).
    Unavailable(String),
    Failed(String),
}

impl DiffError {
    pub fn message(&self) -> String {
        match self {
            DiffError::Store(err) => err.to_string(),
            DiffError::NoChange => "the task has no change".to_string(),
            DiffError::UnknownRevision(id) => format!("{id} is not a revision of this change"),
            DiffError::NoBase => "the run of this revision recorded no base".to_string(),
            DiffError::NoRepository => {
                "the project has no repository on this server, so its diff cannot be shown"
                    .to_string()
            }
            DiffError::Unavailable(why) | DiffError::Failed(why) => why.clone(),
        }
    }
}

impl From<StoreError> for DiffError {
    fn from(err: StoreError) -> Self {
        DiffError::Store(err)
    }
}

/// A task's change and the project's repository on this server.
pub struct Loaded {
    pub change: Option<Change>,
    pub repo: Option<String>,
}

pub async fn load(store: &Store, key: &str, number: i64) -> Result<Loaded, StoreError> {
    let key = key.to_string();
    store
        .read(move |c| {
            let change = aurora_store::changes::for_issue(c, &key, number)?;
            let repo = aurora_store::projects::get_project(c, &key)?.repo_path;
            Ok(Loaded { change, repo })
        })
        .await
}

/// The pair asked for: `to` a revision of the change (the newest when not
/// given), `from` another one or `base` (the default), the base of `to`'s run.
/// Returns (from revision, its label, `to`).
pub fn pick<'a>(
    change: &'a Change,
    from: Option<&str>,
    to: Option<&str>,
) -> Result<(String, String, &'a Revision), DiffError> {
    let find = |id: &str| {
        change
            .revisions
            .iter()
            .find(|r| r.revision == id)
            .ok_or_else(|| DiffError::UnknownRevision(id.to_string()))
    };
    let to = match to.filter(|t| !t.is_empty()) {
        Some(id) => find(id)?,
        None => change.revisions.last().ok_or(DiffError::NoChange)?,
    };
    match from.filter(|f| !f.is_empty() && *f != BASE) {
        Some(id) => Ok((find(id)?.revision.clone(), id.to_string(), to)),
        None => {
            let base = to.base.clone().ok_or(DiffError::NoBase)?;
            Ok((base, BASE.to_string(), to))
        }
    }
}

impl Loaded {
    /// The diff of the pair asked for (see [`pick`]).
    pub async fn between(
        &self,
        from: Option<&str>,
        to: Option<&str>,
    ) -> Result<ChangeDiff, DiffError> {
        let change = self.change.as_ref().ok_or(DiffError::NoChange)?;
        let (from, label, to) = pick(change, from, to)?;
        let repo = self.repo.as_deref().ok_or(DiffError::NoRepository)?;
        diff(repo, &from, &label, to).await
    }

    /// The files `revision` (the newest when not given) changed against its
    /// run's base, without patch text.
    pub async fn files(&self, revision: Option<&str>) -> Result<ChangeDiff, DiffError> {
        Ok(self.between(None, revision).await?.summary())
    }
}

/// The diff of the pair in `repo`, from the cache when it was made before.
pub async fn diff(
    repo: &str,
    from: &str,
    label: &str,
    to: &Revision,
) -> Result<ChangeDiff, DiffError> {
    let key = (repo.to_string(), from.to_string(), to.revision.clone());
    let made = match cached(&key) {
        Some(made) => made,
        None => {
            let made = Arc::new(compute(repo, from, to).await?);
            keep(key, made.clone());
            made
        }
    };
    let mut out = (*made).clone();
    out.from_label = label.to_string();
    Ok(out)
}

type Key = (String, String, String);

struct Cache {
    order: VecDeque<Key>,
    made: HashMap<Key, Arc<ChangeDiff>>,
}

fn cache() -> &'static Mutex<Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(Cache {
            order: VecDeque::new(),
            made: HashMap::new(),
        })
    })
}

fn cached(key: &Key) -> Option<Arc<ChangeDiff>> {
    let cache = cache().lock().unwrap_or_else(|p| p.into_inner());
    cache.made.get(key).cloned()
}

fn keep(key: Key, made: Arc<ChangeDiff>) {
    let mut cache = cache().lock().unwrap_or_else(|p| p.into_inner());
    if cache.made.insert(key.clone(), made).is_none() {
        cache.order.push_back(key);
    }
    while cache.order.len() > CACHED {
        if let Some(old) = cache.order.pop_front() {
            cache.made.remove(&old);
        }
    }
}

async fn compute(repo: &str, from: &str, to: &Revision) -> Result<ChangeDiff, DiffError> {
    let revision = |id: &str| RevisionId::new(id).map_err(|err| DiffError::Failed(err.message));
    let (from_id, to_id) = (revision(from)?, revision(&to.revision)?);
    let found = Git::system()
        .diff(
            std::path::Path::new(repo),
            &from_id,
            &to_id,
            MAX_PATCH_BYTES,
            TIMEOUT,
        )
        .await
        .map_err(|err| match err.kind {
            ErrorKind::NotFound if to.remote => DiffError::Unavailable(format!(
                "{} (a worker made it; its revisions are on that worker)",
                err.message
            )),
            ErrorKind::NotFound => DiffError::Unavailable(err.message),
            _ => DiffError::Failed(err.message),
        })?;
    let counts: HashMap<&str, &LineCount> =
        found.counts.iter().map(|c| (c.path.as_str(), c)).collect();
    let parts = sections(&found.patch);
    let last = parts.len().saturating_sub(1);
    let mut files = Vec::with_capacity(found.files.len());
    let mut truncated = false;
    for (at, file) in found.files.iter().enumerate() {
        let count = counts.get(file.path.as_str());
        let part = parts.get(at).copied();
        let binary = count.is_some_and(|c| c.binary())
            || part
                .is_some_and(|p| p.contains("\nBinary files ") || p.contains("GIT binary patch"));
        let cut_here = found.truncated && (part.is_none() || at == last);
        let (note, patch) = if binary {
            (Some(Note::Binary), None)
        } else if cut_here {
            (Some(Note::Cut), None)
        } else {
            match part.map(hunks) {
                Some(body) if body.len() > MAX_FILE_BYTES => (Some(Note::TooLarge), None),
                Some(body) if !body.is_empty() => (None, Some(body.to_string())),
                _ => (None, None),
            }
        };
        truncated |= matches!(note, Some(Note::TooLarge | Note::Cut));
        let (status, from) = status(&file.status);
        files.push(FileDiff {
            path: file.path.clone(),
            from,
            status,
            added: count.and_then(|c| c.added),
            removed: count.and_then(|c| c.removed),
            binary,
            note,
            patch,
        });
    }
    Ok(ChangeDiff {
        from: from.to_string(),
        from_label: String::new(),
        to: to.revision.clone(),
        added: files.iter().filter_map(|f| f.added).sum(),
        removed: files.iter().filter_map(|f| f.removed).sum(),
        files,
        truncated,
    })
}

fn status(status: &FileStatus) -> (&'static str, Option<String>) {
    match status {
        FileStatus::Added => ("added", None),
        FileStatus::Modified => ("modified", None),
        FileStatus::Deleted => ("deleted", None),
        FileStatus::Renamed { from } => ("renamed", Some(from.clone())),
        FileStatus::Copied { from } => ("copied", Some(from.clone())),
        FileStatus::TypeChanged => ("type_changed", None),
        FileStatus::Untracked => ("added", None),
    }
}

/// The patch split at each file's `diff --git` line, in the patch's order.
fn sections(patch: &str) -> Vec<&str> {
    const HEAD: &str = "diff --git ";
    let mut starts: Vec<usize> = Vec::new();
    if patch.starts_with(HEAD) {
        starts.push(0);
    }
    starts.extend(
        patch
            .match_indices(&format!("\n{HEAD}"))
            .map(|(at, _)| at + 1),
    );
    starts
        .iter()
        .enumerate()
        .map(|(n, &start)| {
            let end = starts.get(n + 1).copied().unwrap_or(patch.len());
            &patch[start..end]
        })
        .collect()
}

/// A file's part of the patch from its first hunk; empty when it has none
/// (a move without changes, an empty file).
fn hunks(part: &str) -> &str {
    if part.starts_with("@@") {
        return part;
    }
    part.find("\n@@").map_or("", |at| &part[at + 1..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_patch_splits_per_file_and_keeps_only_the_hunks() {
        let patch = "diff --git a/a.txt b/a.txt\nindex 1..2 100644\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-x\n+y\ndiff --git a/b b/b\nnew file mode 100644\nBinary files /dev/null and b/b differ\n";
        let parts = sections(patch);
        assert_eq!(parts.len(), 2);
        assert_eq!(hunks(parts[0]), "@@ -1 +1 @@\n-x\n+y\n");
        assert!(parts[1].contains("\nBinary files "));
        assert_eq!(hunks(parts[1]), "");
        assert!(sections("").is_empty());
    }

    #[test]
    fn the_cache_keeps_the_newest_pairs_only() {
        let made = Arc::new(ChangeDiff {
            from: "a".into(),
            from_label: String::new(),
            to: "b".into(),
            files: Vec::new(),
            added: 0,
            removed: 0,
            truncated: false,
        });
        let key = |n: usize| ("cache-test".to_string(), n.to_string(), "z".to_string());
        for n in 0..=CACHED {
            keep(key(n), made.clone());
        }
        assert!(cached(&key(0)).is_none(), "the oldest went");
        assert!(cached(&key(CACHED)).is_some());
    }
}
