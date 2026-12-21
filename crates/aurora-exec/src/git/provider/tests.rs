//! The git provider against real repositories in temporary folders. They
//! need `git` on `PATH` and fail loudly without it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::super::tests::{make_repo, sh};
use super::super::{Git, canonical};
use crate::vcs::{
    ChangedFile, ErrorKind, FileStatus, PrepareRequest, Provider, RevisionId, Source,
};

const LIMIT: Duration = Duration::from_secs(60);
const UNKNOWN: &str = "0123456789abcdef0123456789abcdef01234567";

fn git() -> Git {
    Git::system()
}

fn rev(text: &str) -> RevisionId {
    RevisionId::new(text).unwrap()
}

fn file(path: &str, status: FileStatus) -> ChangedFile {
    ChangedFile::new(path, status).unwrap()
}

fn commit(dir: &Path, message: &str) -> String {
    sh(dir, &["add", "-A"]);
    sh(dir, &["commit", "-q", "-m", message]);
    sh(dir, &["rev-parse", "HEAD"])
}

fn local(repo: &Path, path: PathBuf, branch: &str) -> PrepareRequest {
    PrepareRequest {
        source: Source::Local {
            repo: repo.to_path_buf(),
        },
        path,
        branch: branch.into(),
        base: None,
    }
}

#[tokio::test]
async fn prepare_makes_the_runs_copy_and_a_repeat_returns_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let repo = make_repo(&dir.path().join("repo"));
    let data = canonical(dir.path()).unwrap();
    let request = local(&repo, data.join("worktrees").join("1"), "aurora/T-1-run1");

    let made = git().prepare(&request, LIMIT).await.unwrap();
    assert_eq!(made.base_name, "main");
    assert_eq!(made.base.as_str(), sh(&repo, &["rev-parse", "HEAD"]));
    assert_eq!(
        sh(&request.path, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "aurora/T-1-run1"
    );
    assert_eq!(git().prepare(&request, LIMIT).await.unwrap(), made);

    // A copy with work in it is not the one asked for: refused, left alone.
    std::fs::write(request.path.join("mine.txt"), "keep").unwrap();
    let why = git().prepare(&request, LIMIT).await.unwrap_err();
    assert_eq!(why.kind, ErrorKind::Refused, "{why}");
    assert!(request.path.join("mine.txt").is_file());
}

#[tokio::test]
async fn changes_list_recorded_and_unrecorded_files_with_their_status() {
    let dir = tempfile::tempdir().unwrap();
    let repo = make_repo(&dir.path().join("repo"));
    let data = canonical(dir.path()).unwrap();
    let request = local(&repo, data.join("worktrees").join("2"), "aurora/T-1-run2");
    let made = git().prepare(&request, LIMIT).await.unwrap();
    let copy = &request.path;

    let clean = git().changes(copy, &made.base, LIMIT).await.unwrap();
    assert!(!clean.has_changes());
    assert_eq!(clean.head, made.base);

    std::fs::write(copy.join("done.txt"), "done\n").unwrap();
    commit(copy, "work");
    sh(copy, &["mv", "done.txt", "moved.txt"]);
    std::fs::write(copy.join("README.md"), "changed\n").unwrap();
    std::fs::write(copy.join("new.txt"), "new\n").unwrap();

    let found = git().changes(copy, &made.base, LIMIT).await.unwrap();
    assert!(found.has_changes());
    assert_eq!((found.ahead, found.moved), (1, true));
    assert_eq!(found.subject.as_deref(), Some("work"));
    assert_eq!(found.head.as_str(), sh(copy, &["rev-parse", "HEAD"]));
    assert_eq!(found.recorded, [file("done.txt", FileStatus::Added)]);
    let mut unrecorded = found.unrecorded.clone();
    unrecorded.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(
        unrecorded,
        [
            file("README.md", FileStatus::Modified),
            file(
                "moved.txt",
                FileStatus::Renamed {
                    from: "done.txt".into()
                }
            ),
            file("new.txt", FileStatus::Untracked),
        ]
    );
    assert_eq!((found.changed_files(), found.untracked()), (3, 1));
    assert_eq!(
        found.files(),
        ["README.md", "done.txt", "moved.txt", "new.txt"]
    );
}

