//! [`Git`] as a [`Provider`]: the operations of the interface, made of the
//! git calls of this module. A call's `limit` bounds every git command it
//! runs (one deadline for the whole call); cleanup after a failed call gets
//! its own time, so a call that ran out still removes what it made.

use std::path::{Path, PathBuf};
use std::time::Duration;

use std::ffi::OsString;

use super::{COULD_NOT_START, GIT_MISSING, Git, TIMED_OUT, is_sha};
use crate::vcs::{
    ChangedFile, Changes, Conflict, Diff, ErrorKind, Held, Integration, LineCount, PrepareRequest,
    Prepared, Provider, ProviderError, RevisionId, Source,
};

/// The most untracked file content carried into a continued working copy.
const MAX_CARRIED_BYTES: u64 = 64 * 1024 * 1024;

/// The error kind of a message of this module: a missing git and a timeout
/// are told by their wording, anything else is `otherwise`.
pub(super) fn error(message: String, otherwise: ErrorKind) -> ProviderError {
    let kind = if message == GIT_MISSING || message.starts_with(COULD_NOT_START) {
        ErrorKind::Missing
    } else if message.contains(TIMED_OUT) {
        ErrorKind::Timeout
    } else {
        otherwise
    };
    ProviderError::new(kind, message)
}

fn checking(message: String) -> ProviderError {
    let kind = if message.contains("does not exist") {
        ErrorKind::NotFound
    } else {
        ErrorKind::Invalid
    };
    error(message, kind)
}

fn making(message: String) -> ProviderError {
    let kind = if message.contains("already exists") {
        ErrorKind::Refused
    } else if message.contains("does not exist") {
        ErrorKind::NotFound
    } else {
        ErrorKind::Failed
    };
    error(message, kind)
}

fn unsupported(what: &str) -> ProviderError {
    ProviderError::new(
        ErrorKind::Unsupported,
        format!("{what} is not supported by the git provider yet"),
    )
}

/// The repository the working copies of `source` belong to.
fn repository(source: &Source) -> &Path {
    match source {
        Source::Local { repo } => repo,
        Source::Remote { cache, .. } => cache,
    }
}

