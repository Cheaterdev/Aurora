//! A task with a change in a real temporary git repository, for the tests of
//! integrating a change. Needs `git` on `PATH`.

#![allow(dead_code)]

use std::path::{Path, PathBuf};
use std::process::Command;

use aurora_store::Store;
use aurora_store::agents::{self, NewAgent};
use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::outcome::RepoEvidence;
use aurora_store::projects::{self, ProjectPatch};
use aurora_store::runs::{self, NewRun, Outcome, RunReason, RunStatus, WorktreeEnd};

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("git must be installed and on PATH for this test: {err}"));
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit(dir: &Path, file: &str, text: &str) -> String {
    std::fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", file]);
    git(dir, &["rev-parse", "HEAD"])
}

/// A repository in `dir` whose branch `run_branch` has one commit (on
/// `a.txt`, or on `README.md` while `main` changes it too when `clash`);
/// the main working tree is detached, so `main` is checked out nowhere.
/// Returns the folder and the run's commit.
pub fn repository(dir: &Path, run_branch: &str, clash: bool) -> (PathBuf, String) {
    std::fs::create_dir_all(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    git(dir, &["config", "user.name", "Test"]);
    git(dir, &["config", "user.email", "test@example.com"]);
    git(dir, &["config", "commit.gpgsign", "false"]);
    commit(dir, "README.md", "hello\n");
    git(dir, &["checkout", "-q", "-b", run_branch]);
    let work = if clash {
        commit(dir, "README.md", "the run says\n")
    } else {
        commit(dir, "a.txt", "a\n")
    };
    git(dir, &["checkout", "-q", "main"]);
    if clash {
        commit(dir, "README.md", "main says\n");
    }
    git(dir, &["checkout", "-q", "--detach"]);
    (aurora_exec::git::canonical(dir).unwrap(), work)
}

/// The revision `main` points at.
pub fn tip(repo: &Path) -> String {
    git(repo, &["rev-parse", "refs/heads/main"])
}

/// Gives project `key` the repository `repo` (base branch `main`) and adds
/// to its task `number` a change with the revision `work`, made by a run of
/// a new agent `agent` registered for the project; the owner (`owner_id`)
/// does it. The run is made, started and finished in one transaction, so a
/// runner never sees it queued.
pub async fn seed(
    store: &Store,
    owner_id: i64,
    key: &str,
    number: i64,
    agent: &str,
    repo: &Path,
    work: String,
) {
    let owner = Principal {
        user_id: owner_id,
        role: Role::Owner,
        scope: Scope::Write,
    };
    let repo = repo.display().to_string();
    let key = key.to_string();
    let agent = agent.to_string();
    store
        .write(move |tx| {
            let now = aurora_store::now_millis();
            let made = agents::create_agent(
                tx,
                now,
                &owner,
                NewAgent {
                    name: Some(agent),
                    command: "x".into(),
                    projects: vec![key.clone()],
                    ..NewAgent::default()
                },
            )?;
            projects::update_project(
                tx,
                now,
                &owner,
                &key,
                ProjectPatch {
                    repo_path: Some(Some(repo.clone())),
                    base_branch: Some(Some("main".into())),
                    ..ProjectPatch::default()
                },
            )?;
            let run = runs::create_run(
                tx,
                now,
                None,
                NewRun {
                    agent_id: made.id,
                    project: key.clone(),
                    number,
                    reason: RunReason::Manual,
                    trigger_event_id: None,
                    message: Some("hello".into()),
                    template_source: Some("inline".into()),
                    template_id: None,
                    edited: true,
                    boot_id: "boot-1".into(),
                    failed: None,
                    worktree_root: Some(format!("{repo}-worktrees")),
                    base_branch: None,
                    comment_id: None,
                    limits: None,
                },
            )?;
            let run_id = run.run.id;
            runs::mark_running(tx, now, run_id, 5)?;
            let mut outcome = Outcome::new(RunStatus::Succeeded);
            outcome.worktree = Some(
                WorktreeEnd::kept(true, 1, 1, None)
                    .with_files(vec!["a.txt".into()], false)
                    .with_evidence(RepoEvidence {
                        head: work.clone(),
                        head_moved: true,
                        commit_count: 1,
                        last_commit: Some(work),
                        last_subject: Some("work".into()),
                        ..RepoEvidence::default()
                    }),
            );
            runs::finish_run(tx, now, None, run_id, outcome)?;
            Ok(())
        })
        .await
        .unwrap();
}
