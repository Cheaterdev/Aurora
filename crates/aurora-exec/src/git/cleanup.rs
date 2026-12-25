//! Removing a kept working copy whose work is somewhere else too.
//!
//! Removal is in two steps so that a crash never leaves a half-deleted copy
//! that looks like it has changes. [`Git::set_copy_aside`] checks the copy and
//! renames its folder (one atomic step). [`Git::finish_copy_removal`] then
//! deletes what was set aside; it can be repeated until it succeeds, because
//! only a checked copy is ever renamed.

use std::ffi::OsString;
use std::path::Path;
use std::time::Duration;

use super::{
    Git, REMOVE_ATTEMPTS, canonical, delete_folder, from_git_output, is_run_worktree, lock_repo,
    parse_count, status_entries,
};
use crate::vcs::{ErrorKind, Held, ProviderError, aside_of};

fn failed(why: String) -> ProviderError {
    super::provider::error(why, ErrorKind::Failed)
}

fn refused(why: impl Into<String>) -> ProviderError {
    ProviderError::new(ErrorKind::Refused, why.into())
}

/// Why the index of a copy makes `git status` unreliable or deleting unsafe,
/// from `ls-files -v -s -z`.
fn index_blocker(raw: &[u8]) -> Option<&'static str> {
    for entry in raw.split(|byte| *byte == 0).filter(|e| !e.is_empty()) {
        if entry.get(2..8) == Some(b"160000".as_slice()) {
            return Some("it holds a submodule");
        }
        // Anything but `H`: assumed unchanged, skipped or unmerged, which
        // `git status` may not show.
        if entry.first() != Some(&b'H') {
            return Some("git is told not to look at some of its files");
        }
    }
    None
}

