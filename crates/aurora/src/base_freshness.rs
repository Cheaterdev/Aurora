//! Whether a team's base is out of date: the standing part it was told has
//! another mark now, or the code has moved far since its commit.

use std::path::Path;

use aurora_store::team_base::{Base, Bases, Freshness, Yardstick};

use crate::gitwork::{self, Git};

/// Fills in [`Base::freshness`] of both slots.
pub(crate) async fn judge(git: &Git, now: &Yardstick, bases: &mut Bases) {
    for base in [&mut bases.in_use, &mut bases.waiting]
        .into_iter()
        .flatten()
    {
        base.freshness = Some(of(git, now, base).await);
    }
}

async fn of(git: &Git, now: &Yardstick, base: &Base) -> Freshness {
    let mut found = Freshness::default();
    if base.standing_mark != now.mark {
        found
            .reasons
            .push("the standing text changed since this base was made".into());
    }
    if let Some(commit) = &base.commit {
        match moved(git, now, commit).await {
            Ok(reason) => found.reasons.extend(reason),
            Err(why) => found.unchecked = Some(why),
        }
    }
    found.out_of_date = !found.reasons.is_empty();
    found
}

/// Why the code has moved far since `commit`, or `None` when it has not.
async fn moved(git: &Git, now: &Yardstick, commit: &str) -> Result<Option<String>, String> {
    let Some(repo) = &now.repo else {
        return Err("the project has no repository on this computer".into());
    };
    let unread = |why: String| {
        format!(
            "could not read the project's repository: {}",
            gitwork::scrub(&why, repo)
        )
    };
    let path = Path::new(repo);
    let head = git
        .current_commit(path, now.base_branch.as_deref())
        .await
        .map_err(unread)?;
    let count = git
        .commits_since(path, commit, &head, &now.folders)
        .await
        .map_err(unread)?;
    let Some(count) = count else {
        return Ok(Some(
            "the commit it was made at is no longer in the repository".into(),
        ));
    };
    let which = if now.folders.is_empty() {
        "the code"
    } else {
        "the team's folders"
    };
    Ok((count > now.far_commits).then(|| {
        format!(
            "{count} commits since it was made touch {which}, more than {}",
            now.far_commits
        )
    }))
}
