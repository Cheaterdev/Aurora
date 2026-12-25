//! Removing kept working copies: after the card's change was integrated, and
//! when the owner asks. The provider checks and deletes
//! ([`Provider::set_aside`], [`Provider::finish_removal`]); the run is recorded
//! only once the disk is done, so a crash in between is finished by the next
//! [`sweep`].

use std::path::Path;
use std::time::Duration;

use aurora_exec::vcs::{ProviderError, aside_of};
use aurora_store::copies::{self, KeptCopy};
use aurora_store::failpoints::{self, Point};
use aurora_store::request_log::{self, Reply, RequestKey};
use aurora_store::{Store, StoreError, now_millis};

use crate::gitwork::{Provider, scrub};
use crate::housekeeping::worktrees_dir;

/// Deleting a large build folder takes longer than a git command.
const LIMIT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Removal {
    /// `branch_kept`: it has commits the base branch does not.
    Removed { branch_kept: bool },
    /// Why the copy stays; nothing was deleted.
    Kept(String),
}

/// Whether the run's folder is the one Aurora made for it in this data folder.
pub(crate) fn is_ours(data_dir: &Path, copy: &KeptCopy) -> bool {
    let path = Path::new(&copy.path);
    path.file_name().and_then(|n| n.to_str()) == Some(copy.run.to_string().as_str())
        && path.parent().is_some_and(|parent| {
            std::path::absolute(parent).ok() == std::path::absolute(worktrees_dir(data_dir)).ok()
        })
}

/// Removes one kept copy. With `keep_line` a copy whose commits are not in
/// `base` goes too, and its branch stays; uncommitted files always keep it.
async fn remove<P: Provider>(
    store: &Store,
    provider: &P,
    copy: &KeptCopy,
    base: Option<&str>,
    keep_line: bool,
    actor: Option<i64>,
    request: Option<RequestKey>,
) -> Result<Removal, StoreError> {
    let repo = Path::new(&copy.repo);
    let path = Path::new(&copy.path);
    let kept = |err: ProviderError| Ok(Removal::Kept(scrub(&err.message, &copy.repo)));
    if !aside_of(path).exists() {
        if let Err(err) = provider
            .set_aside(repo, path, &copy.branch, base, keep_line, LIMIT)
            .await
        {
            return kept(err);
        }
        failpoints::hit(Point::CopyAfterSetAside);
    }
    let branch_kept = match provider
        .finish_removal(repo, path, &copy.branch, base, LIMIT)
        .await
    {
        Ok(branch_kept) => branch_kept,
        Err(err) => return kept(err),
    };
    let run = copy.run;
    let retention = store.request_retention();
    store
        .write(move |tx| {
            let now = now_millis();
            request_log::run(tx, request.as_ref(), now, retention, || {
                copies::record_removed(tx, now, actor, run, branch_kept)?;
                Ok(Reply::new(200, removed_body(run, branch_kept)))
            })
        })
        .await?;
    Ok(Removal::Removed { branch_kept })
}

/// What the API answers for a removed copy, and keeps for its request id.
pub(crate) fn removed_body(run: i64, branch_kept: bool) -> String {
    serde_json::json!({ "run": run, "branch_kept": branch_kept }).to_string()
}

/// The owner's removal of one listed copy. `None` when the run has no kept
/// copy here (any more). `request` is recorded with the removal, not when the
/// copy stays.
pub async fn remove_for_owner<P: Provider>(
    store: &Store,
    provider: &P,
    data_dir: &Path,
    run_id: i64,
    actor: i64,
    request: Option<RequestKey>,
) -> Result<Option<Removal>, StoreError> {
    let Some(copy) = store.read(move |c| copies::find(c, run_id)).await? else {
        return Ok(None);
    };
    if !is_ours(data_dir, &copy) {
        return Ok(Some(Removal::Kept(
            "the folder is not in this data folder".into(),
        )));
    }
    if copy.card_busy {
        return Ok(Some(Removal::Kept("a run of the card is going".into())));
    }
    let base = copy.base_ref.clone();
    let actor = Some(actor);
    remove(
        store,
        provider,
        &copy,
        base.as_deref(),
        true,
        actor,
        request,
    )
    .await
    .map(Some)
}

/// Finishes interrupted removals and removes the copies whose work the
/// integrated branch holds. Problems are logged: this is cleaning up, and
/// never fails what caused it.
pub async fn sweep<P: Provider>(store: &Store, provider: &P, data_dir: &Path) {
    let found = match store.read(copies::kept).await {
        Ok(found) => found,
        Err(err) => {
            tracing::warn!(error = %err, "could not look for working copies to remove");
            return;
        }
    };
    for copy in found {
        if !is_ours(data_dir, &copy) {
            continue;
        }
        let path = Path::new(&copy.path);
        let interrupted = aside_of(path).exists();
        let base = copy.integrated_into.clone().or(copy.base_ref.clone());
        if !interrupted {
            if copy.integrated_into.is_none() || copy.card_busy {
                continue;
            }
            // A folder that is gone is recorded only when nothing is left of
            // its work that the base branch does not have.
            if !path.exists() {
                let held = provider
                    .held(
                        Path::new(&copy.repo),
                        path,
                        &copy.branch,
                        base.as_deref(),
                        LIMIT,
                    )
                    .await;
                if !held.is_ok_and(|held| held.unmerged == Some(0)) {
                    continue;
                }
            }
        }
        match remove(store, provider, &copy, base.as_deref(), false, None, None).await {
            Ok(Removal::Removed { .. }) => {
                tracing::info!(run = copy.run, "removed an integrated working copy");
            }
            Ok(Removal::Kept(why)) => {
                tracing::debug!(run = copy.run, why, "a working copy stays");
            }
            Err(err) => {
                tracing::warn!(run = copy.run, error = %err, "could not record a removed copy");
            }
        }
    }
}
