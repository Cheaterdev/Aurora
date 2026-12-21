//! Anchors followed through real diffs between two commits of a repository in
//! a temporary folder (they need `git` on `PATH`).

use std::path::Path;
use std::process::Command;

use aurora_store::changes::Revision;
use aurora_store::review_comments::{Anchor, Side};

use super::{Outdated, Placement, carry, follow};
use crate::gitwork::diff::{ChangeDiff, diff};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("git is required for these tests: {err}"));
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "--allow-empty", "-m", message]);
    git(dir, &["rev-parse", "HEAD"])
}

fn lines(n: usize) -> String {
    (1..=n).map(|i| format!("line {i}\n")).collect()
}

/// A repository whose first commit holds `a.txt` (ten numbered lines) and
/// `b.txt`, then the commit `change` makes. Returns the diff between them.
async fn revisions(change: impl FnOnce(&Path)) -> ChangeDiff {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    git(&repo, &["config", "core.autocrlf", "false"]);
    std::fs::write(repo.join("a.txt"), lines(10)).unwrap();
    std::fs::write(repo.join("b.txt"), "other\n").unwrap();
    let first = commit(&repo, "first");
    change(&repo);
    let second = commit(&repo, "second");
    let repo = aurora_exec::git::canonical(&repo).unwrap();
    let to = Revision {
        id: 2,
        revision: second,
        run_id: 1,
        created: 0,
        files_changed: 1,
        files: Vec::new(),
        files_cut: false,
        subject: None,
        base: None,
        remote: false,
    };
    diff(&repo.to_string_lossy(), &first, &first, &to)
        .await
        .unwrap()
}

fn at(path: &str, line: i64) -> Anchor {
    Anchor {
        path: path.to_string(),
        side: Side::New,
        line,
    }
}

fn carried(path: &str, line: i64) -> Placement {
    Placement::Carried {
        anchor: at(path, line),
    }
}

#[tokio::test]
async fn a_line_moved_by_lines_added_above_carries_to_its_new_number() {
    let diff = revisions(|repo| {
        let text = format!("new 1\nnew 2\n{}", lines(10));
        std::fs::write(repo.join("a.txt"), text).unwrap();
    })
    .await;
    assert_eq!(carry(&diff, &at("a.txt", 7), true), carried("a.txt", 9));
    assert_eq!(carry(&diff, &at("a.txt", 1), true), carried("a.txt", 3));
    // A file the newer revision did not touch keeps its lines.
    assert_eq!(carry(&diff, &at("b.txt", 1), true), carried("b.txt", 1));
}

#[tokio::test]
async fn a_changed_line_is_outdated_and_its_neighbours_carry_over() {
    let diff = revisions(|repo| {
        let text = lines(10).replace("line 5\n", "line five\n");
        std::fs::write(repo.join("a.txt"), text).unwrap();
    })
    .await;
    let outdated = Placement::Outdated {
        why: Outdated::Changed,
    };
    assert_eq!(carry(&diff, &at("a.txt", 5), true), outdated);
    assert_eq!(carry(&diff, &at("a.txt", 4), true), carried("a.txt", 4));
    assert_eq!(carry(&diff, &at("a.txt", 6), true), carried("a.txt", 6));
}

#[tokio::test]
async fn a_deleted_line_is_outdated_and_later_lines_move_up() {
    let diff = revisions(|repo| {
        let text = lines(10).replace("line 3\n", "");
        std::fs::write(repo.join("a.txt"), text).unwrap();
    })
    .await;
    let outdated = Placement::Outdated {
        why: Outdated::Changed,
    };
    assert_eq!(carry(&diff, &at("a.txt", 3), true), outdated);
    assert_eq!(carry(&diff, &at("a.txt", 2), true), carried("a.txt", 2));
    assert_eq!(carry(&diff, &at("a.txt", 10), true), carried("a.txt", 9));
}

#[tokio::test]
async fn a_deleted_file_makes_its_lines_outdated() {
    let diff = revisions(|repo| std::fs::remove_file(repo.join("a.txt")).unwrap()).await;
    let outdated = Placement::Outdated {
        why: Outdated::Deleted,
    };
    assert_eq!(carry(&diff, &at("a.txt", 2), true), outdated);
}

#[tokio::test]
async fn a_renamed_file_carries_its_lines_to_the_new_path() {
    let diff = revisions(|repo| {
        std::fs::remove_file(repo.join("a.txt")).unwrap();
        let text = lines(10).replace("line 9\n", "line nine\n");
        std::fs::write(repo.join("moved.txt"), text).unwrap();
    })
    .await;
    assert_eq!(carry(&diff, &at("a.txt", 2), true), carried("moved.txt", 2));
    assert_eq!(
        carry(&diff, &at("a.txt", 9), true),
        Placement::Outdated {
            why: Outdated::Changed
        }
    );
}

#[tokio::test]
async fn a_huge_diff_marks_the_file_outdated_with_a_note() {
    let diff = revisions(|repo| {
        let big: String = (1..=20_000)
            .map(|i| format!("a much longer replacement line number {i}\n"))
            .collect();
        std::fs::write(repo.join("a.txt"), big).unwrap();
    })
    .await;
    assert!(diff.truncated);
    assert_eq!(
        carry(&diff, &at("a.txt", 2), true),
        Placement::Outdated {
            why: Outdated::TooLarge
        }
    );
    assert_eq!(carry(&diff, &at("b.txt", 1), true), carried("b.txt", 1));
}

#[tokio::test]
async fn a_removed_line_carries_only_on_the_same_base_and_an_untouched_file() {
    let diff = revisions(|repo| std::fs::write(repo.join("b.txt"), "changed\n").unwrap()).await;
    let removed = Anchor {
        path: "a.txt".to_string(),
        side: Side::Old,
        line: 4,
    };
    assert_eq!(
        carry(&diff, &removed, true),
        Placement::Carried {
            anchor: removed.clone()
        }
    );
    let moved = Placement::Outdated {
        why: Outdated::BaseMoved,
    };
    assert_eq!(carry(&diff, &removed, false), moved);
    let in_b = Anchor {
        path: "b.txt".to_string(),
        ..removed
    };
    assert_eq!(carry(&diff, &in_b, true), moved);
}

#[test]
fn hunks_that_only_add_or_only_remove_shift_the_lines_after_them() {
    let added = "@@ -3,0 +4,2 @@\n+x\n+y\n";
    assert_eq!(follow(added, 3), Some(3));
    assert_eq!(follow(added, 4), Some(6));
    let removed = "@@ -4,2 +3,0 @@\n-x\n-y\n";
    assert_eq!(follow(removed, 3), Some(3));
    assert_eq!(follow(removed, 4), None);
    assert_eq!(follow(removed, 6), Some(4));
}
