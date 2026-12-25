//! Conflict detection and integration against real repositories in temporary
//! folders. They need `git` on `PATH`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::super::Git;
use super::super::tests::{make_repo, sh};
use super::merge_tree_conflicts;
use crate::vcs::{ConflictKind, ErrorKind, Integration, Provider, RevisionId};

const LIMIT: Duration = Duration::from_secs(60);

fn git() -> Git {
    Git::system()
}

fn rev(text: &str) -> RevisionId {
    RevisionId::new(text).unwrap()
}

fn commit(dir: &Path, file: &str, text: &str, message: &str) -> RevisionId {
    std::fs::write(dir.join(file), text).unwrap();
    sh(dir, &["add", "-A"]);
    sh(dir, &["commit", "-q", "-m", message]);
    rev(&sh(dir, &["rev-parse", "HEAD"]))
}

fn tip(repo: &Path, branch: &str) -> RevisionId {
    rev(&sh(repo, &["rev-parse", &format!("refs/heads/{branch}")]))
}

/// A repository whose `main` has one more commit than where `work` started,
/// with `work`'s commit given by `work`; nothing is checked out on either
/// (the main working tree is detached). Returns the repository, `main`'s
/// tip and `work`'s tip.
fn diverged(
    dir: &Path,
    main: Option<(&str, &str)>,
    work: (&str, &str),
) -> (PathBuf, RevisionId, RevisionId) {
    let repo = make_repo(&dir.join("repo"));
    sh(&repo, &["checkout", "-q", "-b", "work"]);
    let work = commit(&repo, work.0, work.1, "work");
    sh(&repo, &["checkout", "-q", "main"]);
    let main = match main {
        Some((file, text)) => commit(&repo, file, text, "main moved on"),
        None => tip(&repo, "main"),
    };
    sh(&repo, &["checkout", "-q", "--detach"]);
    (repo, main, work)
}

fn clean_tree(repo: &Path) {
    assert_eq!(
        sh(repo, &["status", "--porcelain"]),
        "",
        "the working tree was touched"
    );
}

#[tokio::test]
async fn a_branch_behind_the_work_is_moved_forward_and_a_repeat_returns_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, main, work) = diverged(dir.path(), None, ("a.txt", "a\n"));
    assert_eq!(git().tip(&repo, "main", LIMIT).await.unwrap(), main);

    let joined = git()
        .integrate(&repo, "main", &main, &work, LIMIT)
        .await
        .unwrap();
    assert_eq!(joined, Integration::Integrated(work.clone()));
    assert_eq!(tip(&repo, "main"), work);
    clean_tree(&repo);

    // A repeat, with the old expected revision too, changes nothing.
    let again = git()
        .integrate(&repo, "main", &main, &work, LIMIT)
        .await
        .unwrap();
    assert_eq!(again, Integration::Integrated(work.clone()));
    assert_eq!(tip(&repo, "main"), work);
}

#[tokio::test]
async fn diverged_lines_without_conflict_get_one_merge_commit_with_both_parents() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, main, work) = diverged(dir.path(), Some(("b.txt", "b\n")), ("a.txt", "a\n"));
    assert!(
        git()
            .conflicts(&repo, &main, &work, LIMIT)
            .await
            .unwrap()
            .is_empty()
    );

    let Integration::Integrated(joined) = git()
        .integrate(&repo, "main", &main, &work, LIMIT)
        .await
        .unwrap()
    else {
        panic!("expected an integration");
    };
    assert_eq!(tip(&repo, "main"), joined);
    let parents = sh(
        &repo,
        &["rev-list", "--parents", "-n", "1", joined.as_str()],
    );
    assert_eq!(
        parents,
        format!("{} {} {}", joined.as_str(), main.as_str(), work.as_str())
    );
    let files = sh(&repo, &["ls-tree", "--name-only", joined.as_str()]);
    assert_eq!(files, "README.md\na.txt\nb.txt");
    clean_tree(&repo);

    let again = git()
        .integrate(&repo, "main", &main, &work, LIMIT)
        .await
        .unwrap();
    assert_eq!(again, Integration::Integrated(joined.clone()));
    assert_eq!(
        sh(&repo, &["rev-list", "--count", "main"]),
        "4",
        "no second merge commit"
    );
}

#[tokio::test]
async fn a_conflict_merges_nothing_and_names_the_files() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, main, work) = diverged(
        dir.path(),
        Some(("README.md", "main says\n")),
        ("README.md", "work says\n"),
    );

    let found = git().conflicts(&repo, &main, &work, LIMIT).await.unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, ConflictKind::Content);
    assert_eq!(found[0].files, ["README.md"]);

    let joined = git()
        .integrate(&repo, "main", &main, &work, LIMIT)
        .await
        .unwrap();
    assert_eq!(joined, Integration::Conflicts(found));
    assert_eq!(tip(&repo, "main"), main, "nothing merged");
    clean_tree(&repo);
}

#[tokio::test]
async fn a_checked_out_base_branch_is_refused_and_left_alone() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, main, work) = diverged(dir.path(), None, ("a.txt", "a\n"));
    sh(&repo, &["checkout", "-q", "main"]);

    let why = git()
        .integrate(&repo, "main", &main, &work, LIMIT)
        .await
        .unwrap_err();
    assert_eq!(why.kind, ErrorKind::Refused, "{why}");
    assert!(why.message.contains("checked out"), "{why}");
    assert_eq!(tip(&repo, "main"), main);
    assert!(!repo.join("a.txt").exists());

    // Checked out in another working tree counts the same.
    sh(&repo, &["checkout", "-q", "--detach"]);
    let other = dir.path().join("other");
    sh(
        &repo,
        &["worktree", "add", "-q", &other.to_string_lossy(), "main"],
    );
    let why = git()
        .integrate(&repo, "main", &main, &work, LIMIT)
        .await
        .unwrap_err();
    assert_eq!(why.kind, ErrorKind::Refused, "{why}");
    assert_eq!(tip(&repo, "main"), main);
}

