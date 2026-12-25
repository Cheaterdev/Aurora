//! A run's working copy on this machine: the worker's own clone of the
//! project, the run's worktree made from it, and what the run left there.
//!
//! Layout under the worker's working folder:
//!
//! * `repos/<KEY>`: a clone of the project's clone address, fetched before
//!   every run ([`Provider::fetch`]);
//! * `worktrees/<run id>`: the run's worktree on its own branch
//!   (`aurora/<KEY>-<n>-run<id>`, named by the server), made with the same
//!   [`Provider::prepare`] the server's own runs use.
//!
//! The rules are the server's: a worktree is removed at the end only when it
//! has no changes; anything else is kept for a person. Nothing is ever
//! pushed. Git authenticates with the credentials of the account the worker
//! runs as; the run spec never carries one.
//!
//! The JSON this module builds is what the worker routes take: the
//! `worktree` of `started` ([`started_report`]) and of `finish`
//! ([`end_report`], [`failed_report`]). Messages name "the clone" and "the
//! working copy" instead of folders of this machine: a run's error is
//! visible to the agents of its project.

use std::path::{Path, PathBuf};

use aurora_exec::git::{Base, Git, scrub};
use aurora_exec::vcs::{Changes, PrepareRequest, Provider, ProviderError, RevisionId, Source};
use serde_json::{Value, json};

/// What a run's spec says about its working copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CopySpec {
    pub run_id: i64,
    /// The project key: the clone's folder name.
    pub project: String,
    pub clone_url: String,
    /// The run's new branch.
    pub branch: String,
    /// The branch to start from; `None`: the repository's default.
    pub base_branch: Option<String>,
    /// Earlier work to start from instead.
    pub start: Option<Start>,
}

/// The revision a run continues from, with what its changes are measured from
/// and where it was made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub revision: String,
    pub base_ref: Option<String>,
    pub base_commit: String,
    pub run_id: i64,
    pub branch: Option<String>,
    /// `None`: the server made it.
    pub worker: Option<String>,
}

impl Start {
    fn from_spec(start: &Value) -> Option<Start> {
        let text = |name: &str| start.get(name).and_then(Value::as_str).map(str::to_string);
        Some(Start {
            revision: text("revision")?,
            base_ref: text("base_ref"),
            base_commit: text("base_commit")?,
            run_id: start.get("run_id")?.as_i64()?,
            branch: text("branch"),
            worker: text("worker"),
        })
    }

    /// Why the run cannot be started: the revision is nowhere to be had.
    fn missing(&self, url: &str) -> String {
        let place = match &self.worker {
            Some(worker) => format!("worker {worker}"),
            None => "the server".to_string(),
        };
        format!(
            "the revision {} to continue from (run {}, on {place}) is neither in this worker's \
             clone nor at {url}. Push its branch {} there and run again, or start fresh",
            self.revision.get(..12).unwrap_or(&self.revision),
            self.run_id,
            self.branch.as_deref().unwrap_or("?"),
        )
    }
}

impl CopySpec {
    /// The copy a run spec (the poll answer's `offer`) asks for; `None` when
    /// the run has none.
    pub fn from_spec(spec: &Value) -> Option<CopySpec> {
        let text = |name: &str| spec.get(name).and_then(Value::as_str).map(str::to_string);
        Some(CopySpec {
            run_id: spec.get("run_id")?.as_i64()?,
            project: text("project")?,
            clone_url: text("clone_url")?,
            branch: text("branch")?,
            base_branch: text("base_branch"),
            start: match spec.get("start") {
                None | Some(Value::Null) => None,
                // A start that cannot be read must not become a start from the
                // base: an empty revision fails the run.
                Some(start) => Some(Start::from_spec(start).unwrap_or(Start {
                    revision: String::new(),
                    base_ref: None,
                    base_commit: String::new(),
                    run_id: 0,
                    branch: None,
                    worker: None,
                })),
            },
        })
    }
}

/// A worktree made for a run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Made {
    /// The worker's clone the worktree belongs to.
    pub repo: PathBuf,
    pub path: PathBuf,
    pub branch: String,
    pub base: Base,
}

/// The clone of a project under the working folder. Only a plain project
/// key makes a folder name, so nothing from the server can reach outside it.
pub fn clone_dir(work_dir: &Path, project: &str) -> Result<PathBuf, String> {
    let plain = !project.is_empty()
        && project.len() <= 64
        && project
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !plain {
        return Err(format!("{project:?} is not a project key"));
    }
    Ok(work_dir.join("repos").join(project))
}

/// The folder of a run's worktree; the worker decides it, not the server.
pub fn worktree_dir(work_dir: &Path, run_id: i64) -> PathBuf {
    work_dir.join("worktrees").join(run_id.to_string())
}

