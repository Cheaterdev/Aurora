//! Integrating a task's change end to end: the store's request around the git
//! provider on real repositories in temporary folders (they need `git` on
//! `PATH`), the same through a test double, and a kill after the branch
//! moved.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use aurora_exec::vcs::{
    Changes, Conflict, ConflictKind, Diff, ErrorKind, Integration, PrepareRequest, Prepared,
    Provider, ProviderError, RevisionId, Source,
};
use aurora_store::Store;
use aurora_store::agents::{self, NewAgent};
use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::changes::{self, ChangeState};
use aurora_store::events::{self, EventFilter};
use aurora_store::integration::{self, AttemptState};
use aurora_store::issues::{self, NewIssue};
use aurora_store::outcome::RepoEvidence;
use aurora_store::projects::{self, ProjectPatch};
use aurora_store::runs::{self, NewRun, Outcome as RunOutcome, RunReason, RunStatus, WorktreeEnd};

use super::{Answer, integrate};
use crate::gitwork::Git;

const LIMIT: Duration = Duration::from_secs(60);
const REQUEST: &str = "integrate-0001";

fn owner() -> Principal {
    Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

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

fn commit(dir: &Path, file: &str, text: &str) -> String {
    std::fs::write(dir.join(file), text).unwrap();
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", file]);
    git(dir, &["rev-parse", "HEAD"])
}

/// A repository whose run branch has one commit on `a.txt` (or on
/// `README.md` with `clash`, while `main` changes it too); its main working
/// tree is detached, so `main` is checked out nowhere. Returns the folder
/// and the run's commit.
fn repository(dir: &Path, clash: bool) -> (PathBuf, String) {
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["config", "user.name", "Test"]);
    git(&repo, &["config", "user.email", "test@example.com"]);
    git(&repo, &["config", "commit.gpgsign", "false"]);
    commit(&repo, "README.md", "hello\n");
    git(&repo, &["checkout", "-q", "-b", "aurora/AA-1-run1"]);
    let work = if clash {
        commit(&repo, "README.md", "the run says\n")
    } else {
        commit(&repo, "a.txt", "a\n")
    };
    git(&repo, &["checkout", "-q", "main"]);
    if clash {
        commit(&repo, "README.md", "main says\n");
    }
    git(&repo, &["checkout", "-q", "--detach"]);
    (aurora_exec::git::canonical(&repo).unwrap(), work)
}

fn tip(repo: &Path) -> String {
    git(repo, &["rev-parse", "refs/heads/main"])
}

/// A store with project AA on `repo` (base branch `main`), issue 1 and a
/// finished run whose change has the revision `work`.
async fn store_with_change(path: &Path, repo: &Path, work: String, allow: bool) -> Store {
    let store = Store::open(path).unwrap();
    let repo = repo.display().to_string();
    let root = path.parent().unwrap().display().to_string();
    let run_id = store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner')",
                [],
            )?;
            let owner = owner();
            projects::create_project(tx, 1, &owner, "AA", "Tracker", None)?;
            projects::create_issue_type(tx, 1, &owner, "AA", "Task")?;
            issues::create_issue(
                tx,
                2,
                &owner,
                "AA",
                NewIssue {
                    title: "work".into(),
                    ..NewIssue::default()
                },
            )?;
            let agent = agents::create_agent(
                tx,
                3,
                &owner,
                NewAgent {
                    name: Some("bot".into()),
                    command: "x".into(),
                    projects: vec!["AA".into()],
                    ..NewAgent::default()
                },
            )?;
            projects::update_project(
                tx,
                4,
                &owner,
                "AA",
                ProjectPatch {
                    repo_path: Some(Some(repo)),
                    base_branch: Some(Some("main".into())),
                    ..ProjectPatch::default()
                },
            )?;
            if allow {
                integration::set_allowed(tx, 5, &owner, "AA", true)?;
                aurora_store::review_gate::set_required(tx, 5, &owner, "AA", false)?;
            }
            let run = runs::create_run(
                tx,
                10,
                None,
                NewRun {
                    agent_id: agent.id,
                    project: "AA".into(),
                    number: 1,
                    reason: RunReason::Manual,
                    trigger_event_id: None,
                    message: Some("hello".into()),
                    template_source: Some("inline".into()),
                    template_id: None,
                    edited: true,
                    boot_id: "boot-1".into(),
                    failed: None,
                    worktree_root: Some(root),
                    base_branch: None,
                    comment_id: None,
                    limits: None,
                },
            )?;
            Ok(run.run.id)
        })
        .await
        .unwrap();
    store
        .write(move |tx| runs::mark_running(tx, 11, run_id, 5))
        .await
        .unwrap();
    store
        .write(move |tx| {
            let mut outcome = RunOutcome::new(RunStatus::Succeeded);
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
            runs::finish_run(tx, 12, None, run_id, outcome)
        })
        .await
        .unwrap();
    store
}