impl Git {
    /// Whether the worktree at `path` of `repo` is locked by a person.
    async fn is_locked(&self, repo: &Path, path: &Path) -> Result<bool, ProviderError> {
        let out = self
            .ok(argv!["-C", repo, "worktree", "list", "--porcelain", "-z"])
            .await
            .map_err(failed)?;
        let wanted = canonical(path).ok();
        let mut ours = false;
        for field in out.stdout.split(|byte| *byte == 0) {
            if let Some(found) = field.strip_prefix(b"worktree ") {
                let found = from_git_output(&String::from_utf8_lossy(found));
                ours = canonical(&found).ok() == wanted;
            } else if ours && (field == b"locked" || field.starts_with(b"locked ")) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// See [`crate::vcs::Provider::held`]. Read only.
    pub(super) async fn copy_held(
        &self,
        repo: &Path,
        path: &Path,
        branch: &str,
        line: Option<&str>,
    ) -> Result<Held, ProviderError> {
        let line = match line {
            Some(name) => self.branch_commit(repo, name).await.map_err(failed)?,
            None => None,
        };
        let tip = self
            .commit_of(repo, &format!("refs/heads/{branch}"))
            .await
            .map_err(failed)?;
        let mut held = Held {
            present: path.exists(),
            ..Held::default()
        };
        let mut heads: Vec<String> = tip.clone().into_iter().collect();
        if held.present {
            // Without its own `.git`, git would answer for a repository above.
            let top = self
                .run(argv!["-C", path, "rev-parse", "--show-toplevel"])
                .await
                .map_err(failed)?;
            let own = top.success
                && canonical(&from_git_output(&top.text())).ok() == canonical(path).ok();
            if !own {
                held.blocker = Some("it is not a git working copy any more".to_string());
                return Ok(held);
            }
            let status = self
                .ok(argv![
                    "-C",
                    path,
                    "status",
                    "--porcelain=v1",
                    "-z",
                    "--untracked-files=all",
                    "--ignore-submodules=none"
                ])
                .await
                .map_err(failed)?;
            if status.stdout.len() >= super::MAX_STDOUT {
                held.blocker = Some("it has too many changed files to list".to_string());
                return Ok(held);
            }
            held.uncommitted = status_entries(&status.stdout)
                .map_err(failed)?
                .iter()
                .map(|file| file.path.clone())
                .collect();
            let index = self
                .ok(argv!["-C", path, "ls-files", "-v", "-s", "-z"])
                .await
                .map_err(failed)?;
            held.blocker = if index.stdout.len() >= super::MAX_STDOUT {
                Some("it has too many files to check".to_string())
            } else {
                index_blocker(&index.stdout).map(str::to_string)
            };
            if self.is_locked(repo, path).await? {
                held.blocker = Some("it is locked (git worktree lock)".to_string());
            }
            let head = self
                .ok(argv!["-C", path, "rev-parse", "HEAD"])
                .await
                .map_err(failed)?
                .text();
            let mut on_a_line = false;
            for other in [tip.as_deref(), line.as_deref()].into_iter().flatten() {
                on_a_line = on_a_line || self.is_ancestor(repo, &head, other).await?;
            }
            if !on_a_line {
                held.blocker = Some("its checked-out commit is on no branch".to_string());
            }
            heads.push(head);
        }
        if let Some(line) = line {
            held.unmerged = if heads.is_empty() {
                Some(0)
            } else {
                let mut args = argv!["-C", repo, "rev-list", "--count"];
                args.extend(heads.iter().map(Into::into));
                args.push(format!("^{line}").into());
                let counted = self.ok(args).await.map_err(failed)?;
                parse_count(&counted.text()).and_then(|n| u64::try_from(n).ok())
            };
        }
        Ok(held)
    }

    /// See [`crate::vcs::Provider::set_aside`]. A copy that is gone already
    /// is left to [`Git::finish_copy_removal`].
    pub(super) async fn set_copy_aside(
        &self,
        repo: &Path,
        path: &Path,
        branch: &str,
        line: Option<&str>,
        keep_line: bool,
    ) -> Result<(), ProviderError> {
        if !is_run_worktree(path) {
            return Err(refused("this is not a run's folder; left alone"));
        }
        let _turn = lock_repo(repo).await;
        if !path.exists() {
            return Ok(());
        }
        let held = self.copy_held(repo, path, branch, line).await?;
        if let Some(why) = &held.blocker {
            return Err(refused(format!("the working copy is kept: {why}")));
        }
        if !held.uncommitted.is_empty() {
            return Err(refused(
                "the working copy has uncommitted files, so it is kept",
            ));
        }
        if !keep_line && held.unmerged != Some(0) {
            return Err(refused(
                "the working copy has commits the base branch does not, so it is kept",
            ));
        }
        let aside = aside_of(path);
        if aside.exists() {
            return Err(failed(format!("{} is in the way", aside.display())));
        }
        let mut attempt = 1;
        while let Err(err) = std::fs::rename(path, &aside) {
            if attempt >= REMOVE_ATTEMPTS {
                return Err(failed(format!(
                    "the working copy is in use and could not be moved: {err}"
                )));
            }
            attempt += 1;
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        Ok(())
    }

    /// See [`crate::vcs::Provider::finish_removal`].
    pub(super) async fn finish_copy_removal(
        &self,
        repo: &Path,
        path: &Path,
        branch: &str,
        line: Option<&str>,
    ) -> Result<bool, ProviderError> {
        if !is_run_worktree(path) {
            return Err(refused("this is not a run's folder; left alone"));
        }
        let _turn = lock_repo(repo).await;
        if path.exists() {
            return Err(refused("the working copy is still there"));
        }
        // Drops git's record of this copy only; `worktree prune` would drop
        // those of every missing folder of the repository.
        let _ = self
            .run(argv!["-C", repo, "worktree", "remove", path])
            .await
            .map_err(failed)?;
        let refname = format!("refs/heads/{branch}");
        let mut kept = false;
        if let Some(tip) = self.commit_of(repo, &refname).await.map_err(failed)? {
            let line = match line {
                Some(name) => self.branch_commit(repo, name).await.map_err(failed)?,
                None => None,
            };
            let merged = match &line {
                Some(line) => self.is_ancestor(repo, &tip, line).await?,
                None => false,
            };
            if merged {
                // Only if it has not moved since it was looked at.
                self.ok(argv!["-C", repo, "update-ref", "-d", refname, tip])
                    .await
                    .map_err(failed)?;
            } else {
                kept = true;
            }
        }
        // Last: while the folder is there, the removal is still to finish.
        let aside = aside_of(path);
        delete_folder(&aside)
            .await
            .map_err(|err| failed(format!("could not delete {}: {err}", aside.display())))?;
        Ok(kept)
    }
}

#[cfg(test)]
mod tests;