#[tokio::test]
async fn a_checked_out_line_is_told_beforehand() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, ..) = diverged(dir.path(), None, ("a.txt", "a\n"));
    let held = async |name| git().checked_out_line(&repo, name, LIMIT).await.unwrap();
    assert_eq!(held(Some("main")).await, None);

    sh(&repo, &["checkout", "-q", "main"]);
    assert_eq!(held(Some("main")).await.as_deref(), Some("main"));
    assert_eq!(held(None).await.as_deref(), Some("main"));
    assert_eq!(held(Some("work")).await, None);
}

#[tokio::test]
async fn a_branch_that_moved_since_it_was_read_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, main, work) = diverged(dir.path(), Some(("b.txt", "b\n")), ("a.txt", "a\n"));
    let old = rev(&sh(&repo, &["rev-parse", "main~1"]));
    let why = git()
        .integrate(&repo, "main", &old, &work, LIMIT)
        .await
        .unwrap_err();
    assert_eq!(why.kind, ErrorKind::Stale, "{why}");
    assert_eq!(tip(&repo, "main"), main);
}

#[tokio::test]
async fn a_lock_left_by_a_killed_ref_update_leaves_the_branch_where_it_was() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, main, work) = diverged(dir.path(), Some(("b.txt", "b\n")), ("a.txt", "a\n"));
    // What a git killed between taking the lock and renaming it leaves.
    let lock = repo
        .join(".git")
        .join("refs")
        .join("heads")
        .join("main.lock");
    std::fs::write(&lock, format!("{}\n", work.as_str())).unwrap();

    let why = git()
        .integrate(&repo, "main", &main, &work, LIMIT)
        .await
        .unwrap_err();
    assert_eq!(why.kind, ErrorKind::Failed, "{why}");
    assert_eq!(tip(&repo, "main"), main, "old, not half-moved");

    std::fs::remove_file(&lock).unwrap();
    let joined = git()
        .integrate(&repo, "main", &main, &work, LIMIT)
        .await
        .unwrap();
    assert!(matches!(joined, Integration::Integrated(_)), "{joined:?}");
}

#[tokio::test]
async fn a_call_out_of_time_leaves_the_branch_old_or_new() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, main, work) = diverged(dir.path(), Some(("b.txt", "b\n")), ("a.txt", "a\n"));
    for micros in [1, 50_000, 200_000] {
        let outcome = git()
            .integrate(&repo, "main", &main, &work, Duration::from_micros(micros))
            .await;
        let now = tip(&repo, "main");
        match outcome {
            Ok(Integration::Integrated(joined)) => assert_eq!(now, joined),
            Ok(other) => panic!("{other:?}"),
            Err(why) => {
                assert_eq!(why.kind, ErrorKind::Timeout, "{why}");
                let parents = sh(&repo, &["rev-list", "--parents", "-n", "1", now.as_str()]);
                assert!(
                    now == main || parents.ends_with(work.as_str()),
                    "half-moved: {parents}"
                );
            }
        }
    }
    let done = git()
        .integrate(&repo, "main", &tip(&repo, "main"), &work, LIMIT)
        .await
        .unwrap();
    assert!(matches!(done, Integration::Integrated(_)), "{done:?}");
}

#[tokio::test]
async fn an_unknown_branch_or_revision_is_not_found_and_a_bad_name_is_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, main, work) = diverged(dir.path(), None, ("a.txt", "a\n"));
    let why = git().tip(&repo, "nope", LIMIT).await.unwrap_err();
    assert_eq!(why.kind, ErrorKind::NotFound, "{why}");
    let why = git().tip(&repo, "a..b", LIMIT).await.unwrap_err();
    assert_eq!(why.kind, ErrorKind::Invalid, "{why}");
    let unknown = rev("0123456789abcdef0123456789abcdef01234567");
    let why = git()
        .integrate(&repo, "main", &main, &unknown, LIMIT)
        .await
        .unwrap_err();
    assert_eq!(why.kind, ErrorKind::NotFound, "{why}");
    let why = git()
        .conflicts(&repo, &main, &unknown, LIMIT)
        .await
        .unwrap_err();
    assert_eq!(why.kind, ErrorKind::NotFound, "{why}");
    let why = git()
        .integrate(&repo, "nope", &main, &work, LIMIT)
        .await
        .unwrap_err();
    assert_eq!(why.kind, ErrorKind::NotFound, "{why}");
}

#[test]
fn merge_tree_output_is_read_into_conflicts_with_every_file() {
    let raw = b"b55793292a3fccdc1ed893aeae3c9707810e7182\0f.txt\0gone.txt\0\0\
1\0f.txt\0Auto-merging\0Auto-merging f.txt\n\0\
1\0f.txt\0CONFLICT (contents)\0CONFLICT (content): Merge conflict in f.txt\n\0\
2\0old.txt\0new.txt\0CONFLICT (rename/delete)\0CONFLICT (rename/delete): ...\n\0";
    let found = merge_tree_conflicts(raw).unwrap();
    assert_eq!(found.len(), 3, "{found:?}");
    assert_eq!(found[0].kind, ConflictKind::Content);
    assert_eq!(found[0].files, ["f.txt"]);
    assert_eq!(found[1].kind, ConflictKind::Rename);
    assert_eq!(found[1].files, ["new.txt", "old.txt"]);
    // Conflicted, named by no message.
    assert_eq!(found[2].kind, ConflictKind::Other);
    assert_eq!(found[2].files, ["gone.txt"]);
}