async fn run<P: Provider>(store: &Store, provider: &P) -> Answer {
    integrate(store, provider, owner(), "AA", 1, REQUEST, LIMIT)
        .await
        .unwrap()
}

fn recorded(answer: Answer) -> integration::Attempt {
    match answer {
        Answer::Recorded(attempt) => attempt,
        Answer::Blocked(blocks) => panic!("blocked: {blocks:?}"),
    }
}

async fn state(store: &Store) -> ChangeState {
    store
        .read(|c| changes::for_issue(c, "AA", 1))
        .await
        .unwrap()
        .unwrap()
        .state
}

async fn integrated_events(store: &Store) -> usize {
    store
        .read(|c| {
            events::read_events(
                c,
                0,
                Some(500),
                &EventFilter {
                    kind_prefix: Some("change.integrated".into()),
                    ..EventFilter::default()
                },
            )
        })
        .await
        .unwrap()
        .len()
}

#[tokio::test]
async fn a_clean_change_is_integrated_once_and_a_repeat_answers_the_same() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, work) = repository(dir.path(), false);
    let store = store_with_change(&dir.path().join("test.db"), &repo, work.clone(), true).await;

    let done = recorded(run(&store, &Git::system()).await);
    assert_eq!(done.state, AttemptState::Integrated, "{done:?}");
    assert_eq!(done.result.as_deref(), Some(work.as_str()));
    assert_eq!(tip(&repo), work, "main moved forward to the run's commit");
    assert_eq!(state(&store).await, ChangeState::Integrated);
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");

    let again = recorded(run(&store, &Git::system()).await);
    assert_eq!(again, done);
    assert_eq!(integrated_events(&store).await, 1);
}

#[tokio::test]
async fn a_conflict_merges_nothing_and_records_the_files() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, work) = repository(dir.path(), true);
    let before = tip(&repo);
    let store = store_with_change(&dir.path().join("test.db"), &repo, work, true).await;

    let stopped = recorded(run(&store, &Git::system()).await);
    assert_eq!(stopped.state, AttemptState::Conflict, "{stopped:?}");
    assert_eq!(stopped.files, ["README.md"]);
    assert_eq!(tip(&repo), before, "nothing merged");
    assert_eq!(state(&store).await, ChangeState::Open);
    assert_eq!(git(&repo, &["status", "--porcelain"]), "");
}

#[tokio::test]
async fn a_checked_out_base_branch_is_refused_and_the_same_request_works_once_it_is_not() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, work) = repository(dir.path(), false);
    git(&repo, &["checkout", "-q", "main"]);
    let before = tip(&repo);
    let store = store_with_change(&dir.path().join("test.db"), &repo, work.clone(), true).await;

    let refused = recorded(run(&store, &Git::system()).await);
    assert_eq!(refused.state, AttemptState::Failed, "{refused:?}");
    let message = refused.message.unwrap();
    assert!(message.contains("checked out"), "{message}");
    assert!(
        !message.contains(&repo.display().to_string()),
        "the folder is scrubbed: {message}"
    );
    assert_eq!(tip(&repo), before);
    assert!(
        !repo.join("a.txt").exists(),
        "the working tree is untouched"
    );
    assert_eq!(state(&store).await, ChangeState::Open);

    git(&repo, &["checkout", "-q", "--detach"]);
    let done = recorded(run(&store, &Git::system()).await);
    assert_eq!(done.id, refused.id, "the same attempt");
    assert_eq!(done.state, AttemptState::Integrated);
    assert_eq!(tip(&repo), work);
}