#[tokio::test]
async fn diff_between_two_commits_lists_the_files_and_cuts_the_patch() {
    let dir = tempfile::tempdir().unwrap();
    let repo = make_repo(&dir.path().join("repo"));
    let first = rev(&sh(&repo, &["rev-parse", "HEAD"]));
    std::fs::write(repo.join("a.txt"), "one\n").unwrap();
    std::fs::write(repo.join("README.md"), "changed\n").unwrap();
    let second = rev(&commit(&repo, "second"));

    let diff = git()
        .diff(&repo, &first, &second, 1 << 20, LIMIT)
        .await
        .unwrap();
    assert_eq!(
        diff.files,
        [
            file("README.md", FileStatus::Modified),
            file("a.txt", FileStatus::Added)
        ]
    );
    assert!(diff.patch.contains("+one"), "{}", diff.patch);
    assert!(diff.patch.contains("-hello"), "{}", diff.patch);
    assert!(!diff.truncated);

    let short = git().diff(&repo, &first, &second, 10, LIMIT).await.unwrap();
    assert!(short.truncated);
    assert!(short.patch.len() <= 10);
    assert_eq!(short.files, diff.files, "the file list is never cut");

    let back = git()
        .diff(&repo, &second, &first, 1 << 20, LIMIT)
        .await
        .unwrap();
    assert_eq!(back.files[1], file("a.txt", FileStatus::Deleted));

    let why = git()
        .diff(&repo, &first, &rev(UNKNOWN), 1 << 20, LIMIT)
        .await
        .unwrap_err();
    assert_eq!(why.kind, ErrorKind::NotFound, "{why}");
}

#[tokio::test]
async fn diff_counts_lines_marks_binary_files_and_finds_a_move() {
    let dir = tempfile::tempdir().unwrap();
    let repo = make_repo(&dir.path().join("repo"));
    std::fs::write(repo.join("keep.txt"), "a\nb\nc\nd\ne\nf\n").unwrap();
    let first = rev(&commit(&repo, "first"));
    std::fs::rename(repo.join("keep.txt"), repo.join("moved.txt")).unwrap();
    std::fs::write(repo.join("README.md"), "one\ntwo\n").unwrap();
    std::fs::write(repo.join("blob.bin"), [0u8, 1, 2, 0, 255, 0]).unwrap();
    let second = rev(&commit(&repo, "second"));

    let diff = git()
        .diff(&repo, &first, &second, 1 << 20, LIMIT)
        .await
        .unwrap();
    assert_eq!(
        diff.files,
        [
            file("README.md", FileStatus::Modified),
            file("blob.bin", FileStatus::Added),
            file(
                "moved.txt",
                FileStatus::Renamed {
                    from: "keep.txt".into()
                }
            ),
        ]
    );
    let counts: Vec<(&str, Option<u64>, Option<u64>)> = diff
        .counts
        .iter()
        .map(|c| (c.path.as_str(), c.added, c.removed))
        .collect();
    assert_eq!(
        counts,
        [
            ("README.md", Some(2), Some(1)),
            ("blob.bin", None, None),
            ("moved.txt", Some(0), Some(0)),
        ]
    );
    assert!(diff.counts[1].binary());
    assert!(diff.patch.contains("Binary files"), "{}", diff.patch);
    assert!(
        diff.patch.contains("rename from keep.txt"),
        "{}",
        diff.patch
    );
}

