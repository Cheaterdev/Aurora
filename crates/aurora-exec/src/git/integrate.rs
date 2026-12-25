//! Joining a revision into a branch without touching any working copy:
//! conflicts are found with `git merge-tree --write-tree` (only objects are
//! written), a merge commit is made with `git commit-tree`, and the branch is
//! moved with one `git update-ref <ref> <new> <old>`, which git applies
//! through a lock file and a rename: a crash leaves the branch at the old or
//! the new commit, never anywhere else.

use std::ffi::OsString;
use std::path::Path;

use super::{Git, lock_repo};
use crate::vcs::{Conflict, ConflictKind, ErrorKind, Integration, ProviderError, RevisionId};

/// Author and committer of a merge commit Aurora makes.
const NAME: &str = "Aurora";
const EMAIL: &str = "aurora@localhost";

fn failed(why: String) -> ProviderError {
    super::provider::error(why, ErrorKind::Failed)
}

/// What one `merge-tree` message names: its files and the kind of conflict,
/// or `None` for a message that is not a conflict ("Auto-merging").
fn conflict_kind(kind: &str) -> Option<ConflictKind> {
    if !kind.starts_with("CONFLICT") {
        return None;
    }
    Some(
        if kind.contains("(contents)") || kind.contains("(binary)") {
            ConflictKind::Content
        } else if kind.contains("(add/add)") {
            ConflictKind::BothAdded
        } else if kind.contains("(modify/delete)") {
            ConflictKind::DeletedAndChanged
        } else if kind.contains("rename") {
            ConflictKind::Rename
        } else {
            ConflictKind::Other
        },
    )
}

/// The output of `git merge-tree --write-tree --name-only -z` that exited 1:
/// the tree, the conflicted paths up to an empty field, then messages of
/// `<count>\0<path>\0...<type>\0<text>\0`. Every conflicted path ends up in
/// some conflict; one no message names is reported as [`ConflictKind::Other`].
pub(super) fn merge_tree_conflicts(raw: &[u8]) -> Result<Vec<Conflict>, ProviderError> {
    let text = |part: &[u8]| String::from_utf8_lossy(part).into_owned();
    let mut fields = raw.split(|byte| *byte == 0);
    let _tree = fields.next();
    let mut conflicted = Vec::new();
    for field in fields.by_ref() {
        if field.is_empty() {
            break;
        }
        conflicted.push(text(field));
    }
    let mut out: Vec<Conflict> = Vec::new();
    while let Some(count) = fields.next() {
        let Some(count) = std::str::from_utf8(count)
            .ok()
            .and_then(|n| n.parse::<usize>().ok())
        else {
            break;
        };
        let paths: Vec<String> = fields.by_ref().take(count).map(text).collect();
        let kind = fields.next().map(text).unwrap_or_default();
        let _message = fields.next();
        if let Some(kind) = conflict_kind(&kind)
            && !paths.is_empty()
        {
            out.push(Conflict::new(kind, paths)?);
        }
    }
    let named: Vec<&String> = out.iter().flat_map(|c| c.files.iter()).collect();
    let rest: Vec<String> = conflicted
        .iter()
        .filter(|path| !named.contains(path))
        .cloned()
        .collect();
    if !rest.is_empty() {
        out.push(Conflict::new(ConflictKind::Other, rest)?);
    }
    Ok(out)
}

/// What joining two revisions gives.
enum Merged {
    Tree(String),
    Conflicts(Vec<Conflict>),
}

impl Git {
    /// Whether `ancestor` is in the history of `of`.
    pub(super) async fn is_ancestor(
        &self,
        repo: &Path,
        ancestor: &str,
        of: &str,
    ) -> Result<bool, ProviderError> {
        let out = self
            .run(argv![
                "-C",
                repo,
                "merge-base",
                "--is-ancestor",
                ancestor,
                of
            ])
            .await
            .map_err(failed)?;
        // Exit 1 and nothing said is "no"; an error says why on stderr.
        if out.success {
            Ok(true)
        } else if out.stderr.trim().is_empty() {
            Ok(false)
        } else {
            Err(failed(format!(
                "git merge-base failed: {}",
                super::clip(&out.stderr)
            )))
        }
    }

    /// The tree joining `theirs` into `ours` gives, or its conflicts.
    async fn merge(&self, repo: &Path, ours: &str, theirs: &str) -> Result<Merged, ProviderError> {
        let out = self
            .run(argv![
                "-C",
                repo,
                "merge-tree",
                "--write-tree",
                "--name-only",
                "-z",
                ours,
                theirs
            ])
            .await
            .map_err(failed)?;
        if out.success {
            let tree = out
                .stdout
                .split(|byte| *byte == 0)
                .next()
                .map(|t| String::from_utf8_lossy(t).trim().to_string())
                .filter(|t| super::is_sha(t))
                .ok_or_else(|| failed("git merge-tree printed no tree".to_string()))?;
            return Ok(Merged::Tree(tree));
        }
        // Exit 1 with a tree first is "conflicts"; anything else is an error.
        let first = out.stdout.split(|byte| *byte == 0).next().unwrap_or(&[]);
        if !super::is_sha(&String::from_utf8_lossy(first)) {
            return Err(failed(format!(
                "git merge-tree failed: {}",
                super::clip(&out.stderr)
            )));
        }
        let conflicts = merge_tree_conflicts(&out.stdout)?;
        if conflicts.is_empty() {
            return Err(failed(
                "git merge-tree reported a conflict without naming a file".to_string(),
            ));
        }
        Ok(Merged::Conflicts(conflicts))
    }

