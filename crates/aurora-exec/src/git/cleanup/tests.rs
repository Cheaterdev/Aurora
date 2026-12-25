//! Against real repositories in temporary folders (they need `git` on `PATH`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::super::tests::{make_repo, sh};
use super::super::{Git, canonical};
use super::index_blocker;
use crate::vcs::{ErrorKind, PrepareRequest, Provider, Source, aside_of};

const LIMIT: Duration = Duration::from_secs(60);
const BRANCH: &str = "aurora/T-1-run1";

async fn copy(dir: &Path) -> (PathBuf, PathBuf) {
    let repo = make_repo(&dir.join("repo"));
    std::fs::write(repo.join(".gitignore"), "target/\n").unwrap();
    sh(&repo, &["add", "-A"]);
    sh(&repo, &["commit", "-q", "-m", "ignore"]);
    let path = canonical(dir).unwrap().join("worktrees").join("1");
    let request = PrepareRequest {
        source: Source::Local { repo: repo.clone() },
        path: path.clone(),
        branch: BRANCH.into(),
        base: None,
    };
    Git::system().prepare(&request, LIMIT).await.unwrap();
    (repo, path)
}

fn commit(dir: &Path) {
    std::fs::write(dir.join("work.txt"), "work\n").unwrap();
    sh(dir, &["add", "-A"]);
    sh(dir, &["commit", "-q", "-m", "work"]);
}

fn has_branch(repo: &Path) -> bool {
    !sh(repo, &["branch", "--list", BRANCH]).is_empty()
}

#[tokio::test]
async fn a_merged_clean_copy_goes_with_its_ignored_files_and_its_branch() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, path) = copy(dir.path()).await;
    commit(&path);
    std::fs::create_dir_all(path.join("target")).unwrap();
    std::fs::write(path.join("target").join("big.bin"), "built").unwrap();
    let git = Git::system();

    let held = git
        .held(&repo, &path, BRANCH, Some("main"), LIMIT)
        .await
        .unwrap();
    assert_eq!(held.unmerged, Some(1), "{held:?}");
    let why = git
        .set_aside(&repo, &path, BRANCH, Some("main"), false, LIMIT)
        .await
        .unwrap_err();
    assert_eq!(why.kind, ErrorKind::Refused, "{why}");
    assert!(path.join("work.txt").is_file());

    sh(&repo, &["merge", "-q", "--ff-only", BRANCH]);
    git.set_aside(&repo, &path, BRANCH, Some("main"), false, LIMIT)
        .await
        .unwrap();
    assert!(!path.exists() && aside_of(&path).is_dir());
    for _ in 0..2 {
        let kept = git
            .finish_removal(&repo, &path, BRANCH, Some("main"), LIMIT)
            .await
            .unwrap();
        assert!(!kept);
    }
    assert!(!aside_of(&path).exists() && !has_branch(&repo));
    assert_eq!(sh(&repo, &["worktree", "list"]).lines().count(), 1);
}

#[tokio::test]
async fn extra_files_keep_a_copy_however_it_is_asked() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, path) = copy(dir.path()).await;
    std::fs::write(path.join("mine.txt"), "only here").unwrap();
    let git = Git::system();

    for keep_line in [false, true] {
        let why = git
            .set_aside(&repo, &path, BRANCH, Some("main"), keep_line, LIMIT)
            .await
            .unwrap_err();
        assert_eq!(why.kind, ErrorKind::Refused, "{why}");
    }
    assert!(path.join("mine.txt").is_file() && has_branch(&repo));

    std::fs::remove_file(path.join("mine.txt")).unwrap();
    sh(&path, &["update-index", "--assume-unchanged", "README.md"]);
    std::fs::write(path.join("README.md"), "hidden from status").unwrap();
    assert!(
        git.set_aside(&repo, &path, BRANCH, Some("main"), false, LIMIT)
            .await
            .is_err()
    );
    assert!(path.join("README.md").is_file());
}

#[tokio::test]
async fn a_copy_removed_for_space_leaves_its_unmerged_commits_on_the_branch() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, path) = copy(dir.path()).await;
    commit(&path);
    let head = sh(&path, &["rev-parse", "HEAD"]);
    let git = Git::system();

    git.set_aside(&repo, &path, BRANCH, Some("main"), true, LIMIT)
        .await
        .unwrap();
    let kept = git
        .finish_removal(&repo, &path, BRANCH, Some("main"), LIMIT)
        .await
        .unwrap();
    assert!(kept);
    assert!(!path.exists() && !aside_of(&path).exists());
    assert_eq!(sh(&repo, &["rev-parse", BRANCH]), head);
}

#[tokio::test]
async fn a_detached_commit_or_a_locked_copy_stays() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, path) = copy(dir.path()).await;
    let git = Git::system();
    sh(&repo, &["worktree", "lock", path.to_str().unwrap()]);
    let held = git
        .held(&repo, &path, BRANCH, Some("main"), LIMIT)
        .await
        .unwrap();
    assert!(held.blocker.unwrap().contains("locked"));
    sh(&repo, &["worktree", "unlock", path.to_str().unwrap()]);

    sh(&path, &["checkout", "-q", "--detach"]);
    commit(&path);
    let held = git
        .held(&repo, &path, BRANCH, Some("main"), LIMIT)
        .await
        .unwrap();
    assert!(held.blocker.unwrap().contains("no branch"));
    assert!(
        git.set_aside(&repo, &path, BRANCH, Some("main"), true, LIMIT)
            .await
            .is_err()
    );
}

#[test]
fn the_index_blocks_on_submodules_and_hidden_files() {
    assert_eq!(index_blocker(b"H 100644 aa 0\ta\0"), None);
    assert!(index_blocker(b"h 100644 aa 0\ta\0").is_some());
    assert!(index_blocker(b"S 100644 aa 0\ta\0").is_some());
    assert!(index_blocker(b"H 160000 aa 0\tsub\0").is_some());
}
