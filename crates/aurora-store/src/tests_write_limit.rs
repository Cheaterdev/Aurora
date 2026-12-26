//! A context's runs may change only its paths: what counts as outside, what
//! that blocks, and who may allow it.

use crate::agents::{self, NewAgent};
use crate::auth::{Principal, Role, Scope};
use crate::gates::{self, Operation, Subject};
use crate::issues::IssuePatch;
use crate::outcome::RepoEvidence;
use crate::project_contexts::{self, ContextInput};
use crate::projects::Rejection;
use crate::reviews::{self, Verdict};
use crate::runs::{
    NewRun, Outcome, RunReason, RunStatus, WorktreeEnd, WorktreeState, create_run, finish_run,
};
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::{projects, test_actor};
use crate::write_limit::{self, PathLimit};
use crate::{Store, StoreError, inbox};

fn owner() -> Principal {
    Principal {
        user_id: crate::tests_support::TEST_USER_ID,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

struct World {
    store: Store,
    _dir: tempfile::TempDir,
    agent: i64,
    agent_user: i64,
}

/// TRK with task 1 in context `store`, which owns `crates/store` and is
/// limited to it; `docs` is shared.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (agent, agent_user) = store
        .write(|tx| {
            let actor = test_actor(tx);
            projects::create_project(tx, 1, "TRK", "TRK", None)?;
            projects::create_issue_type(tx, 1, "TRK", "Task")?;
            issues::create_issue(
                tx,
                1,
                "TRK",
                NewIssue {
                    title: "one".into(),
                    ..Default::default()
                },
            )?;
            let input = ContextInput {
                name: "store".into(),
                paths: Some(vec!["crates/store".into()]),
                ..ContextInput::default()
            };
            let context = project_contexts::save(tx, 1, &owner(), "TRK", None, input)?;
            assert!(context.limit_paths, "on for a new context with paths");
            write_limit::set_shared_paths(tx, 1, &owner(), "TRK", &["docs".into()])?;
            let patch = IssuePatch {
                context_id: Some(Some(context.id)),
                ..Default::default()
            };
            crate::issues::update_issue(tx, 1, &owner(), "TRK", 1, patch)?;
            let agent = agents::create_agent(
                tx,
                1,
                &actor,
                NewAgent {
                    name: Some("builder".into()),
                    command: "stub".into(),
                    projects: vec!["TRK".into()],
                    ..NewAgent::default()
                },
            )?;
            Ok((agent.id, agent.user_id))
        })
        .await
        .unwrap();
    World {
        _dir: dir,
        store,
        agent,
        agent_user,
    }
}

/// A run of task 1 that commits `head` changing `files`; its id.
async fn run(w: &World, now: i64, head: &str, files: &[&str]) -> i64 {
    run_listing(w, now, head, files, false).await
}

/// [`run`], saying whether the list of files is incomplete.
async fn run_listing(w: &World, now: i64, head: &str, files: &[&str], cut: bool) -> i64 {
    let agent = w.agent;
    let head = head.to_string();
    let files: Vec<String> = files.iter().map(|f| f.to_string()).collect();
    w.store
        .write(move |tx| {
            let new = NewRun {
                agent_id: agent,
                project: "TRK".into(),
                number: 1,
                reason: RunReason::Manual,
                trigger_event_id: None,
                comment_id: None,
                message: None,
                template_source: None,
                template_id: None,
                edited: false,
                boot_id: "boot".into(),
                failed: None,
                worktree_root: None,
                limits: None,
                base_branch: None,
            };
            let id = create_run(tx, now, None, new)?.run.id;
            tx.execute(
                "UPDATE run SET worktree_state = 'created', branch = 'work' WHERE id = ?1",
                [id],
            )?;
            let mut end = WorktreeEnd::none("done").with_files(files, cut);
            end.state = WorktreeState::Removed;
            end.has_changes = true;
            end.ahead = 1;
            end.changed_files = 1;
            let end = end.with_evidence(RepoEvidence {
                head,
                head_moved: true,
                ..Default::default()
            });
            let mut outcome = Outcome::new(RunStatus::Succeeded);
            outcome.worktree = Some(end);
            finish_run(tx, now, None, id, outcome)?;
            Ok(id)
        })
        .await
        .unwrap()
}

async fn outside(w: &World, run_id: i64) -> Vec<String> {
    w.store
        .read(move |c| {
            let revision: i64 = c.query_row(
                "SELECT id FROM change_revision WHERE run_id = ?1",
                [run_id],
                |r| r.get(0),
            )?;
            Ok(write_limit::of_revision(c, revision)?.map_or_else(Vec::new, |o| o.files))
        })
        .await
        .unwrap()
}

async fn blocked(w: &World) -> Vec<String> {
    w.store
        .read(|c| {
            let change_id = crate::changes::for_issue(c, "TRK", 1)?.expect("change").id;
            let subject = Subject::Change {
                project_id: 1,
                change_id,
            };
            Ok(
                gates::evaluate_with(&[&PathLimit], c, Operation::Integrate, subject)?
                    .blocks
                    .into_iter()
                    .map(|b| b.block.reason)
                    .collect(),
            )
        })
        .await
        .unwrap()
}

async fn approve(w: &World) -> Result<(), StoreError> {
    w.store
        .write(|tx| {
            let review = reviews::open(tx, 20, &owner(), "TRK", 1, None)?;
            reviews::decide(
                tx,
                20,
                &owner(),
                "TRK",
                1,
                review.id,
                Verdict::Approve,
                None,
            )?;
            Ok(())
        })
        .await
}

async fn allow(w: &World, actor: Principal) -> Result<bool, StoreError> {
    w.store
        .write(move |tx| write_limit::override_paths(tx, 30, &actor, "TRK", 1, "needed"))
        .await
}

async fn in_inbox(w: &World) -> Option<String> {
    w.store
        .read(|c| inbox::items(c, 100, None, None))
        .await
        .unwrap()
        .into_iter()
        .flat_map(|item| item.signals)
        .find(|s| s.kind == inbox::Kind::OutsidePaths)
        .map(|s| s.reason)
}

#[tokio::test]
async fn files_inside_the_paths_and_the_shared_ones_pass() {
    let w = world().await;
    let id = run(&w, 10, "a1", &["crates/store/src/lib.rs", "docs/api.md"]).await;
    assert!(outside(&w, id).await.is_empty());
    assert!(blocked(&w).await.is_empty());
    assert!(in_inbox(&w).await.is_none());
    approve(&w).await.unwrap();
}

#[tokio::test]
async fn a_file_outside_blocks_approval_and_integration_and_stays_with_later_revisions() {
    let w = world().await;
    // `crates/storex` is next to the context's folder, not in it.
    let id = run(&w, 10, "a1", &["crates/store/a.rs", "crates/storex/b.rs"]).await;
    assert_eq!(outside(&w, id).await, ["crates/storex/b.rs"]);
    assert!(blocked(&w).await[0].contains("crates/storex/b.rs"));
    let reason = in_inbox(&w).await.expect("in the inbox");
    assert!(reason.contains("crates/storex/b.rs"), "{reason}");
    let refused = approve(&w).await.unwrap_err();
    assert!(
        refused.to_string().contains("crates/storex/b.rs"),
        "{refused}"
    );

    let next = run(&w, 40, "a2", &["crates/store/c.rs"]).await;
    assert_eq!(outside(&w, next).await, ["crates/storex/b.rs"]);
    assert!(!blocked(&w).await.is_empty());
}

#[tokio::test]
async fn commits_with_an_unread_file_list_wait_for_the_owner() {
    let w = world().await;
    run_listing(&w, 10, "a1", &[], true).await;
    assert!(blocked(&w).await[0].contains("incomplete"));
    let reason = in_inbox(&w).await.expect("in the inbox");
    assert!(reason.contains("incomplete"), "{reason}");
    let refused = approve(&w).await.unwrap_err();
    assert!(refused.to_string().contains("incomplete"), "{refused}");

    assert!(allow(&w, owner()).await.unwrap());
    assert!(blocked(&w).await.is_empty());
    approve(&w).await.unwrap();
}

#[tokio::test]
async fn a_rename_counts_at_its_old_and_new_path() {
    let w = world().await;
    // A run lists both ends of a rename.
    let id = run(&w, 10, "a1", &["app/old.rs", "crates/store/new.rs"]).await;
    assert_eq!(outside(&w, id).await, ["app/old.rs"]);
}

#[tokio::test]
async fn the_owner_allows_one_revision_and_an_agent_cannot() {
    let w = world().await;
    run(&w, 10, "a1", &["app/x.rs"]).await;
    let agent = Principal {
        user_id: w.agent_user,
        role: Role::Agent,
        scope: Scope::Write,
    };
    assert!(matches!(
        allow(&w, agent).await.unwrap_err(),
        StoreError::Rejected(Rejection::Forbidden(_))
    ));
    assert!(!blocked(&w).await.is_empty());

    assert!(allow(&w, owner()).await.unwrap());
    assert!(
        !allow(&w, owner()).await.unwrap(),
        "a repeat writes nothing"
    );
    assert!(blocked(&w).await.is_empty());
    assert!(in_inbox(&w).await.is_none());
    approve(&w).await.unwrap();

    run(&w, 40, "a2", &["crates/store/c.rs"]).await;
    assert!(
        !blocked(&w).await.is_empty(),
        "a new revision, a new decision"
    );
}

#[tokio::test]
async fn an_agent_cannot_leave_a_limiting_context() {
    let w = world().await;
    let agent = Principal {
        user_id: w.agent_user,
        role: Role::Agent,
        scope: Scope::Write,
    };
    let refused = w
        .store
        .write(move |tx| {
            let patch = IssuePatch {
                context_id: Some(None),
                ..Default::default()
            };
            crate::issues::update_issue(tx, 2, &agent, "TRK", 1, patch)?;
            Ok(())
        })
        .await;
    assert!(matches!(
        refused.unwrap_err(),
        StoreError::Rejected(Rejection::Forbidden(_))
    ));
}

#[tokio::test]
async fn a_run_keeps_the_limit_it_started_with_and_is_told_it() {
    let w = world().await;
    let id = run(&w, 10, "a1", &["crates/store/a.rs"]).await;
    w.store
        .write(|tx| write_limit::set_shared_paths(tx, 11, &owner(), "TRK", &[]))
        .await
        .unwrap();
    let agent = w.agent;
    let (kept, told) = w
        .store
        .read(move |c| {
            let kept = write_limit::of_run(c, id)?.expect("limited");
            let request = crate::prompt::PromptRequest {
                agent_id: agent,
                project: "TRK",
                number: 1,
                trigger: crate::prompt::TriggerCtx::new(crate::prompt::TriggerKind::Manual),
                workdir: None,
                branch: None,
                run_id: Some(id),
                public_url: None,
                override_template: Some("hello"),
            };
            Ok((kept, crate::prompt::render_prompt(c, 12, &request)?.text))
        })
        .await
        .unwrap();
    assert_eq!(kept.shared, ["docs"]);
    assert!(
        told.contains("change only these paths: crates/store"),
        "{told}"
    );
    assert!(
        told.contains("Shared paths, which you may change too: docs"),
        "{told}"
    );
}

/// The first message of a run of task 1 that uses the context, told `mark`
/// when it resumes.
async fn message(w: &World, resumed: bool, mark: Option<String>) -> crate::prompt::Rendered {
    let agent = w.agent;
    w.store
        .read(move |c| {
            let request = crate::prompt::PromptRequest {
                agent_id: agent,
                project: "TRK",
                number: 1,
                trigger: crate::prompt::TriggerCtx::new(crate::prompt::TriggerKind::Manual),
                workdir: None,
                branch: None,
                run_id: None,
                public_url: None,
                override_template: None,
            };
            let layer = crate::prompt::ContextLayer {
                name: "store".into(),
                resumed,
                instructions: None,
                standing_sent: mark,
            };
            crate::prompt::render_prompt_with(c, 12, &request, Some(&layer))
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_resumed_session_is_told_the_standing_part_again_only_when_it_changed() {
    let w = world().await;
    let fresh = message(&w, false, None).await;
    for part in [
        "## Your area",
        "Its folders: crates/store",
        "## How to work",
        "## What you may change",
    ] {
        assert!(fresh.text.contains(part), "{part}: {}", fresh.text);
    }
    assert_eq!(
        fresh.text.matches("crates/store").count(),
        1,
        "{}",
        fresh.text
    );

    let again = message(&w, true, fresh.standing.clone()).await;
    for part in ["## Your area", "## How to work", "crates/store"] {
        assert!(!again.text.contains(part), "{part}: {}", again.text);
    }
    assert!(again.text.contains("## The task"));
    assert!(again.text.contains("## What you may change"));
    assert_eq!(again.standing, fresh.standing);

    w.store
        .write(|tx| {
            projects::update_project(
                tx,
                20,
                &test_actor(tx),
                "TRK",
                projects::ProjectPatch {
                    rules: Some(Some("Be kind.".into())),
                    ..Default::default()
                },
            )
        })
        .await
        .unwrap();
    let changed = message(&w, true, fresh.standing.clone()).await;
    assert!(changed.text.contains("## Project rules\nBe kind."));
    assert!(changed.text.contains("## How to work"));
    assert_ne!(changed.standing, fresh.standing);
}

#[tokio::test]
async fn a_context_with_hundreds_of_paths_gives_a_short_message() {
    let w = world().await;
    let short = message(&w, false, None).await.chars;
    w.store
        .write(|tx| {
            let id = project_contexts::list(tx, "TRK")?[0].id;
            let paths: Vec<String> = (0..300)
                .map(|n| format!("crates/part{:02}/src/file{n}.rs", n % 40))
                .collect();
            // More than can be saved now, as a data file from before may hold.
            tx.execute(
                "UPDATE project_context SET paths = ?1, owns = 'all calculations' WHERE id = ?2",
                rusqlite::params![serde_json::to_string(&paths)?, id],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let long = message(&w, false, None).await;
    assert!(long.text.contains("It owns: all calculations"));
    assert!(
        long.text.contains("30 more folders, 300 paths in all"),
        "{}",
        long.text
    );
    assert!(!long.text.contains(".rs"), "{}", long.text);
    assert!(long.chars < short + 700, "{} {short}", long.chars);
}
