//! Version control for the runner: the working-copy operations are the git
//! provider of [`aurora_exec::git`] behind [`aurora_exec::vcs::Provider`]
//! (shared with a remote worker); what the store makes of a working copy's
//! changes is added here.

use aurora_store::outcome::RepoEvidence;

pub mod carry;
pub mod diff;
pub mod integrate;

pub use aurora_exec::git::{BASE_NOT_RECORDED, Git, TIMEOUT, scrub};
pub use aurora_exec::vcs::{Changes, PrepareRequest, Provider, RevisionId, Source};

/// What a run's working copy shows, in the store's terms.
pub trait Evidence {
    fn evidence(&self) -> RepoEvidence;
}

impl Evidence for Changes {
    fn evidence(&self) -> RepoEvidence {
        let committed = self.ahead > 0;
        let head = self.head.to_string();
        RepoEvidence {
            head: head.clone(),
            head_moved: self.moved,
            commit_count: i64::try_from(self.ahead).unwrap_or(i64::MAX),
            last_commit: committed.then_some(head),
            last_subject: self.subject.clone(),
            uncommitted: self.uncommitted(),
            uncommitted_count: self.changed_files(),
            uncommitted_cut: false,
            untracked_count: self.untracked(),
        }
    }
}

/// The revision a run's working copy started from, as recorded.
pub fn base_revision(recorded: Option<&str>) -> Result<RevisionId, String> {
    let recorded = recorded.ok_or_else(|| BASE_NOT_RECORDED.to_string())?;
    RevisionId::new(recorded).map_err(|err| err.message)
}