#[tokio::test]
async fn with_the_setting_off_the_gate_blocks_and_nothing_changes() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, work) = repository(dir.path(), false);
    let before = tip(&repo);
    let store = store_with_change(&dir.path().join("test.db"), &repo, work, false).await;

    let Answer::Blocked(blocks) = run(&store, &Git::system()).await else {
        panic!("expected a block");
    };
    assert_eq!(blocks[0].gate, "integration_setting");
    assert_eq!(tip(&repo), before);
    assert_eq!(state(&store).await, ChangeState::Open);
    let why = store
        .read(|c| aurora_store::why_blocked::for_issue(c, "AA", 1))
        .await
        .unwrap();
    assert_eq!(why.blocks.len(), 2, "the setting, and no review yet");
}

/// A provider that holds one branch in memory: it moves once by itself
/// (so the first join is stale), and conflicts when told to.
struct Double {
    branch: Mutex<String>,
    conflict: bool,
    calls: Mutex<Vec<String>>,
}

impl Double {
    fn new(conflict: bool) -> Double {
        Double {
            branch: Mutex::new("a".repeat(40)),
            conflict,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn call(&self, what: &str) {
        self.calls.lock().unwrap().push(what.to_string());
    }
}

fn unused() -> ProviderError {
    ProviderError::new(ErrorKind::Unsupported, "not used here")
}

impl Provider for Double {
    async fn check_repository(&self, _: &str, _: Duration) -> Result<PathBuf, ProviderError> {
        Err(unused())
    }

    async fn check_base(&self, _: &Path, _: &str, _: Duration) -> Result<(), ProviderError> {
        Err(unused())
    }

    async fn prepare(&self, _: &PrepareRequest, _: Duration) -> Result<Prepared, ProviderError> {
        Err(unused())
    }

    async fn changes(
        &self,
        _: &Path,
        _: &RevisionId,
        _: Duration,
    ) -> Result<Changes, ProviderError> {
        Err(unused())
    }

    async fn diff(
        &self,
        _: &Path,
        _: &RevisionId,
        _: &RevisionId,
        _: usize,
        _: Duration,
    ) -> Result<Diff, ProviderError> {
        Err(unused())
    }

    async fn fetch(
        &self,
        _: &Source,
        _: Option<&RevisionId>,
        _: Duration,
    ) -> Result<(), ProviderError> {
        Err(unused())
    }

    async fn publish(
        &self,
        _: &Path,
        _: &str,
        _: &RevisionId,
        _: Duration,
    ) -> Result<RevisionId, ProviderError> {
        Err(unused())
    }

    async fn update(
        &self,
        _: &Path,
        _: &RevisionId,
        _: Duration,
    ) -> Result<Integration, ProviderError> {
        Err(unused())
    }

    async fn tip(&self, _: &Path, name: &str, _: Duration) -> Result<RevisionId, ProviderError> {
        self.call(&format!("tip {name}"));
        RevisionId::new(self.branch.lock().unwrap().clone())
    }

    async fn integrate(
        &self,
        _: &Path,
        target: &str,
        expected: &RevisionId,
        revision: &RevisionId,
        _: Duration,
    ) -> Result<Integration, ProviderError> {
        self.call(&format!("integrate {target}"));
        let mut branch = self.branch.lock().unwrap();
        let first = self.calls.lock().unwrap().len() == 2;
        if first {
            // Someone else moved the branch after it was read.
            *branch = "b".repeat(40);
        }
        if expected.as_str() != *branch {
            return Err(ProviderError::new(ErrorKind::Stale, "the branch moved"));
        }
        if self.conflict {
            return Ok(Integration::Conflicts(vec![Conflict::new(
                ConflictKind::BothAdded,
                vec!["new.rs".into()],
            )?]));
        }
        *branch = revision.to_string();
        Ok(Integration::Integrated(revision.clone()))
    }

    async fn conflicts(
        &self,
        _: &Path,
        _: &RevisionId,
        _: &RevisionId,
        _: Duration,
    ) -> Result<Vec<Conflict>, ProviderError> {
        Err(unused())
    }

    async fn release(
        &self,
        _: &Source,
        _: &Path,
        _: &str,
        _: &RevisionId,
        _: Duration,
    ) -> Result<(), ProviderError> {
        Err(unused())
    }
}

#[tokio::test]
async fn the_test_double_shows_a_moved_branch_read_again_and_a_conflict_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let work = "c".repeat(40);
    let store = store_with_change(
        &dir.path().join("test.db"),
        &dir.path().join("nowhere"),
        work.clone(),
        true,
    )
    .await;
    let double = Double::new(false);
    let done = recorded(run(&store, &double).await);
    assert_eq!(done.state, AttemptState::Integrated);
    assert_eq!(done.result.as_deref(), Some(work.as_str()));
    assert_eq!(
        *double.calls.lock().unwrap(),
        ["tip main", "integrate main", "tip main", "integrate main"]
    );

    let dir = tempfile::tempdir().unwrap();
    let store = store_with_change(
        &dir.path().join("test.db"),
        &dir.path().join("nowhere"),
        work,
        true,
    )
    .await;
    let stopped = recorded(run(&store, &Double::new(true)).await);
    assert_eq!(stopped.state, AttemptState::Conflict);
    assert_eq!(stopped.files, ["new.rs"]);
    assert_eq!(state(&store).await, ChangeState::Open);
}

const KILL_DB: &str = "AURORA_INTEGRATE_KILL_DB";
const KILL_HELPER: &str = "gitwork::integrate::tests::kill_helper_integrates_until_killed";

/// Runs only as the child of the crash test below.
#[tokio::test]
async fn kill_helper_integrates_until_killed() {
    let Ok(path) = std::env::var(KILL_DB) else {
        return;
    };
    let store = Store::open(path).unwrap();
    let _ = run(&store, &Git::system()).await;
    // Reaching this line means the failpoint did not fire.
}

#[tokio::test]
async fn a_kill_after_the_branch_moved_is_finished_by_the_same_request_without_a_second_merge() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, work) = repository(dir.path(), false);
    // main moves on too, so integrating makes a merge commit.
    git(&repo, &["checkout", "-q", "main"]);
    commit(&repo, "b.txt", "b\n");
    git(&repo, &["checkout", "-q", "--detach"]);
    let before = tip(&repo);
    let path = dir.path().join("test.db");
    store_with_change(&path, &repo, work.clone(), true)
        .await
        .close()
        .await;

    let status = Command::new(std::env::current_exe().unwrap())
        .args([KILL_HELPER, "--exact", "--test-threads=1", "--nocapture"])
        .env(KILL_DB, &path)
        .env("AURORA_TEST_FAILPOINT", "integration_after_provider")
        .status()
        .unwrap();
    assert!(!status.success(), "child must die abnormally, got {status}");

    // The branch is at the merge (never between), the store as before.
    let merged = tip(&repo);
    assert_ne!(merged, before);
    assert_eq!(
        git(&repo, &["rev-list", "--parents", "-n", "1", &merged]),
        format!("{merged} {before} {work}")
    );
    let store = Store::open(&path).unwrap();
    assert_eq!(state(&store).await, ChangeState::Open);
    let pending = store
        .read(|c| {
            Ok(
                c.query_row("SELECT state FROM change_integration", [], |r| {
                    r.get::<_, String>(0)
                })?,
            )
        })
        .await
        .unwrap();
    assert_eq!(pending, "pending");

    let done = recorded(run(&store, &Git::system()).await);
    assert_eq!(done.state, AttemptState::Integrated);
    assert_eq!(done.result.as_deref(), Some(merged.as_str()));
    assert_eq!(tip(&repo), merged, "no second merge");
    assert_eq!(state(&store).await, ChangeState::Integrated);
    assert_eq!(integrated_events(&store).await, 1);
}