/// Makes the run's working copy: the clone is made or fetched, then the
/// worktree is added on the run's branch. The error says why in words fit
/// for the run's record.
pub async fn make(git: &Git, sync: &Git, work_dir: &Path, spec: &CopySpec) -> Result<Made, String> {
    let repo = clone_dir(work_dir, &spec.project)?;
    let path = worktree_dir(work_dir, spec.run_id);
    let hide = |why: ProviderError| hide_paths(&why.message, work_dir, &repo, &path);
    let remote = Source::Remote {
        url: spec.clone_url.clone(),
        cache: repo.clone(),
    };
    sync.fetch(&remote, None, sync.timeout())
        .await
        .map_err(|why| format!("could not clone or fetch {}: {}", spec.clone_url, hide(why)))?;
    let mut request = PrepareRequest {
        source: Source::Local { repo: repo.clone() },
        path: path.clone(),
        branch: spec.branch.clone(),
        base: spec.base_branch.clone(),
    };
    let making = |why| format!("could not make the working copy: {}", hide(why));
    let base = match &spec.start {
        None => {
            let made = git.prepare(&request, git.timeout()).await.map_err(making)?;
            Base {
                name: made.base_name,
                commit: made.base.to_string(),
            }
        }
        Some(start) => {
            let revision = RevisionId::new(start.revision.as_str()).map_err(making)?;
            // The clone may hold it already (this worker made it); else one
            // more try asks the address for exactly this commit.
            sync.fetch(&remote, Some(&revision), sync.timeout())
                .await
                .map_err(|_| start.missing(&spec.clone_url))?;
            request.base = start.base_ref.clone();
            let made = git
                .prepare_at(&request, &revision, git.timeout())
                .await
                .map_err(making)?;
            Base {
                name: made.base_name,
                commit: start.base_commit.clone(),
            }
        }
    };
    Ok(Made {
        repo,
        path,
        branch: spec.branch.clone(),
        base,
    })
}

fn hide_paths(text: &str, work_dir: &Path, repo: &Path, path: &Path) -> String {
    let text = scrub(text, &path.to_string_lossy());
    let text = scrub(&text, &repo.to_string_lossy());
    scrub(&text, &work_dir.to_string_lossy())
}

/// The `worktree` of the `started` report.
pub fn started_report(made: &Made) -> Value {
    json!({
        "path": made.path.to_string_lossy(),
        "base_ref": made.base.name,
        "base_commit": made.base.commit,
    })
}

/// The `worktree` of a `finish` report for a run whose copy could not be made.
pub fn failed_report(why: &str) -> Value {
    json!({ "state": "none", "note": why })
}

fn evidence(found: &Changes) -> Value {
    json!({
        "head": found.head.as_str(),
        "head_moved": found.moved,
        "commit_count": found.ahead,
        "last_commit": (found.ahead > 0).then(|| found.head.as_str()),
        "last_subject": found.subject,
        "uncommitted": found.uncommitted(),
        "uncommitted_count": found.changed_files(),
        "uncommitted_cut": false,
        "untracked_count": found.untracked(),
    })
}

/// Looks at the worktree after the run's process ended and removes it when
/// it has no changes; the `worktree` of the `finish` report. Never fails: when
/// unsure it keeps the copy and says why.
pub async fn end_report(git: &Git, made: &Made) -> Value {
    let hide = |why: String| {
        scrub(
            &scrub(&why, &made.path.to_string_lossy()),
            &made.repo.to_string_lossy(),
        )
    };
    let kept_unsure = |note: String| json!({ "state": "kept", "has_changes": false, "changed_files": 0, "ahead": 0, "note": note });
    if !made.path.exists() {
        return json!({ "state": "none", "note": "the working copy was not there any more" });
    }
    let base = match RevisionId::new(made.base.commit.as_str()) {
        Ok(base) => base,
        Err(why) => {
            return kept_unsure(format!(
                "could not inspect the working copy: {}",
                hide(why.message)
            ));
        }
    };
    let found = match git.changes(&made.path, &base, git.timeout()).await {
        Ok(found) => found,
        Err(why) => {
            return kept_unsure(format!(
                "could not inspect the working copy: {}",
                hide(why.message)
            ));
        }
    };
    if found.has_changes() {
        return json!({
            "state": "kept",
            "has_changes": true,
            "changed_files": found.changed_files(),
            "ahead": found.ahead,
            "files": found.files(),
            "files_cut": found.unlisted,
            "evidence": evidence(&found),
        });
    }
    let source = Source::Local {
        repo: made.repo.clone(),
    };
    match git
        .release(&source, &made.path, &made.branch, &base, git.timeout())
        .await
    {
        Ok(()) => json!({ "state": "removed", "evidence": evidence(&found) }),
        Err(why) => {
            let why = why.message;
            let mut report =
                kept_unsure(format!("could not remove the working copy: {}", hide(why)));
            report["evidence"] = evidence(&found);
            report
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_key_names_a_clone() {
        let root = Path::new("work");
        assert_eq!(
            clone_dir(root, "TRK").unwrap(),
            root.join("repos").join("TRK")
        );
        for bad in ["", "..", "a/b", "a\\b", "C:", "x y"] {
            assert!(clone_dir(root, bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_spec_without_a_clone_address_has_no_copy() {
        let spec = json!({ "run_id": 4, "project": "TRK", "branch": "aurora/TRK-1-run4" });
        assert_eq!(CopySpec::from_spec(&spec), None);
        let spec = json!({
            "run_id": 4, "project": "TRK", "branch": "aurora/TRK-1-run4",
            "clone_url": "https://example.test/r.git", "base_branch": null
        });
        let copy = CopySpec::from_spec(&spec).unwrap();
        assert_eq!(copy.base_branch, None);
        assert_eq!(copy.clone_url, "https://example.test/r.git");
    }
}