/// Patch text cut at `max_bytes`, on a character boundary.
fn cut(raw: &[u8], max_bytes: usize, capped: bool) -> (String, bool) {
    let text = String::from_utf8_lossy(raw);
    if text.len() <= max_bytes {
        return (text.into_owned(), capped);
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

/// The entries of `git diff --numstat -z`: `added\tremoved\tpath\0`, or for a
/// move `added\tremoved\t\0old\0new\0`; `-` for both counts of a binary file.
fn numstat_entries(raw: &[u8]) -> Vec<LineCount> {
    let count = |text: &[u8]| std::str::from_utf8(text).ok()?.parse::<u64>().ok();
    let mut out = Vec::new();
    let mut parts = raw.split(|byte| *byte == 0);
    while let Some(entry) = parts.next() {
        let mut fields = entry.splitn(3, |byte| *byte == b'\t');
        let (Some(added), Some(removed), Some(path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let path = if path.is_empty() {
            let _old = parts.next();
            parts.next().unwrap_or_default()
        } else {
            path
        };
        out.push(LineCount {
            path: String::from_utf8_lossy(path).into_owned(),
            added: count(added),
            removed: count(removed),
        });
    }
    out
}

impl Git {
    /// A repeat of `prepare`: the copy at `path` is the one asked for when it
    /// is on `branch`, at the base, with no changes. Read only.
    async fn already_prepared(
        &self,
        repo: &Path,
        request: &PrepareRequest,
    ) -> Result<Prepared, String> {
        let taken = || format!("{} already exists", request.path.display());
        let base = self.resolve_base(repo, request.base.as_deref()).await?;
        let on = self
            .run(argv![
                "-C",
                &request.path,
                "symbolic-ref",
                "--quiet",
                "--short",
                "HEAD"
            ])
            .await?;
        if !on.success || on.text() != request.branch {
            return Err(taken());
        }
        let branch = self
            .commit_of(repo, &format!("refs/heads/{}", request.branch))
            .await?;
        if branch.as_deref() != Some(base.commit.as_str()) {
            return Err(taken());
        }
        let found = self.changes_of(&request.path, &base.commit).await?;
        if found.has_changes() {
            return Err(taken());
        }
        let revision = RevisionId::new(base.commit).map_err(|err| err.message)?;
        Ok(Prepared {
            base_name: base.name,
            base: revision,
        })
    }

    /// [`Provider::prepare_continuing`]: the worktree `path` on the new
    /// `branch`, from the commit `from` has checked out, with the files `from`
    /// holds changed and not committed. `from` is only read. What this call made
    /// is removed again when anything fails.
    async fn create_continuing(
        &self,
        repo: &Path,
        path: &Path,
        branch: &str,
        from: &Path,
    ) -> Result<super::Base, String> {
        let _turn = super::lock_repo(repo).await;
        if !from.is_dir() {
            return Err("the earlier working copy does not exist".to_string());
        }
        let head = self
            .ok(argv!["-C", from, "rev-parse", "--verify", "HEAD^{commit}"])
            .await
            .map_err(|_| "the earlier working copy has no usable state".to_string())?
            .text();
        if !is_sha(&head) {
            return Err("the earlier working copy has no usable state".to_string());
        }
        let line = self
            .run(argv![
                "-C",
                from,
                "symbolic-ref",
                "--quiet",
                "--short",
                "HEAD"
            ])
            .await?;
        let name = if line.success && !line.text().is_empty() {
            line.text()
        } else {
            "HEAD".to_string()
        };
        let patch = self
            .ok(argv![
                "-C",
                from,
                "diff",
                "--binary",
                "--no-ext-diff",
                "HEAD"
            ])
            .await?;
        if patch.stdout.len() >= super::MAX_STDOUT {
            return Err(
                "the uncommitted changes of the earlier copy are too large to carry over"
                    .to_string(),
            );
        }
        let untracked = self
            .ok(argv![
                "-C",
                from,
                "ls-files",
                "--others",
                "--exclude-standard",
                "-z"
            ])
            .await?;
        if path.exists() {
            return Err(format!("{} already exists", path.display()));
        }
        if self
            .commit_of(repo, &format!("refs/heads/{branch}"))
            .await?
            .is_some()
        {
            return Err(format!("the branch {branch} already exists"));
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|err| format!("could not create {}: {err}", parent.display()))?;
        }
        let added = self
            .ok(argv![
                "-C", repo, "worktree", "add", "-b", branch, path, &head
            ])
            .await;
        if let Err(why) = added {
            self.discard_half_made(repo, path, branch).await;
            return Err(why);
        }
        let carried = self
            .carry(path, from, &patch.stdout, &untracked.stdout)
            .await;
        if let Err(why) = carried {
            self.discard_half_made(repo, path, branch).await;
            return Err(why);
        }
        Ok(super::Base { name, commit: head })
    }

    /// Applies `patch` in `to` and copies the untracked files `list` names
    /// (`-z`) from `from`.
    async fn carry(&self, to: &Path, from: &Path, patch: &[u8], list: &[u8]) -> Result<(), String> {
        if !patch.is_empty() {
            let file = to.with_extension("carry.patch");
            let written = crate::fsio::write_atomic(&file, patch)
                .map_err(|err| format!("could not write the changes to carry over: {err}"));
            let applied = match written {
                Ok(()) => {
                    self.ok(argv![
                        "-C",
                        to,
                        "apply",
                        "--binary",
                        "--whitespace=nowarn",
                        &file
                    ])
                    .await
                }
                Err(why) => Err(why),
            };
            let _ = std::fs::remove_file(&file);
            applied.map_err(|_| {
                "the uncommitted changes of the earlier copy do not apply".to_string()
            })?;
        }
        let mut copied: u64 = 0;
        for entry in list.split(|byte| *byte == 0).filter(|e| !e.is_empty()) {
            let rel = std::str::from_utf8(entry)
                .map_err(|_| "an untracked file has a name that is not text".to_string())?;
            let rel = Path::new(rel);
            if !rel
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
            {
                return Err("an untracked file is outside the working copy".to_string());
            }
            let source = from.join(rel);
            let meta = std::fs::symlink_metadata(&source)
                .map_err(|err| format!("could not read an untracked file: {err}"))?;
            // A link or a nested repository is not carried: it could lead out
            // of the copy.
            if !meta.is_file() {
                continue;
            }
            copied += meta.len();
            if copied > MAX_CARRIED_BYTES {
                return Err(
                    "the untracked files of the earlier copy are too large to carry over"
                        .to_string(),
                );
            }
            let target = to.join(rel);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|err| format!("could not carry an untracked file over: {err}"))?;
            }
            std::fs::copy(&source, &target)
                .map_err(|err| format!("could not carry an untracked file over: {err}"))?;
        }
        Ok(())
    }

    async fn fetch_source(&self, source: &Source) -> Result<(), String> {
        match source {
            Source::Local { .. } => Ok(()),
            Source::Remote { url, cache } => self.sync_clone(url, cache).await,
        }
    }

    pub(super) async fn has_commit(
        &self,
        repo: &Path,
        revision: &RevisionId,
    ) -> Result<bool, String> {
        Ok(self
            .commit_of(repo, revision.as_str())
            .await?
            .is_some_and(|found| found == revision.as_str()))
    }
}

impl Provider for Git {
    async fn check_repository(
        &self,
        repo: &str,
        limit: Duration,
    ) -> Result<PathBuf, ProviderError> {
        self.bounded(limit)
            .repository_top(repo)
            .await
            .map(PathBuf::from)
            .map_err(checking)
    }

    async fn check_base(
        &self,
        repo: &Path,
        name: &str,
        limit: Duration,
    ) -> Result<(), ProviderError> {
        self.bounded(limit)
            .check_branch(repo, name)
            .await
            .map_err(checking)
    }

    async fn prepare(
        &self,
        request: &PrepareRequest,
        limit: Duration,
    ) -> Result<Prepared, ProviderError> {
        let git = self.bounded(limit);
        git.fetch_source(&request.source)
            .await
            .map_err(|why| error(why, ErrorKind::Unavailable))?;
        let repo = repository(&request.source);
        if request.path.exists() {
            return git.already_prepared(repo, request).await.map_err(making);
        }
        let base = git
            .create_worktree(
                repo,
                &request.path,
                &request.branch,
                request.base.as_deref(),
            )
            .await
            .map_err(making)?;
        let revision = RevisionId::new(base.commit)?;
        Ok(Prepared {
            base_name: base.name,
            base: revision,
        })
    }

    async fn prepare_continuing(
        &self,
        request: &PrepareRequest,
        from: &Path,
        limit: Duration,
    ) -> Result<Prepared, ProviderError> {
        let git = self.bounded(limit);
        git.fetch_source(&request.source)
            .await
            .map_err(|why| error(why, ErrorKind::Unavailable))?;
        let base = git
            .create_continuing(
                repository(&request.source),
                &request.path,
                &request.branch,
                from,
            )
            .await
            .map_err(making)?;
        Ok(Prepared {
            base_name: base.name,
            base: RevisionId::new(base.commit)?,
        })
    }

    async fn prepare_at(
        &self,
        request: &PrepareRequest,
        revision: &RevisionId,
        limit: Duration,
    ) -> Result<Prepared, ProviderError> {
        let git = self.bounded(limit);
        git.fetch_source(&request.source)
            .await
            .map_err(|why| error(why, ErrorKind::Unavailable))?;
        let base = git
            .create_worktree_at(
                repository(&request.source),
                &request.path,
                &request.branch,
                super::Base {
                    name: request.base.clone().unwrap_or_default(),
                    commit: revision.as_str().to_string(),
                },
            )
            .await
            .map_err(making)?;
        Ok(Prepared {
            base_name: base.name,
            base: RevisionId::new(base.commit)?,
        })
    }

    async fn contains(
        &self,
        repo: &Path,
        revision: &RevisionId,
        earlier: &RevisionId,
        limit: Duration,
    ) -> Result<bool, ProviderError> {
        let git = self.bounded(limit);
        if !git
            .has_commit(repo, earlier)
            .await
            .map_err(|why| error(why, ErrorKind::Failed))?
        {
            return Ok(false);
        }
        git.is_ancestor(repo, earlier.as_str(), revision.as_str())
            .await
    }

    async fn checkout(
        &self,
        repo: &Path,
        path: &Path,
        revision: &RevisionId,
        limit: Duration,
    ) -> Result<(), ProviderError> {
        let git = self.bounded(limit);
        if !git
            .has_commit(repo, revision)
            .await
            .map_err(|why| error(why, ErrorKind::Failed))?
        {
            return Err(ProviderError::new(
                ErrorKind::NotFound,
                format!("the revision {revision} is not in the repository"),
            ));
        }
        git.create_checkout(repo, path, revision.as_str())
            .await
            .map_err(making)
    }

    async fn discard(
        &self,
        repo: &Path,
        path: &Path,
        limit: Duration,
    ) -> Result<(), ProviderError> {
        self.bounded(limit)
            .remove_checkout(repo, path)
            .await
            .map_err(|why| error(why, ErrorKind::Failed))
    }

    async fn changes(
        &self,
        copy: &Path,
        base: &RevisionId,
        limit: Duration,
    ) -> Result<Changes, ProviderError> {
        self.bounded(limit)
            .changes_of(copy, base.as_str())
            .await
            .map_err(|why| error(why, ErrorKind::Failed))
    }

    async fn diff(
        &self,
        copy: &Path,
        from: &RevisionId,
        to: &RevisionId,
        max_bytes: usize,
        limit: Duration,
    ) -> Result<Diff, ProviderError> {
        let git = self.bounded(limit);
        let failed = |why: String| error(why, ErrorKind::Failed);
        for revision in [from, to] {
            if !git.has_commit(copy, revision).await.map_err(failed)? {
                return Err(ProviderError::new(
                    ErrorKind::NotFound,
                    format!("the revision {revision} is not in the repository"),
                ));
            }
        }
        // The three calls share their options, so they list the files in the
        // same order and agree on what was moved.
        let names = git
            .ok(argv![
                "-C",
                copy,
                "diff",
                "--name-status",
                "--find-renames",
                "-z",
                from.as_str(),
                to.as_str()
            ])
            .await
            .map_err(failed)?;
        let files: Vec<ChangedFile> = super::name_status_entries(&names.stdout).map_err(failed)?;
        let numbers = git
            .ok(argv![
                "-C",
                copy,
                "diff",
                "--numstat",
                "--find-renames",
                "--no-textconv",
                "-z",
                from.as_str(),
                to.as_str()
            ])
            .await
            .map_err(failed)?;
        let counts = numstat_entries(&numbers.stdout);
        let patch = git
            .ok(argv![
                "-C",
                copy,
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--no-textconv",
                "--find-renames",
                from.as_str(),
                to.as_str()
            ])
            .await
            .map_err(failed)?;
        let capped = patch.stdout.len() >= super::MAX_STDOUT;
        let (patch, truncated) = cut(&patch.stdout, max_bytes, capped);
        Ok(Diff {
            files,
            counts,
            patch,
            truncated,
        })
    }

    async fn fetch(
        &self,
        source: &Source,
        revision: Option<&RevisionId>,
        limit: Duration,
    ) -> Result<(), ProviderError> {
        let git = self.bounded(limit);
        git.fetch_source(source)
            .await
            .map_err(|why| error(why, ErrorKind::Unavailable))?;
        let Some(revision) = revision else {
            return Ok(());
        };
        let repo = repository(source);
        let failed = |why: String| error(why, ErrorKind::Failed);
        if git.has_commit(repo, revision).await.map_err(failed)? {
            return Ok(());
        }
        // A revision no branch points at; servers that allow it hand it out.
        if matches!(source, Source::Remote { .. }) && is_sha(revision.as_str()) {
            let _ = git
                .run(argv![
                    "-C",
                    repo,
                    "fetch",
                    "--quiet",
                    "origin",
                    revision.as_str()
                ])
                .await
                .map_err(failed)?;
            if git.has_commit(repo, revision).await.map_err(failed)? {
                return Ok(());
            }
        }
        Err(ProviderError::new(
            ErrorKind::NotFound,
            format!("the revision {revision} is not in the repository"),
        ))
    }

    async fn publish(
        &self,
        _: &Path,
        _: &str,
        _: &RevisionId,
        _: Duration,
    ) -> Result<RevisionId, ProviderError> {
        Err(unsupported("publishing"))
    }

    async fn update(
        &self,
        _: &Path,
        _: &RevisionId,
        _: Duration,
    ) -> Result<Integration, ProviderError> {
        Err(unsupported("updating a working copy"))
    }

    async fn tip(
        &self,
        repo: &Path,
        name: &str,
        limit: Duration,
    ) -> Result<RevisionId, ProviderError> {
        self.bounded(limit).branch_tip(repo, name).await
    }

    async fn checked_out_line(
        &self,
        repo: &Path,
        name: Option<&str>,
        limit: Duration,
    ) -> Result<Option<String>, ProviderError> {
        self.bounded(limit).checked_out_branch(repo, name).await
    }

    async fn integrate(
        &self,
        repo: &Path,
        target: &str,
        expected: &RevisionId,
        revision: &RevisionId,
        limit: Duration,
    ) -> Result<Integration, ProviderError> {
        self.bounded(limit)
            .integrate_into(repo, target, expected, revision)
            .await
    }

    async fn conflicts(
        &self,
        repo: &Path,
        ours: &RevisionId,
        theirs: &RevisionId,
        limit: Duration,
    ) -> Result<Vec<Conflict>, ProviderError> {
        self.bounded(limit)
            .conflicts_between(repo, ours, theirs)
            .await
    }

    async fn release(
        &self,
        source: &Source,
        copy: &Path,
        branch: &str,
        base: &RevisionId,
        limit: Duration,
    ) -> Result<(), ProviderError> {
        self.bounded(limit)
            .remove_worktree(repository(source), copy, branch, Some(base.as_str()))
            .await
            .map_err(|why| {
                let kind = if why.contains("kept") || why.contains("left alone") {
                    ErrorKind::Refused
                } else {
                    ErrorKind::Failed
                };
                error(why, kind)
            })
    }

    async fn held(
        &self,
        repo: &Path,
        copy: &Path,
        branch: &str,
        base: Option<&str>,
        limit: Duration,
    ) -> Result<Held, ProviderError> {
        self.bounded(limit)
            .copy_held(repo, copy, branch, base)
            .await
    }

    async fn set_aside(
        &self,
        repo: &Path,
        copy: &Path,
        branch: &str,
        base: Option<&str>,
        keep_line: bool,
        limit: Duration,
    ) -> Result<(), ProviderError> {
        self.bounded(limit)
            .set_copy_aside(repo, copy, branch, base, keep_line)
            .await
    }

    async fn finish_removal(
        &self,
        repo: &Path,
        copy: &Path,
        branch: &str,
        base: Option<&str>,
        limit: Duration,
    ) -> Result<bool, ProviderError> {
        self.bounded(limit)
            .finish_copy_removal(repo, copy, branch, base)
            .await
    }
}

#[cfg(test)]
mod tests;