/// Adds a second finished run whose revision is `head`.
async fn add_revision(store: &Store, head: String) {
    let run_id = store
        .write(|tx| {
            Ok(tx.query_row(
                "INSERT INTO run (issue_id, project_id, agent_id, reason, status, boot_id,
                                  created, branch, message, worktree_state, worktree_repo,
                                  worktree_path)
                 SELECT issue_id, project_id, agent_id, reason, 'running', boot_id,
                        20, 'aurora/AA-1-run2', '', 'created', worktree_repo, worktree_path || '2'
                 FROM run ORDER BY id LIMIT 1 RETURNING id",
                [],
                |row| row.get::<_, i64>(0),
            )?)
        })
        .await
        .unwrap();
    store
        .write(move |tx| {
            let mut outcome = RunOutcome::new(RunStatus::Succeeded);
            outcome.worktree = Some(WorktreeEnd::kept(true, 1, 1, None).with_evidence(
                RepoEvidence {
                    head,
                    head_moved: true,
                    commit_count: 1,
                    ..RepoEvidence::default()
                },
            ));
            runs::finish_run(tx, 21, None, run_id, outcome)
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_revision_that_leaves_out_earlier_work_is_not_integrated() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, work) = repository(dir.path(), false);
    let before = tip(&repo);
    git(&repo, &["checkout", "-q", "-b", "aurora/AA-1-run2", "main"]);
    let apart = commit(&repo, "b.txt", "b\n");
    git(&repo, &["checkout", "-q", "--detach", "main"]);
    let store = store_with_change(&dir.path().join("test.db"), &repo, work.clone(), true).await;
    add_revision(&store, apart).await;

    let refused = recorded(run(&store, &Git::system()).await);
    assert_eq!(refused.state, AttemptState::Failed, "{refused:?}");
    let message = refused.message.unwrap();
    assert!(message.contains(&work[..12]), "{message}");
    assert_eq!(tip(&repo), before, "nothing merged");
    assert_eq!(state(&store).await, ChangeState::Open);

    // With the earlier work merged in, the newest revision holds everything.
    git(&repo, &["checkout", "-q", "aurora/AA-1-run2"]);
    git(&repo, &["merge", "-q", "--no-edit", &work]);
    let merged = git(&repo, &["rev-parse", "HEAD"]);
    git(&repo, &["checkout", "-q", "--detach", "main"]);
    add_revision(&store, merged.clone()).await;
    let done = recorded(
        integrate(
            &store,
            &Git::system(),
            owner(),
            "AA",
            1,
            "integrate-0002",
            LIMIT,
        )
        .await
        .unwrap(),
    );
    assert_eq!(done.state, AttemptState::Integrated, "{done:?}");
    assert_eq!(tip(&repo), merged);
}