#[tokio::test]
async fn fetch_clones_a_remote_and_brings_a_new_revision() {
    let dir = tempfile::tempdir().unwrap();
    let origin = make_repo(&dir.path().join("origin"));
    let cache = dir.path().join("cache").join("T");
    let source = Source::Remote {
        url: origin.to_string_lossy().into_owned(),
        cache: cache.clone(),
    };

    git().fetch(&source, None, LIMIT).await.unwrap();
    assert!(cache.join(".git").exists());
    let first = rev(&sh(&origin, &["rev-parse", "HEAD"]));
    git().fetch(&source, Some(&first), LIMIT).await.unwrap();

    std::fs::write(origin.join("later.txt"), "later\n").unwrap();
    let newer = rev(&commit(&origin, "later"));
    git().fetch(&source, Some(&newer), LIMIT).await.unwrap();
    assert_eq!(
        sh(&cache, &["rev-parse", "refs/remotes/origin/main"]),
        newer.as_str()
    );
    // A repeat does no harm.
    git().fetch(&source, Some(&newer), LIMIT).await.unwrap();

    let why = git()
        .fetch(&source, Some(&rev(UNKNOWN)), LIMIT)
        .await
        .unwrap_err();
    assert_eq!(why.kind, ErrorKind::NotFound, "{why}");

    let here = Source::Local { repo: origin };
    git().fetch(&here, Some(&newer), LIMIT).await.unwrap();
    let why = git()
        .fetch(&here, Some(&rev(UNKNOWN)), LIMIT)
        .await
        .unwrap_err();
    assert_eq!(why.kind, ErrorKind::NotFound, "{why}");
}

#[tokio::test]
async fn a_call_out_of_time_is_a_timeout_and_never_leaves_a_half_made_copy() {
    let dir = tempfile::tempdir().unwrap();
    let repo = make_repo(&dir.path().join("repo"));
    let data = canonical(dir.path()).unwrap();

    let why = git()
        .check_repository(&repo.to_string_lossy(), Duration::ZERO)
        .await
        .unwrap_err();
    assert_eq!(why.kind, ErrorKind::Timeout, "{why}");
    assert!(why.is_retryable());

    // Limits short enough to run out somewhere inside `prepare`: whatever
    // the moment, the call either made the whole copy or left nothing.
    let mut timed_out = 0;
    for (n, millis) in [0u64, 1, 5, 20, 50, 100, 200, 400, 800]
        .into_iter()
        .enumerate()
    {
        let request = local(
            &repo,
            data.join("worktrees").join(n.to_string()),
            &format!("aurora/T-1-run{n}"),
        );
        match git().prepare(&request, Duration::from_millis(millis)).await {
            Ok(made) => {
                assert!(request.path.join("README.md").is_file());
                git()
                    .release(
                        &request.source,
                        &request.path,
                        &request.branch,
                        &made.base,
                        LIMIT,
                    )
                    .await
                    .unwrap();
            }
            Err(why) => {
                assert_eq!(why.kind, ErrorKind::Timeout, "{millis} ms: {why}");
                timed_out += 1;
                assert!(!request.path.exists(), "{millis} ms left a folder");
            }
        }
        assert_eq!(
            sh(&repo, &["branch", "--list", "aurora/*"]),
            "",
            "{millis} ms"
        );
    }
    assert!(timed_out > 0, "a zero limit always runs out");
    assert!(
        !sh(&repo, &["worktree", "list", "--porcelain"]).contains("worktrees"),
        "no stale registration"
    );
}

#[tokio::test]
async fn release_keeps_a_copy_with_work_and_a_repeat_after_removal_does_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let repo = make_repo(&dir.path().join("repo"));
    let data = canonical(dir.path()).unwrap();
    let request = local(&repo, data.join("worktrees").join("3"), "aurora/T-1-run3");
    let made = git().prepare(&request, LIMIT).await.unwrap();
    let provider = git();
    let release = || {
        provider.release(
            &request.source,
            &request.path,
            &request.branch,
            &made.base,
            LIMIT,
        )
    };

    std::fs::write(request.path.join("work.txt"), "work").unwrap();
    let why = release().await.unwrap_err();
    assert_eq!(why.kind, ErrorKind::Refused, "{why}");
    assert!(request.path.join("work.txt").is_file());

    std::fs::remove_file(request.path.join("work.txt")).unwrap();
    release().await.unwrap();
    assert!(!request.path.exists());
    assert_eq!(sh(&repo, &["branch", "--list", "aurora/*"]), "");
    release().await.unwrap();
}

