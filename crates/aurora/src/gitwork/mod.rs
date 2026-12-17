//! Git for the runner: the working-copy operations live in
//! [`aurora_exec::git`] (shared with a remote worker); what the store makes of
//! an inspection is added here.

use aurora_store::outcome::RepoEvidence;

pub use aurora_exec::git::*;

/// What a run's working copy shows, in the store's terms.
pub trait Evidence {
    fn evidence(&self) -> RepoEvidence;
}

impl Evidence for Inspection {
    fn evidence(&self) -> RepoEvidence {
        let committed = self.ahead > 0;
        RepoEvidence {
            head: self.head.clone(),
            head_moved: self.moved,
            commit_count: self.ahead,
            last_commit: committed.then(|| self.head.clone()),
            last_subject: self.subject.clone(),
            uncommitted: self.uncommitted.clone(),
            uncommitted_count: self.changed_files,
            uncommitted_cut: false,
            untracked_count: self.untracked,
        }
    }
}