/// The run's working copy where the store says it is, with ignored build
/// output in it.
fn check_out_copy(dir: &Path, repo: &Path) -> PathBuf {
    let copy = dir.join("worktrees").join("1");
    std::fs::write(repo.join(".git/info/exclude"), "target/\n").unwrap();
    git(
        repo,
        &[
            "worktree",
            "add",
            "-q",
            copy.to_str().unwrap(),
            "aurora/AA-1-run1",
        ],
    );
    std::fs::create_dir_all(copy.join("target")).unwrap();
    std::fs::write(copy.join("target").join("built.bin"), "built").unwrap();
    copy
}

async fn copy_record(store: &Store) -> (String, usize, bool) {
    store
        .read(|c| {
            let state = c.query_row("SELECT worktree_state FROM run WHERE id = 1", [], |r| {
                r.get::<_, String>(0)
            })?;
            let events = c.query_row(
                "SELECT count(*) FROM event WHERE kind = 'run.worktree_removed'",
                [],
                |r| r.get::<_, i64>(0),
            )?;
            let sound = aurora_store::invariants::check(c)
                .get("runs.worktrees")
                .is_some_and(|check| check.ok);
            Ok((state, events as usize, sound))
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn integrating_removes_the_clean_copy_and_its_branch() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, work) = repository(dir.path(), false);
    let copy = check_out_copy(dir.path(), &repo);
    let store = store_with_change(&dir.path().join("test.db"), &repo, work, true).await;

    let done = recorded(run(&store, &Git::system()).await);
    assert_eq!(done.state, AttemptState::Integrated);
    assert!(!copy.exists() && !aurora_exec::vcs::aside_of(&copy).exists());
    assert_eq!(git(&repo, &["branch", "--list", "aurora/*"]), "");
    assert_eq!(copy_record(&store).await, ("removed".into(), 1, true));
}

#[tokio::test]
async fn a_copy_with_extra_files_stays_after_integrating_and_on_request() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, work) = repository(dir.path(), false);
    let copy = check_out_copy(dir.path(), &repo);
    std::fs::write(copy.join("notes.txt"), "only here").unwrap();
    let store = store_with_change(&dir.path().join("test.db"), &repo, work, true).await;

    recorded(run(&store, &Git::system()).await);
    assert!(copy.join("notes.txt").is_file() && copy.join("target").is_dir());
    assert_eq!(copy_record(&store).await, ("kept".into(), 0, true));

    let data = dir.path();
    let report = crate::housekeeping::report(&store, &Git::system(), data)
        .await
        .unwrap();
    let listed = &report.kept_working_copies[0];
    let holds = listed.holds.as_ref().unwrap();
    assert_eq!(holds.files, ["notes.txt"]);
    assert!(!holds.removable && listed.size_bytes.unwrap() > 0);
    let asked = crate::copies::remove_for_owner(&store, &Git::system(), data, 1, 1, None)
        .await
        .unwrap();
    assert!(matches!(asked, Some(crate::copies::Removal::Kept(_))));
    assert!(copy.join("notes.txt").is_file());

    // Without them nothing is only there, and it can go.
    std::fs::remove_file(copy.join("notes.txt")).unwrap();
    let asked = crate::copies::remove_for_owner(&store, &Git::system(), data, 1, 1, None)
        .await
        .unwrap();
    assert_eq!(
        asked,
        Some(crate::copies::Removal::Removed { branch_kept: false })
    );
    assert!(!copy.exists());
    assert_eq!(copy_record(&store).await, ("removed".into(), 1, true));
}

#[tokio::test]
async fn a_kill_during_removal_is_finished_by_the_next_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let (repo, work) = repository(dir.path(), false);
    let copy = check_out_copy(dir.path(), &repo);
    let path = dir.path().join("test.db");
    store_with_change(&path, &repo, work, true)
        .await
        .close()
        .await;

    let status = Command::new(std::env::current_exe().unwrap())
        .args([KILL_HELPER, "--exact", "--test-threads=1", "--nocapture"])
        .env(KILL_DB, &path)
        .env("AURORA_TEST_FAILPOINT", "copy_after_set_aside")
        .status()
        .unwrap();
    assert!(!status.success(), "child must die abnormally, got {status}");
    let aside = aurora_exec::vcs::aside_of(&copy);
    assert!(!copy.exists() && aside.join("target").is_dir());

    let store = Store::open(&path).unwrap();
    assert_eq!(copy_record(&store).await, ("kept".into(), 0, true));
    for _ in 0..2 {
        crate::copies::sweep(&store, &Git::system(), dir.path()).await;
        assert!(!aside.exists());
        assert_eq!(git(&repo, &["branch", "--list", "aurora/*"]), "");
        assert_eq!(copy_record(&store).await, ("removed".into(), 1, true));
    }
}