    /// The branches (`refs/heads/...`) some working tree of `repo` has
    /// checked out, its main one included.
    async fn checked_out(&self, repo: &Path) -> Result<Vec<String>, ProviderError> {
        let out = self
            .ok(argv!["-C", repo, "worktree", "list", "--porcelain", "-z"])
            .await
            .map_err(failed)?;
        Ok(out
            .stdout
            .split(|byte| *byte == 0)
            .filter_map(|field| field.strip_prefix(b"branch "))
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect())
    }

    /// See [`crate::vcs::Provider::checked_out_line`].
    pub(super) async fn checked_out_branch(
        &self,
        repo: &Path,
        name: Option<&str>,
    ) -> Result<Option<String>, ProviderError> {
        let name = match name {
            Some(name) => name.to_string(),
            None => self.resolve_base(repo, None).await.map_err(failed)?.name,
        };
        let held = self.checked_out(repo).await?;
        Ok(held.contains(&format!("refs/heads/{name}")).then_some(name))
    }

    async fn revision(&self, repo: &Path, revision: &RevisionId) -> Result<(), ProviderError> {
        if self.has_commit(repo, revision).await.map_err(failed)? {
            Ok(())
        } else {
            Err(ProviderError::new(
                ErrorKind::NotFound,
                format!("the revision {revision} is not in the repository"),
            ))
        }
    }

    /// See [`crate::vcs::Provider::tip`].
    pub(super) async fn branch_tip(
        &self,
        repo: &Path,
        name: &str,
    ) -> Result<RevisionId, ProviderError> {
        self.check_branch_name(repo, name)
            .await
            .map_err(|why| super::provider::error(why, ErrorKind::Invalid))?;
        let found = self
            .commit_of(repo, &format!("refs/heads/{name}"))
            .await
            .map_err(failed)?;
        match found {
            Some(commit) => RevisionId::new(commit),
            None => Err(ProviderError::new(
                ErrorKind::NotFound,
                format!("the branch {name} does not exist in the repository"),
            )),
        }
    }

    /// See [`crate::vcs::Provider::conflicts`].
    pub(super) async fn conflicts_between(
        &self,
        repo: &Path,
        ours: &RevisionId,
        theirs: &RevisionId,
    ) -> Result<Vec<Conflict>, ProviderError> {
        self.revision(repo, ours).await?;
        self.revision(repo, theirs).await?;
        match self.merge(repo, ours.as_str(), theirs.as_str()).await? {
            Merged::Tree(_) => Ok(Vec::new()),
            Merged::Conflicts(conflicts) => Ok(conflicts),
        }
    }

    /// See [`crate::vcs::Provider::integrate`]. One at a time per repository.
    pub(super) async fn integrate_into(
        &self,
        repo: &Path,
        target: &str,
        expected: &RevisionId,
        revision: &RevisionId,
    ) -> Result<Integration, ProviderError> {
        let _turn = lock_repo(repo).await;
        let current = self.branch_tip(repo, target).await?;
        self.revision(repo, revision).await?;
        let refname = format!("refs/heads/{target}");
        // A repeat: the work is in the branch already.
        if self
            .is_ancestor(repo, revision.as_str(), current.as_str())
            .await?
        {
            return Ok(Integration::Integrated(current));
        }
        if self.checked_out(repo).await?.contains(&refname) {
            return Err(ProviderError::new(
                ErrorKind::Refused,
                format!(
                    "the branch {target} is checked out in the repository, so Aurora does not \
                     move it (that working tree would fall behind its own branch); check out \
                     another branch there, or integrate by hand"
                ),
            ));
        }
        if &current != expected {
            return Err(ProviderError::new(
                ErrorKind::Stale,
                format!("the branch {target} moved to {current} since {expected} was read"),
            ));
        }
        let joined = if self
            .is_ancestor(repo, current.as_str(), revision.as_str())
            .await?
        {
            revision.as_str().to_string()
        } else {
            let tree = match self
                .merge(repo, current.as_str(), revision.as_str())
                .await?
            {
                Merged::Tree(tree) => tree,
                Merged::Conflicts(conflicts) => return Ok(Integration::Conflicts(conflicts)),
            };
            let made = self
                .ok(argv![
                    "-c",
                    format!("user.name={NAME}"),
                    "-c",
                    format!("user.email={EMAIL}"),
                    "-C",
                    repo,
                    "commit-tree",
                    tree,
                    "-p",
                    current.as_str(),
                    "-p",
                    revision.as_str(),
                    "-m",
                    format!("Integrate {revision} into {target}")
                ])
                .await
                .map_err(failed)?
                .text();
            if !super::is_sha(&made) {
                return Err(failed("git commit-tree printed no commit".to_string()));
            }
            made
        };
        let moved = self
            .ok(argv![
                "-C",
                repo,
                "update-ref",
                "-m",
                "aurora: integrate",
                &refname,
                &joined,
                current.as_str()
            ])
            .await;
        if let Err(why) = moved {
            // Someone else may have moved it meanwhile; say which.
            let now = self.branch_tip(repo, target).await?;
            if self
                .is_ancestor(repo, revision.as_str(), now.as_str())
                .await?
            {
                return Ok(Integration::Integrated(now));
            }
            if now != current {
                return Err(ProviderError::new(
                    ErrorKind::Stale,
                    format!("the branch {target} moved to {now} while integrating"),
                ));
            }
            return Err(failed(why));
        }
        Ok(Integration::Integrated(RevisionId::new(joined)?))
    }
}

#[cfg(test)]
mod tests;
