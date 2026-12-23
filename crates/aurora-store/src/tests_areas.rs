//! Areas: overlap rules, the hold in the run queue, the override, the
//! declared-versus-actual comparison and the plan the coordinator is told.

use crate::agents::{self, NewAgent};
use crate::areas::{self, CheckState, any_overlap, check, normalize, overlaps};
use crate::auth::{Principal, Role, Scope};
use crate::invariants;
use crate::issues::IssuePatch;
use crate::project_contexts::{self, ContextInput};
use crate::projects::{ProjectPatch, Rejection, StateType};
use crate::prompt::{PromptRequest, TriggerCtx, TriggerKind, render_prompt};
use crate::runs::{
    self, Limits, NewRun, Outcome, RunReason, RunStatus, WorktreeEnd, create_run, finish_run,
    get_run, queue_view, schedule,
};
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::{projects, test_actor};
use crate::{Store, StoreError};

fn s(text: &str) -> String {
    text.to_string()
}

fn owner() -> Principal {
    Principal {
        user_id: crate::tests_support::TEST_USER_ID,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

#[test]
fn a_folder_contains_its_files_and_nothing_next_to_it() {
    assert!(overlaps(
        "crates/aurora-store",
        "crates/aurora-store/src/runs.rs"
    ));
    assert!(overlaps(
        "crates/aurora-store/src/runs.rs",
        "crates/aurora-store"
    ));
    assert!(overlaps("crates/a/b", "crates/a"));
    assert!(
        !overlaps("crates/a", "crates/ab/x.rs"),
        "whole components, not prefixes of text"
    );
}

#[test]
fn equal_areas_overlap_and_disjoint_areas_do_not() {
    assert!(overlaps("docs/api.md", "docs/api.md"));
    assert!(overlaps("@store", "@store"));
    assert!(!overlaps("docs", "crates"));
    assert!(!overlaps("docs/api.md", "docs/agents.md"));
    assert!(any_overlap(&[s("docs"), s("crates/a")], &[s("crates/a/x")]));
    assert!(!any_overlap(&[s("docs")], &[s("crates")]));
    assert!(!any_overlap(&[], &[s("crates")]));
}

#[test]
fn the_whole_repository_overlaps_every_path_and_a_name_overlaps_only_itself() {
    assert!(overlaps(".", "crates/a/x.rs"));
    assert!(overlaps("docs", "."));
    assert!(!overlaps("@store", "crates/aurora-store"));
    assert!(!overlaps("@store", "."));
    assert!(!overlaps("@store", "@docs"));
}

#[test]
fn areas_are_normalised_and_bad_ones_refused() {
    assert_eq!(normalize("./crates\\a//b/").unwrap(), "crates/a/b");
    assert_eq!(normalize("/").unwrap(), ".");
    assert_eq!(normalize("  .  ").unwrap(), ".");
    assert_eq!(normalize("@Store").unwrap(), "@store");
    for bad in ["", "   ", "../x", "a/../b", "@", "@a b", "C:/x", "a\u{0}b"] {
        assert!(normalize(bad).is_err(), "{bad:?}");
    }
    assert!(normalize(&"x".repeat(301)).is_err());
}

#[test]
fn declared_areas_are_compared_with_the_files_that_changed() {
    let declared = [s("crates/a"), s("docs/api.md")];
    let ok = check(&declared, &[s("crates/a/x.rs"), s("docs/api.md")]);
    assert_eq!((ok.state, ok.outside.len()), (CheckState::Match, 0));
    let bad = check(&declared, &[s("crates/a/x.rs"), s("crates/b/y.rs")]);
    assert_eq!(bad.state, CheckState::Mismatch);
    assert_eq!(bad.outside, ["crates/b/y.rs"]);
    // Nothing is declared, or a name stands for paths Aurora does not know.
    assert_eq!(check(&[], &[s("x")]).state, CheckState::Unchecked);
    assert_eq!(
        check(&[s("@store")], &[s("x")]).state,
        CheckState::Unchecked
    );
}

struct World {
    _dir: tempfile::TempDir,
    store: Store,
    builder: i64,
    coordinator: i64,
}

fn repo(name: &str) -> String {
    std::env::temp_dir()
        .join(format!("aurora-tests-areas-{name}"))
        .display()
        .to_string()
}

/// TRK (repository `one`) with issues 1-6 in the first unstarted column and
/// OTH (repository `two`) with issue 1. Agents `builder` (multi) and
/// `coordinator` (single context), both allowed in both projects.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (builder, coordinator) = store
        .write(|tx| {
            let actor = test_actor(tx);
            for (key, repo_name, count) in [("TRK", "one", 6), ("OTH", "two", 1)] {
                projects::create_project(tx, 1, key, key, None)?;
                projects::create_issue_type(tx, 1, key, "Task")?;
                crate::projects::update_project(
                    tx,
                    1,
                    &actor,
                    key,
                    ProjectPatch {
                        repo_path: Some(Some(repo(repo_name))),
                        base_branch: Some(Some("main".into())),
                        ..ProjectPatch::default()
                    },
                )?;
                let todo = projects::list_columns(tx, key)?
                    .into_iter()
                    .find(|c| c.state_type == StateType::Unstarted)
                    .map(|c| c.id);
                for n in 0..count {
                    issues::create_issue(
                        tx,
                        2,
                        key,
                        NewIssue {
                            title: format!("task {n}"),
                            column_id: todo,
                            ..NewIssue::default()
                        },
                    )?;
                }
            }
            let mut ids = Vec::new();
            for (name, mode) in [("builder", "multi"), ("coordinator", "single")] {
                ids.push(
                    agents::create_agent(
                        tx,
                        3,
                        &actor,
                        NewAgent {
                            name: Some(name.into()),
                            command: "x".into(),
                            projects: vec!["TRK".into(), "OTH".into()],
                            max_concurrent: Some(10),
                            context_mode: Some(mode.into()),
                            ..NewAgent::default()
                        },
                    )?
                    .id,
                );
            }
            Ok((ids[0], ids[1]))
        })
        .await
        .unwrap();
    World {
        _dir: dir,
        store,
        builder,
        coordinator,
    }
}

fn limits() -> Limits {
    Limits {
        max_runs: 10,
        ..Limits::default()
    }
}

async fn declare(w: &World, project: &str, number: i64, list: &[&str]) {
    let project = project.to_string();
    let list: Vec<String> = list.iter().map(|a| a.to_string()).collect();
    w.store
        .write(move |tx| {
            areas::set_areas(tx, 5, &owner(), &project, number, &list)?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn start(w: &World, now: i64, project: &str, number: i64) -> runs::Run {
    let agent = w.builder;
    let project = project.to_string();
    w.store
        .write(move |tx| {
            Ok(create_run(
                tx,
                now,
                None,
                NewRun {
                    agent_id: agent,
                    project,
                    number,
                    reason: RunReason::Manual,
                    trigger_event_id: None,
                    message: Some("hello".into()),
                    template_source: Some("inline".into()),
                    template_id: None,
                    edited: true,
                    boot_id: "boot-1".into(),
                    failed: None,
                    worktree_root: Some(repo("data")),
                    base_branch: None,
                    comment_id: None,
                    limits: Some(limits()),
                },
            )?
            .run)
        })
        .await
        .unwrap()
}

async fn pass(w: &World, now: i64) -> runs::Scheduled {
    w.store
        .write(move |tx| schedule(tx, now, "boot-2", None, &limits(), true))
        .await
        .unwrap()
}

async fn status(w: &World, id: i64) -> RunStatus {
    w.store
        .read(move |c| get_run(c, id))
        .await
        .unwrap()
        .run
        .status
}

async fn finish(w: &World, now: i64, id: i64, end: Option<WorktreeEnd>) {
    w.store
        .write(move |tx| {
            let mut outcome = Outcome::new(RunStatus::Succeeded);
            outcome.worktree = end;
            finish_run(tx, now, None, id, outcome)?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn invariants_hold(w: &World) {
    let report = w.store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
}

#[tokio::test]
async fn areas_of_an_issue_are_stored_normalised_and_each_change_is_an_event() {
    let w = world().await;
    declare(&w, "TRK", 1, &["./crates/a/", "docs", "docs", "@Store"]).await;
    let list = w
        .store
        .read(|c| areas::list_areas(c, "TRK", 1))
        .await
        .unwrap();
    assert_eq!(list, ["crates/a", "docs", "@store"]);
    // The same list again writes nothing.
    declare(&w, "TRK", 1, &["crates/a", "docs", "@store"]).await;
    let events: i64 = w
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM event WHERE kind = 'issue.areas_changed'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(events, 1);
    let bad = w
        .store
        .write(|tx| areas::set_areas(tx, 6, &owner(), "TRK", 1, &[s("../out")]))
        .await
        .unwrap_err();
    assert!(
        matches!(bad, StoreError::Rejected(Rejection::Invalid(_))),
        "{bad:?}"
    );
    invariants_hold(&w).await;
}

#[tokio::test]
async fn a_run_that_touches_the_same_code_is_queued_with_the_reason_and_waits() {
    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    declare(&w, "TRK", 2, &["crates/a/src/x.rs"]).await;
    declare(&w, "TRK", 3, &["docs"]).await;
    let first = start(&w, 10, "TRK", 1).await;
    assert_eq!(first.status, RunStatus::Starting);
    let second = start(&w, 11, "TRK", 2).await;
    assert_eq!(second.status, RunStatus::Queued);
    let third = start(&w, 12, "TRK", 3).await;
    assert_eq!(
        third.status,
        RunStatus::Starting,
        "disjoint areas run together"
    );

    let view = w.store.read(|c| queue_view(c, None, None)).await.unwrap();
    assert_eq!(view.queued.len(), 1);
    assert_eq!(view.queued[0].waiting_on, "area");
    assert_eq!(view.queued[0].reason, "touches the same code as TRK-1");

    // The scheduler leaves it queued while TRK-1 runs, and starts it after.
    let held = pass(&w, 13).await;
    assert!(held.promoted.is_empty());
    assert_eq!(status(&w, second.id).await, RunStatus::Queued);
    finish(&w, 14, first.id, None).await;
    let moved = pass(&w, 15).await;
    assert_eq!(moved.promoted.len(), 1);
    assert_eq!(status(&w, second.id).await, RunStatus::Starting);
    invariants_hold(&w).await;
}

#[tokio::test]
async fn an_issue_without_areas_and_a_run_in_another_repository_are_never_held() {
    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    declare(&w, "OTH", 1, &["crates/a"]).await;
    let first = start(&w, 10, "TRK", 1).await;
    assert_eq!(first.status, RunStatus::Starting);
    assert_eq!(
        start(&w, 11, "OTH", 1).await.status,
        RunStatus::Starting,
        "another repository"
    );
    assert_eq!(
        start(&w, 12, "TRK", 4).await.status,
        RunStatus::Starting,
        "no areas declared"
    );
}

#[tokio::test]
async fn a_queued_run_only_waits_for_older_runs_so_two_held_runs_cannot_wait_for_each_other() {
    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    declare(&w, "TRK", 2, &["crates/a/one"]).await;
    declare(&w, "TRK", 3, &["crates/a/one/deep"]).await;
    let first = start(&w, 10, "TRK", 1).await;
    let second = start(&w, 11, "TRK", 2).await;
    let third = start(&w, 12, "TRK", 3).await;
    assert_eq!(first.status, RunStatus::Starting);
    assert_eq!(second.status, RunStatus::Queued);
    assert_eq!(third.status, RunStatus::Queued);
    let view = w.store.read(|c| queue_view(c, None, None)).await.unwrap();
    assert_eq!(view.queued[0].reason, "touches the same code as TRK-1");
    assert_eq!(
        view.queued[1].reason,
        "touches the same code as TRK-1, TRK-2"
    );
    finish(&w, 13, first.id, None).await;
    let moved = pass(&w, 14).await;
    assert_eq!(moved.promoted.len(), 1, "the older one goes first");
    assert_eq!(status(&w, second.id).await, RunStatus::Starting);
    assert_eq!(status(&w, third.id).await, RunStatus::Queued);
}

#[tokio::test]
async fn a_held_run_does_not_block_a_younger_run_that_could_start() {
    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    declare(&w, "TRK", 2, &["crates/a"]).await;
    let first = start(&w, 10, "TRK", 1).await;
    let held = start(&w, 11, "TRK", 2).await;
    assert_eq!(held.status, RunStatus::Queued);
    let free = start(&w, 12, "TRK", 5).await;
    assert_eq!(first.status, RunStatus::Starting);
    assert_eq!(free.status, RunStatus::Starting);
}

#[tokio::test]
async fn a_person_can_override_a_hold_and_the_run_then_starts() {
    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    declare(&w, "TRK", 2, &["crates/a"]).await;
    let first = start(&w, 10, "TRK", 1).await;
    let held = start(&w, 11, "TRK", 2).await;
    assert_eq!(held.status, RunStatus::Queued);
    assert!(pass(&w, 12).await.promoted.is_empty());

    let released = w
        .store
        .write(move |tx| areas::override_hold(tx, 13, &owner(), held.id))
        .await
        .unwrap();
    assert!(released.run.area_override);
    let again = w
        .store
        .write(move |tx| areas::override_hold(tx, 14, &owner(), held.id))
        .await;
    assert!(again.is_ok(), "releasing twice is harmless");
    let events: i64 = w
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM event WHERE kind = 'run.hold_overridden'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(events, 1);
    let view = w.store.read(|c| queue_view(c, None, None)).await.unwrap();
    assert_eq!(view.queued[0].waiting_on, "global");

    assert_eq!(pass(&w, 15).await.promoted.len(), 1);
    assert_eq!(status(&w, held.id).await, RunStatus::Starting);
    assert_eq!(status(&w, first.id).await, RunStatus::Starting);

    // Only a queued run can be released.
    let late = w
        .store
        .write(move |tx| areas::override_hold(tx, 16, &owner(), held.id))
        .await
        .unwrap_err();
    assert!(
        matches!(late, StoreError::Rejected(Rejection::Conflict(_))),
        "{late:?}"
    );
    invariants_hold(&w).await;
}

#[tokio::test]
async fn a_finished_run_reports_its_files_and_they_are_checked_against_the_areas() {
    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    let run = start(&w, 10, "TRK", 1).await;
    finish(
        &w,
        11,
        run.id,
        Some(
            WorktreeEnd::kept(true, 2, 0, None)
                .with_files(vec![s("crates/a/x.rs"), s("docs/api.md")], false),
        ),
    )
    .await;
    let stored = w.store.read(move |c| get_run(c, run.id)).await.unwrap().run;
    assert_eq!(
        stored.changed_paths.as_deref(),
        Some(&[s("crates/a/x.rs"), s("docs/api.md")][..])
    );
    let found = w
        .store
        .read(|c| areas::check_issue(c, "TRK", 1))
        .await
        .unwrap();
    assert_eq!(found.state, CheckState::Mismatch);
    assert_eq!(found.outside, ["docs/api.md"]);
    assert_eq!(found.run_id, Some(run.id));

    // Declaring the other folder too turns the mismatch into a match, because
    // the comparison is made when it is read.
    declare(&w, "TRK", 1, &["crates/a", "docs"]).await;
    let found = w
        .store
        .read(|c| areas::check_issue(c, "TRK", 1))
        .await
        .unwrap();
    assert_eq!(found.state, CheckState::Match);
}

#[tokio::test]
async fn an_issue_nobody_changed_files_for_has_nothing_to_check() {
    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    let run = start(&w, 10, "TRK", 1).await;
    finish(&w, 11, run.id, Some(WorktreeEnd::removed())).await;
    let found = w
        .store
        .read(|c| areas::check_issue(c, "TRK", 1))
        .await
        .unwrap();
    assert_eq!((found.state, found.run_id), (CheckState::Unchecked, None));
}

#[tokio::test]
async fn the_plan_separates_tasks_that_can_run_together_from_those_that_must_wait() {
    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    declare(&w, "TRK", 2, &["crates/a/src"]).await;
    declare(&w, "TRK", 3, &["docs"]).await;
    declare(&w, "TRK", 4, &["crates/b"]).await;
    // TRK-5 declares nothing; TRK-6 is running and holds crates/b.
    declare(&w, "TRK", 6, &["crates/b"]).await;
    let running = start(&w, 10, "TRK", 6).await;
    assert_eq!(running.status, RunStatus::Starting);

    let plan = w
        .store
        .read(|c| areas::parallel_plan(c, "TRK"))
        .await
        .unwrap();
    let keys = |list: &[areas::PlanTask]| list.iter().map(|t| t.key.clone()).collect::<Vec<_>>();
    assert_eq!(keys(&plan.can_run), ["TRK-1", "TRK-3"]);
    assert_eq!(keys(&plan.undeclared), ["TRK-5"]);
    assert_eq!(keys(&plan.must_wait), ["TRK-2", "TRK-4"]);
    assert_eq!(plan.must_wait[0].reason, "touches the same code as TRK-1");
    assert_eq!(plan.must_wait[1].reason, "touches the same code as TRK-6");
}

#[tokio::test]
async fn a_blocked_task_must_wait_in_the_plan() {
    let w = world().await;
    declare(&w, "TRK", 1, &["docs"]).await;
    declare(&w, "TRK", 2, &["crates"]).await;
    w.store
        .write(|tx| {
            crate::links::add_link(tx, 7, &owner(), "TRK", 1, 2, crate::links::LinkKind::Blocks)?;
            Ok(())
        })
        .await
        .unwrap();
    let plan = w
        .store
        .read(|c| areas::parallel_plan(c, "TRK"))
        .await
        .unwrap();
    assert_eq!(plan.can_run.len(), 1);
    assert_eq!(plan.must_wait[0].key, "TRK-2");
    assert_eq!(plan.must_wait[0].reason, "blocked by TRK-1");
}

#[tokio::test]
async fn only_a_coordinators_prompt_lists_the_plan() {
    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    declare(&w, "TRK", 2, &["crates/a"]).await;
    declare(&w, "TRK", 3, &["docs"]).await;
    let render = |agent: i64| {
        let store = w.store.clone();
        async move {
            store
                .read(move |c| {
                    render_prompt(
                        c,
                        1_000,
                        &PromptRequest {
                            agent_id: agent,
                            project: "TRK",
                            number: 4,
                            trigger: TriggerCtx::new(TriggerKind::Manual),
                            workdir: None,
                            branch: None,
                            run_id: None,
                            public_url: None,
                            override_template: None,
                        },
                    )
                })
                .await
                .unwrap()
                .text
        }
    };
    let coordinator = render(w.coordinator).await;
    assert!(
        coordinator.contains("## Tasks that could run in parallel"),
        "{coordinator}"
    );
    assert!(
        coordinator.contains("- TRK-1 task 0 (crates/a)"),
        "{coordinator}"
    );
    assert!(
        coordinator.contains("- TRK-3 task 2 (docs)"),
        "{coordinator}"
    );
    assert!(
        coordinator.contains("## Tasks that must wait"),
        "{coordinator}"
    );
    assert!(
        coordinator.contains("- TRK-2 task 1: touches the same code as TRK-1"),
        "{coordinator}"
    );
    let builder = render(w.builder).await;
    assert!(!builder.contains("could run in parallel"), "{builder}");
    assert!(!builder.contains("must wait"), "{builder}");
}

#[tokio::test]
async fn migration_on_a_populated_database_adds_areas_and_the_backup_counts_them() {
    use crate::migrations::MIGRATIONS;
    use crate::{OpenOptions, snapshot};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..32]).unwrap();
    assert_eq!(old.schema_version(), 32);
    old.close().await;
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO user (id, name, kind, role) VALUES (4242, 'Owner', 'human', 'owner');
         INSERT INTO project (id, key, name, created, next_issue_number) VALUES (1, 'AA', 'First', 10, 2);
         INSERT INTO \"column\" (id, project_id, name, state_type, position)
             VALUES (1, 1, 'Todo', 'unstarted', 0);
         INSERT INTO issue_type (id, project_id, name) VALUES (1, 1, 'Task');
         INSERT INTO issue (id, project_id, number, type_id, column_id, title, position, created, updated)
             VALUES (1, 1, 1, 1, 1, 'one', 1.0, 1, 1);",
    )
    .unwrap();
    drop(raw);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    let before = store.read(|c| areas::list_areas(c, "AA", 1)).await.unwrap();
    assert!(before.is_empty());
    store
        .write(|tx| {
            areas::set_areas(tx, 5, &owner(), "AA", 1, &[s("docs"), s("@store")])?;
            Ok(())
        })
        .await
        .unwrap();
    store.close().await;
    let (_, manifest) = snapshot::take(&path, &dir.path().join("backups")).unwrap();
    assert_eq!(manifest.tables["issue_area"], 2);
}

#[tokio::test]
async fn named_areas_become_contexts_that_mean_the_same_paths() {
    use crate::OpenOptions;
    use crate::migrations::MIGRATIONS;
    use crate::validation_policy::{Trigger, task_policy};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..97]).unwrap();
    old.close().await;
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch(
        r#"INSERT INTO user (id, name, kind, role) VALUES (4242, 'Owner', 'human', 'owner');
         INSERT INTO project (id, key, name, created, next_issue_number) VALUES (1, 'AA', 'First', 10, 3);
         INSERT INTO "column" (id, project_id, name, state_type, position)
             VALUES (1, 1, 'Todo', 'unstarted', 0);
         INSERT INTO issue_type (id, project_id, name) VALUES (1, 1, 'Task');
         INSERT INTO project_context (id, project_id, name, instructions, paths)
             VALUES (7, 1, 'UI', 'Keep it small', '["assets","@store"]');
         INSERT INTO project_area (project_id, name, prefixes, position) VALUES
             (1, '@store', '["crates/a","docs"]', 0),
             (1, '@ui', '["web","assets"]', 1);
         INSERT INTO issue (id, project_id, number, type_id, column_id, title, position, created, updated, context_id)
             VALUES (1, 1, 1, 1, 1, 'one', 1.0, 1, 1, NULL),
                    (2, 1, 2, 1, 1, 'two', 2.0, 1, 1, 7);
         INSERT INTO issue_area (issue_id, area, position) VALUES (1, '@store', 0);
         INSERT INTO test_definition (id, project_id, name, command, dir, env, timeout_seconds,
             cost_class, areas, evidence, created, updated)
             VALUES (1, 1, 'unit', '["true"]', '', '{}', 60, 'cheap', '[]', 'exit_code', 1, 1);
         INSERT INTO validation_policy (project_id, area, rules, updated)
             VALUES (1, '@store', '[{"trigger":"task_completion","definitions":[1]}]', 1);"#,
    )
    .unwrap();
    drop(raw);

    let store = Store::open(&path).unwrap();
    let map = store
        .read(|c| areas::map_of_project(c, "AA"))
        .await
        .unwrap();
    assert_eq!(
        map,
        [
            named("@store", &["crates/a", "docs"]),
            named("@ui", &["assets", "crates/a", "docs", "web"]),
        ]
    );
    let own = store
        .read(|c| areas::check_issue(c, "AA", 1))
        .await
        .unwrap();
    assert_eq!(own.effective, ["@store"]);
    assert!(own.unknown.is_empty());
    let tagged = store
        .read(|c| areas::check_issue(c, "AA", 2))
        .await
        .unwrap();
    assert_eq!(tagged.effective, ["assets", "crates/a", "docs", "web"]);
    for number in [1, 2] {
        let policy = store
            .read(move |c| task_policy(c, "AA", number))
            .await
            .unwrap();
        let done = policy
            .effective
            .triggers
            .iter()
            .find(|t| t.trigger == Trigger::TaskCompletion)
            .unwrap();
        assert_eq!(done.run.len(), 1, "task {number}");
        assert_eq!(done.run[0].definition, "unit");
    }
    store.close().await;
}

fn named(name: &str, prefixes: &[&str]) -> areas::NamedArea {
    areas::NamedArea {
        name: name.to_string(),
        prefixes: prefixes.iter().map(|p| p.to_string()).collect(),
    }
}

#[test]
fn a_name_expands_to_its_prefixes_before_areas_are_compared() {
    let map = [
        named("@store", &["crates/aurora-store"]),
        named("@docs", &["docs", "README.md"]),
    ];
    let overlap = |a: &[&str], b: &[&str]| {
        let a: Vec<String> = a.iter().map(|x| x.to_string()).collect();
        let b: Vec<String> = b.iter().map(|x| x.to_string()).collect();
        any_overlap(
            &areas::resolve(&map, &a).prefixes,
            &areas::resolve(&map, &b).prefixes,
        )
    };
    // named against path, both ways
    assert!(overlap(&["@store"], &["crates/aurora-store/src/runs.rs"]));
    assert!(overlap(&["crates/aurora-store"], &["@store"]));
    assert!(!overlap(&["@store"], &["crates/aurora"]));
    // named against named
    assert!(overlap(&["@store"], &["@store"]));
    assert!(!overlap(&["@store"], &["@docs"]));
    assert!(overlap(&["@docs"], &["README.md"]));
    // an unknown name touches everything
    assert!(overlap(&["@nope"], &["docs/api.md"]));
    assert!(overlap(&["@nope"], &["@store"]));
    let resolved = areas::resolve(&map, &[s("@store"), s("@nope"), s("docs")]);
    assert_eq!(resolved.unknown, ["@nope"]);
    assert_eq!(resolved.names, [named("@store", &["crates/aurora-store"])]);
    assert!(resolved.prefixes.contains(&s(".")));
}

#[tokio::test]
async fn a_name_stands_for_the_paths_of_the_context_that_has_it() {
    let w = world().await;
    context(&w, None, "Store", &["./crates\\a/", "crates/a", "docs"]).await;
    context(&w, None, "Two words", &["web"]).await;
    context(&w, None, "empty", &[]).await;
    let map = w
        .store
        .read(|c| areas::map_of_project(c, "TRK"))
        .await
        .unwrap();
    assert_eq!(map, [named("@store", &["crates/a", "docs"])]);

    let err = w
        .store
        .write(|tx| {
            let input = ContextInput {
                name: "other".into(),
                paths: Some(vec![s("@store")]),
                ..ContextInput::default()
            };
            project_contexts::save(tx, 6, &owner(), "TRK", None, input)?;
            Ok(())
        })
        .await
        .unwrap_err();
    assert!(
        matches!(err, StoreError::Rejected(Rejection::Invalid(_))),
        "{err:?}"
    );
    invariants_hold(&w).await;
}

#[tokio::test]
async fn an_issue_may_only_declare_names_the_map_knows_once_there_is_a_map() {
    let w = world().await;
    declare(&w, "TRK", 1, &["@anything"]).await;
    context(&w, None, "store", &["crates/a"]).await;
    declare(&w, "TRK", 2, &["@store"]).await;
    let refused = w
        .store
        .write(|tx| {
            areas::set_areas(tx, 7, &owner(), "TRK", 3, &[s("@missing")])?;
            Ok(())
        })
        .await
        .unwrap_err();
    assert!(matches!(
        refused,
        StoreError::Rejected(Rejection::Invalid(_))
    ));
}

#[tokio::test]
async fn named_areas_hold_runs_through_the_map_and_an_unknown_name_holds_with_a_warning() {
    let w = world().await;
    declare(&w, "TRK", 4, &["@gone"]).await;
    context(&w, None, "store", &["crates/a"]).await;
    declare(&w, "TRK", 1, &["@store"]).await;
    declare(&w, "TRK", 2, &["crates/a/src/x.rs"]).await;
    declare(&w, "TRK", 3, &["docs"]).await;
    let first = start(&w, 10, "TRK", 1).await;
    assert_eq!(first.status, RunStatus::Starting);
    assert_eq!(
        start(&w, 11, "TRK", 2).await.status,
        RunStatus::Queued,
        "a path under the name's prefix"
    );
    assert_eq!(start(&w, 12, "TRK", 3).await.status, RunStatus::Starting);
    let unknown = start(&w, 13, "TRK", 4).await;
    assert_eq!(unknown.status, RunStatus::Queued, "an unknown name holds");
    let view = w.store.read(|c| queue_view(c, None, None)).await.unwrap();
    let entry = view.queued.iter().find(|e| e.issue == "TRK-4").unwrap();
    assert!(entry.reason.starts_with("touches the same code as TRK-1"));
    assert!(
        entry
            .reason
            .contains("warning: @gone names no context with paths")
    );

    let check = w
        .store
        .read(|c| areas::check_issue(c, "TRK", 4))
        .await
        .unwrap();
    assert_eq!(check.unknown, ["@gone"]);
    // A task that would use the name waits behind the run that holds its paths.
    declare(&w, "TRK", 5, &["@store"]).await;
    let plan = w
        .store
        .read(|c| areas::parallel_plan(c, "TRK"))
        .await
        .unwrap();
    let waiting = plan.must_wait.iter().find(|t| t.key == "TRK-5").unwrap();
    assert!(waiting.reason.contains("TRK-1"), "{}", waiting.reason);
    invariants_hold(&w).await;
}

/// The `gate.decided` events of a run, oldest first: actor and payload.
async fn gate_events(w: &World, run_id: i64) -> Vec<(Option<i64>, serde_json::Value)> {
    w.store
        .read(move |c| {
            let mut stmt = c.prepare(
                "SELECT actor_id, payload_json FROM event
                 WHERE entity_kind = 'run' AND entity_id = ?1 AND kind = 'gate.decided'
                 ORDER BY id",
            )?;
            let rows = stmt
                .query_map([run_id], |r| {
                    Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows
                .into_iter()
                .map(|(actor, text)| (actor, serde_json::from_str(&text).unwrap()))
                .collect())
        })
        .await
        .unwrap()
}

/// A run's project and issue ids.
async fn ids_of(w: &World, run_id: i64) -> (i64, i64) {
    w.store
        .read(move |c| {
            Ok(c.query_row(
                "SELECT project_id, issue_id FROM run WHERE id = ?1",
                [run_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn the_area_gate_reports_the_hold_with_its_owner_and_kind_and_records_it_once() {
    use crate::gates::{self, Lasting, Lift, Operation, Owner, Subject};

    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    declare(&w, "TRK", 2, &["crates/a/src/x.rs"]).await;
    let first = start(&w, 10, "TRK", 1).await;
    let held = start(&w, 11, "TRK", 2).await;
    assert_eq!(held.status, RunStatus::Queued);

    let (project_id, issue_id) = ids_of(&w, held.id).await;
    let (by_card, by_run) = w
        .store
        .read(move |c| {
            let card = Subject::Issue {
                project_id,
                issue_id,
            };
            let run = Subject::Run {
                project_id,
                run_id: held.id,
            };
            Ok((
                gates::evaluate(c, Operation::StartRun, card)?,
                gates::evaluate(c, Operation::StartRun, run)?,
            ))
        })
        .await
        .unwrap();
    for decision in [&by_card, &by_run] {
        assert_eq!(decision.blocks.len(), 1);
        let blocked = &decision.blocks[0];
        assert_eq!(blocked.gate, areas::AREA_HOLD_GATE);
        assert_eq!(blocked.block.reason, "touches the same code as TRK-1");
        assert_eq!(blocked.block.owner, Owner::Areas);
        assert_eq!(blocked.block.lasting, Lasting::Temporary);
        assert_eq!(blocked.block.lift, Lift::Person, "a person: Run anyway");
    }
    // A workflow link is not this gate's business.
    let link = w
        .store
        .read(move |c| {
            gates::evaluate(
                c,
                Operation::FollowLink,
                Subject::Issue {
                    project_id,
                    issue_id,
                },
            )
        })
        .await
        .unwrap();
    assert!(link.allowed());

    // The block is written once, with the run; passes that find it unchanged
    // write nothing.
    let events = gate_events(&w, held.id).await;
    assert_eq!(events.len(), 1);
    let payload = &events[0].1;
    assert_eq!(payload["operation"], "start_run");
    assert_eq!(payload["outcome"], "blocked");
    assert_eq!(payload["blocks"][0]["gate"], "areas");
    assert_eq!(payload["blocks"][0]["owner"], "areas");
    assert_eq!(payload["blocks"][0]["lasting"], "temporary");
    assert_eq!(payload["blocks"][0]["lift"]["by"], "person");
    assert_eq!(
        payload["blocks"][0]["reason"],
        "touches the same code as TRK-1"
    );
    pass(&w, 12).await;
    pass(&w, 13).await;
    assert_eq!(gate_events(&w, held.id).await.len(), 1);
    assert!(
        gate_events(&w, first.id).await.is_empty(),
        "a run that was never held has no decision"
    );

    // The other run ends: the lift is written once, and the run starts.
    finish(&w, 14, first.id, None).await;
    assert_eq!(pass(&w, 15).await.promoted.len(), 1);
    pass(&w, 16).await;
    let events = gate_events(&w, held.id).await;
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].1["outcome"], "allowed");
    assert_eq!(events[1].1["blocks"], serde_json::json!([]));
    assert_eq!(events[1].0, None, "the scheduler lifted it");
    invariants_hold(&w).await;
}

#[tokio::test]
async fn run_anyway_is_recorded_as_a_gate_decision_caused_by_the_release() {
    use crate::gates::{self, Operation, Subject};

    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    declare(&w, "TRK", 2, &["crates/a"]).await;
    start(&w, 10, "TRK", 1).await;
    let held = start(&w, 11, "TRK", 2).await;
    assert_eq!(held.status, RunStatus::Queued);

    w.store
        .write(move |tx| areas::override_hold(tx, 12, &owner(), held.id))
        .await
        .unwrap();
    w.store
        .write(move |tx| areas::override_hold(tx, 13, &owner(), held.id))
        .await
        .unwrap();
    let released: i64 = w
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM event WHERE kind = 'run.hold_overridden'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();

    let events = gate_events(&w, held.id).await;
    assert_eq!(events.len(), 2, "the block, then the release; once");
    assert_eq!(events[0].1["outcome"], "blocked");
    let (actor, payload) = &events[1];
    assert_eq!(payload["outcome"], "allowed");
    assert_eq!(payload["cause_event_id"], released);
    assert_eq!(*actor, Some(owner().user_id));

    // The gate no longer holds the overridden run, though the other still runs.
    let (project_id, _) = ids_of(&w, held.id).await;
    let now = w
        .store
        .read(move |c| {
            gates::evaluate(
                c,
                Operation::StartRun,
                Subject::Run {
                    project_id,
                    run_id: held.id,
                },
            )
        })
        .await
        .unwrap();
    assert!(now.allowed());
    assert_eq!(pass(&w, 14).await.promoted.len(), 1);
    assert_eq!(gate_events(&w, held.id).await.len(), 2);
    invariants_hold(&w).await;
}

#[tokio::test]
async fn why_blocked_lists_a_held_run_on_its_card_and_its_run_and_nothing_once_it_starts() {
    use crate::gates::{Lasting, Lift, Operation, Owner};
    use crate::why_blocked::{self, About};

    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    declare(&w, "TRK", 2, &["crates/a"]).await;
    let first = start(&w, 10, "TRK", 1).await;
    let held = start(&w, 11, "TRK", 2).await;
    assert_eq!(held.status, RunStatus::Queued);

    let (card, run, other) = w
        .store
        .read(move |c| {
            Ok((
                why_blocked::for_issue(c, "TRK", 2)?,
                why_blocked::for_run(c, held.id)?,
                why_blocked::for_run(c, first.id)?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(card.issue, "TRK-2");
    assert_eq!(card.run_id, None);
    assert_eq!(run.run_id, Some(held.id));
    for list in [&card, &run] {
        assert_eq!(list.blocks.len(), 1, "{list:?}");
        let block = &list.blocks[0];
        assert_eq!(block.operation, Operation::StartRun);
        assert_eq!(block.gate, areas::AREA_HOLD_GATE);
        assert_eq!(block.block.reason, "touches the same code as TRK-1");
        assert_eq!(block.block.owner, Owner::Areas);
        assert_eq!(block.block.lasting, Lasting::Temporary);
        assert_eq!(block.block.lift, Lift::Person);
        assert!(matches!(&block.about, About::Run { run_id, .. } if *run_id == held.id));
    }
    assert!(other.blocks.is_empty(), "a running run is not held");

    let json = serde_json::to_value(&run).unwrap();
    assert_eq!(json["blocks"][0]["about"]["kind"], "run");
    assert_eq!(json["blocks"][0]["operation"], "start_run");
    assert_eq!(json["blocks"][0]["lift"]["by"], "person");

    // The other run ends and the held one starts: nothing is blocked.
    finish(&w, 12, first.id, None).await;
    assert_eq!(pass(&w, 13).await.promoted.len(), 1);
    let (card, run) = w
        .store
        .read(move |c| {
            Ok((
                why_blocked::for_issue(c, "TRK", 2)?,
                why_blocked::for_run(c, held.id)?,
            ))
        })
        .await
        .unwrap();
    assert!(card.blocks.is_empty(), "{card:?}");
    assert!(run.blocks.is_empty(), "{run:?}");

    let missing = w
        .store
        .read(|c| why_blocked::for_issue(c, "TRK", 99))
        .await
        .unwrap_err();
    assert!(matches!(
        missing,
        StoreError::Rejected(Rejection::NotFound(_))
    ));
    invariants_hold(&w).await;
}

/// The `gate.overridden` events: card, actor and payload, oldest first.
async fn override_events(w: &World) -> Vec<(i64, Option<i64>, serde_json::Value)> {
    w.store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT entity_id, actor_id, payload_json FROM event
                 WHERE entity_kind = 'issue' AND kind = 'gate.overridden' ORDER BY id",
            )?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, Option<i64>>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows
                .into_iter()
                .map(|(card, actor, text)| (card, actor, serde_json::from_str(&text).unwrap()))
                .collect())
        })
        .await
        .unwrap()
}

async fn latest_event(w: &World) -> i64 {
    w.store.read(crate::events::latest_event_id).await.unwrap()
}

/// Re-checks every event after `after`; returns the decisions written.
async fn recheck_after(w: &World, now: i64, after: i64) -> usize {
    w.store
        .write(move |tx| {
            let batch = crate::events::read_events(
                tx,
                after,
                Some(500),
                &crate::events::EventFilter::default(),
            )?;
            let mut written = 0;
            for event in &batch {
                written += crate::gate_recheck::recheck(tx, now, event)?;
            }
            Ok(written)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn run_anyway_is_written_on_the_card_with_the_person_and_an_agent_may_not() {
    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    declare(&w, "TRK", 2, &["crates/a"]).await;
    start(&w, 10, "TRK", 1).await;
    let held = start(&w, 11, "TRK", 2).await;
    assert_eq!(held.status, RunStatus::Queued);
    let agent = Principal {
        user_id: crate::tests_support::TEST_USER_ID,
        role: Role::Agent,
        scope: Scope::Write,
    };
    let refused = w
        .store
        .write(move |tx| areas::override_hold(tx, 12, &agent, held.id))
        .await
        .unwrap_err();
    assert!(
        matches!(refused, StoreError::Rejected(Rejection::Forbidden(_))),
        "{refused:?}"
    );
    assert!(override_events(&w).await.is_empty());

    w.store
        .write(move |tx| areas::override_hold(tx, 13, &owner(), held.id))
        .await
        .unwrap();
    // Releasing a released run again changes nothing and writes nothing.
    w.store
        .write(move |tx| areas::override_hold(tx, 14, &owner(), held.id))
        .await
        .unwrap();
    let released: i64 = w
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM event WHERE kind = 'run.hold_overridden'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    let (_, issue_id) = ids_of(&w, held.id).await;
    let found = override_events(&w).await;
    assert_eq!(found.len(), 1, "{found:?}");
    let (card, actor, payload) = &found[0];
    assert_eq!(*card, issue_id);
    assert_eq!(*actor, Some(owner().user_id));
    assert_eq!(
        *payload,
        serde_json::json!({
            "operation": "start_run",
            "gate": "areas",
            "about": {"kind": "run", "id": held.id},
            "reason": "Run anyway",
            "lift": {"by": "person"},
            "cause_event_id": released,
        })
    );
    invariants_hold(&w).await;
}

#[tokio::test]
async fn the_end_of_the_other_run_lifts_the_recorded_hold_once_caused_by_that_event() {
    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    declare(&w, "TRK", 2, &["crates/a"]).await;
    let first = start(&w, 10, "TRK", 1).await;
    let held = start(&w, 11, "TRK", 2).await;
    assert_eq!(held.status, RunStatus::Queued);
    assert_eq!(gate_events(&w, held.id).await.len(), 1);

    let before = latest_event(&w).await;
    finish(&w, 12, first.id, None).await;
    let finished: i64 = w
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT MAX(id) FROM event WHERE kind = 'run.finished'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();

    assert_eq!(recheck_after(&w, 13, before).await, 1);
    let events = gate_events(&w, held.id).await;
    assert_eq!(events.len(), 2, "{events:?}");
    let (actor, payload) = &events[1];
    assert_eq!(*actor, None);
    assert_eq!(payload["outcome"], "allowed");
    assert_eq!(payload["cause_event_id"], finished);
    // Delivered again, and the scheduler's own pass after it: nothing new.
    assert_eq!(recheck_after(&w, 14, before).await, 0);
    pass(&w, 15).await;
    assert_eq!(gate_events(&w, held.id).await.len(), 2);
    // Only re-checked, not started: the scheduler starts it.
    assert_eq!(status(&w, held.id).await, RunStatus::Starting);
    invariants_hold(&w).await;
}

#[tokio::test]
async fn declaring_overlapping_areas_records_the_new_hold_on_a_queued_run() {
    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    declare(&w, "TRK", 2, &["crates/a"]).await;
    declare(&w, "TRK", 3, &["docs"]).await;
    start(&w, 10, "TRK", 1).await;
    let held = start(&w, 11, "TRK", 2).await;
    assert_eq!(held.status, RunStatus::Queued);
    // Card 2 moves away from card 1's code: the hold ends with the change.
    let before = latest_event(&w).await;
    declare(&w, "TRK", 2, &["docs/api.md"]).await;
    assert_eq!(recheck_after(&w, 12, before).await, 1);
    let events = gate_events(&w, held.id).await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[1].1["outcome"], "allowed");
    // And back: the hold starts again, written once.
    let before = latest_event(&w).await;
    declare(&w, "TRK", 2, &["crates/a/src"]).await;
    assert_eq!(recheck_after(&w, 13, before).await, 1);
    assert_eq!(recheck_after(&w, 14, before).await, 0);
    let events = gate_events(&w, held.id).await;
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(events[2].1["outcome"], "blocked");
}

const KILL_DB: &str = "AURORA_RECHECK_KILL_DB";
const KILL_HELPER: &str = "tests_areas::kill_helper_aborts_mid_recheck";

/// Runs only as the child of `a_kill_mid_recheck_loses_nothing_and_writes_each_decision_once`.
#[tokio::test]
async fn kill_helper_aborts_mid_recheck() {
    let Ok(path) = std::env::var(KILL_DB) else {
        return;
    };
    let store = Store::open(path).unwrap();
    let _ = store.write(|tx| crate::gate_recheck::step(tx, 50)).await;
    // Reaching this line means the failpoint did not fire.
}

#[tokio::test]
async fn a_kill_mid_recheck_loses_nothing_and_writes_each_decision_once() {
    use crate::gate_recheck;

    let w = world().await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    declare(&w, "TRK", 2, &["crates/a"]).await;
    let first = start(&w, 10, "TRK", 1).await;
    let held = start(&w, 11, "TRK", 2).await;
    assert_eq!(held.status, RunStatus::Queued);
    w.store
        .write(|tx| gate_recheck::register_consumer(tx, 12))
        .await
        .unwrap();
    let cursor = |store: Store| async move {
        store
            .read(|c| crate::events::get_cursor(c, gate_recheck::CONSUMER))
            .await
            .unwrap()
            .last_event_id
    };
    let start_at = cursor(w.store.clone()).await;
    finish(&w, 13, first.id, None).await;
    let World {
        _dir: dir,
        store,
        builder,
        coordinator,
    } = w;
    store.close().await;
    let path = dir.path().join("test.db");

    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([KILL_HELPER, "--exact", "--test-threads=1", "--nocapture"])
        .env(KILL_DB, &path)
        .env("AURORA_TEST_FAILPOINT", "gate_recheck_mid_step")
        .status()
        .unwrap();
    assert!(!status.success(), "child must die abnormally, got {status}");

    let w = World {
        store: Store::open(&path).unwrap(),
        _dir: dir,
        builder,
        coordinator,
    };
    // Nothing of the killed pass: no decision, the cursor where it was.
    assert_eq!(gate_events(&w, held.id).await.len(), 1);
    assert_eq!(cursor(w.store.clone()).await, start_at);

    // After the restart the pass runs again and writes the lift once.
    while w
        .store
        .write(|tx| gate_recheck::step(tx, 60))
        .await
        .unwrap()
    {}
    assert!(cursor(w.store.clone()).await > start_at);
    let events = gate_events(&w, held.id).await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[1].1["outcome"], "allowed");
    // The same events delivered once more change nothing.
    w.store
        .write(move |tx| {
            tx.execute(
                "UPDATE consumer_cursor SET last_event_id = ?1 WHERE name = ?2",
                rusqlite::params![start_at, gate_recheck::CONSUMER],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    while w
        .store
        .write(|tx| gate_recheck::step(tx, 70))
        .await
        .unwrap()
    {}
    assert_eq!(gate_events(&w, held.id).await.len(), 2);
    invariants_hold(&w).await;
}

/// Creates or replaces a TRK context with `paths` and returns its id.
async fn context(w: &World, id: Option<i64>, name: &str, paths: &[&str]) -> i64 {
    let input = ContextInput {
        name: name.into(),
        paths: Some(paths.iter().map(|p| p.to_string()).collect()),
        ..ContextInput::default()
    };
    w.store
        .write(move |tx| Ok(project_contexts::save(tx, 6, &owner(), "TRK", id, input)?.id))
        .await
        .unwrap()
}

async fn tag(w: &World, number: i64, context: i64) {
    w.store
        .write(move |tx| {
            let patch = IssuePatch {
                context_id: Some(Some(context)),
                ..IssuePatch::default()
            };
            crate::issues::update_issue(tx, 7, &owner(), "TRK", number, patch)?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn tasks_in_contexts_with_overlapping_paths_do_not_run_at_the_same_time() {
    let w = world().await;
    let store = context(&w, None, "store", &["crates/a"]).await;
    let runs_of = context(&w, None, "runs", &["crates/a/src"]).await;
    tag(&w, 1, store).await;
    tag(&w, 2, runs_of).await;
    declare(&w, "TRK", 1, &["docs", "crates/a"]).await;

    let both = w
        .store
        .read(|c| areas::check_issue(c, "TRK", 1))
        .await
        .unwrap();
    assert_eq!(both.context_paths, ["crates/a"]);
    assert_eq!(both.areas, ["docs", "crates/a"]);
    assert_eq!(both.effective, ["crates/a", "docs"]);

    let first = start(&w, 10, "TRK", 1).await;
    let second = start(&w, 11, "TRK", 2).await;
    assert_eq!(first.status, RunStatus::Starting);
    assert_eq!(second.status, RunStatus::Queued);

    // Both runs keep the list they started with.
    context(&w, Some(store), "store", &["web"]).await;
    context(&w, Some(runs_of), "runs", &["mobile"]).await;
    assert!(pass(&w, 12).await.promoted.is_empty());
    assert_eq!(status(&w, second.id).await, RunStatus::Queued);

    finish(&w, 13, first.id, None).await;
    assert_eq!(pass(&w, 14).await.promoted.len(), 1);
    invariants_hold(&w).await;
}

#[tokio::test]
async fn paths_a_context_gains_later_do_not_reach_a_queued_run() {
    let w = world().await;
    let plain = context(&w, None, "plain", &[]).await;
    tag(&w, 2, plain).await;
    declare(&w, "TRK", 1, &["crates/a"]).await;
    declare(&w, "TRK", 2, &["crates/a"]).await;
    declare(&w, "TRK", 3, &["web"]).await;
    let first = start(&w, 10, "TRK", 1).await;
    start(&w, 11, "TRK", 3).await;
    let held = start(&w, 12, "TRK", 2).await;
    assert_eq!(held.status, RunStatus::Queued);
    context(&w, Some(plain), "plain", &["web"]).await;
    finish(&w, 13, first.id, None).await;
    assert_eq!(pass(&w, 14).await.promoted.len(), 1);
}