#[tokio::test]
async fn publishing_and_updating_are_not_supported_yet() {
    let dir = tempfile::tempdir().unwrap();
    let repo = make_repo(&dir.path().join("repo"));
    let head = rev(&sh(&repo, &["rev-parse", "HEAD"]));
    let kinds = [
        git()
            .publish(&repo, "main", &head, LIMIT)
            .await
            .unwrap_err(),
        git().update(&repo, &head, LIMIT).await.unwrap_err(),
    ];
    for why in kinds {
        assert_eq!(why.kind, ErrorKind::Unsupported, "{why}");
        assert!(why.message.contains("not supported"), "{why}");
    }
}

#[tokio::test]
async fn a_missing_git_is_reported_as_missing() {
    let dir = tempfile::tempdir().unwrap();
    let why = Git::with_program("aurora-no-such-git-program")
        .check_repository(&dir.path().to_string_lossy(), LIMIT)
        .await
        .unwrap_err();
    assert_eq!(why.kind, ErrorKind::Missing, "{why}");
}

#[tokio::test]
async fn a_copy_can_continue_an_earlier_one_with_its_commits_and_loose_files() {
    let dir = tempfile::tempdir().unwrap();
    let repo = make_repo(&dir.path().join("repo"));
    let data = canonical(dir.path()).unwrap();
    let first = local(&repo, data.join("worktrees").join("1"), "aurora/T-1-run1");
    git().prepare(&first, LIMIT).await.unwrap();
    let old = &first.path;
    std::fs::write(old.join("done.txt"), "done\n").unwrap();
    let committed = commit(old, "work");
    std::fs::write(old.join("README.md"), "edited\n").unwrap();
    std::fs::create_dir_all(old.join("sub")).unwrap();
    std::fs::write(old.join("sub").join("new.txt"), "new\n").unwrap();
    let before = sh(old, &["status", "--porcelain"]);

    let second = local(&repo, data.join("worktrees").join("2"), "aurora/T-1-run2");
    let made = git().prepare_continuing(&second, old, LIMIT).await.unwrap();
    let new = &second.path;
    assert_eq!(sh(new, &["rev-parse", "HEAD"]), committed);
    assert_eq!(
        sh(new, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "aurora/T-1-run2"
    );
    // Line endings follow the platform's git settings, so compare the words.
    let words = |p: PathBuf| std::fs::read_to_string(p).unwrap().trim().to_string();
    assert_eq!(words(new.join("README.md")), "edited");
    assert_eq!(words(new.join("done.txt")), "done");
    assert_eq!(words(new.join("sub").join("new.txt")), "new");
    assert_eq!(made.base.as_str(), committed);
    // The earlier copy is only read.
    assert_eq!(sh(old, &["status", "--porcelain"]), before);
    assert_eq!(
        sh(old, &["rev-parse", "--abbrev-ref", "HEAD"]),
        "aurora/T-1-run1"
    );
}

#[tokio::test]
async fn continuing_from_a_missing_copy_fails_and_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let repo = make_repo(&dir.path().join("repo"));
    let data = canonical(dir.path()).unwrap();
    let request = local(&repo, data.join("worktrees").join("2"), "aurora/T-1-run2");
    let gone = data.join("worktrees").join("1");
    let why = git()
        .prepare_continuing(&request, &gone, LIMIT)
        .await
        .unwrap_err();
    assert!(why.message.contains("does not exist"), "{why}");
    assert!(!request.path.exists());
    assert!(
        sh(&repo, &["branch", "--list", "aurora/T-1-run2"])
            .trim()
            .is_empty()
    );
}
