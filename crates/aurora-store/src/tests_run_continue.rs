//! A new run of a card continues the unfinished work of the card's earlier run
//! only when that run was stopped, and a person can always start fresh.

use crate::Store;
use crate::run_continue;
use crate::runs::{self, Limits, NewRun, Outcome, RunReason, RunStatus, get_run};
use crate::tests_0019::{finish, started, world};

/// Gives run `id` a kept working copy of the repository `/repo` with changes.
async fn leave_copy(store: &Store, id: i64) {
    store
        .write(move |tx| {
            tx.execute(
                "UPDATE run SET worktree_state = 'kept', worktree_repo = '/repo',
                        worktree_path = '/copies/old', branch = 'aurora/old',
                        base_ref = 'main', base_commit = ?2, has_changes = 1,
                        ahead = 1, changed_files = 2
                 WHERE id = ?1",
                rusqlite::params![id, "a".repeat(40)],
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

/// The next run of the issue, `starting`, planned with a working copy of `/repo`.
async fn next_run(store: &Store, agent: i64) -> i64 {
    store
        .write(move |tx| {
            let created = runs::create_run(
                tx,
                20,
                None,
                NewRun {
                    agent_id: agent,
                    project: "TRK".into(),
                    number: 1,
                    reason: RunReason::Manual,
                    trigger_event_id: None,
                    message: Some("do it".into()),
                    template_source: Some("inline".into()),
                    template_id: None,
                    edited: true,
                    boot_id: "boot-1".into(),
                    failed: None,
                    worktree_root: None,
                    base_branch: None,
                    comment_id: None,
                    limits: Some(Limits::default()),
                },
            )?;
            tx.execute(
                "UPDATE run SET worktree_state = 'created', worktree_repo = '/repo'
                 WHERE id = ?1",
                [created.run.id],
            )?;
            Ok(created.run.id)
        })
        .await
        .unwrap()
}

async fn apply(store: &Store, id: i64, extend: bool) -> Option<i64> {
    store
        .write(move |tx| Ok(run_continue::apply(tx, id, extend)?.map(|e| e.run_id)))
        .await
        .unwrap()
}

async fn stopped_with_copy(outcome: Outcome) -> (tempfile::TempDir, Store, i64, i64) {
    let (dir, store, agent, _) = world().await;
    let first = started(&store, agent, "TRK", 1).await;
    assert!(finish(&store, first, 100, outcome).await);
    leave_copy(&store, first).await;
    let second = next_run(&store, agent).await;
    (dir, store, first, second)
}

#[tokio::test]
async fn a_run_continues_the_work_of_a_run_that_failed() {
    let (_dir, store, first, second) =
        stopped_with_copy(Outcome::new(RunStatus::Failed).error("timed out after 60s")).await;

    assert_eq!(apply(&store, second, true).await, Some(first));
    let got = store.read(move |c| get_run(c, second)).await.unwrap();
    assert_eq!(got.run.continues_run, Some(first));
    assert!(got.message.starts_with("do it"));
    assert!(got.message.contains("ran out of time"), "{}", got.message);
    assert!(got.message.contains("1 commit(s) and 2 uncommitted"));
    assert!(got.run.continue_note.is_some());

    // Applying twice neither repeats the paragraph nor changes the choice.
    assert_eq!(apply(&store, second, true).await, None);
    let again = store.read(move |c| get_run(c, second)).await.unwrap();
    assert_eq!(again.message, got.message);

    let target = store
        .read(move |c| run_continue::target(c, second))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (target.path.as_deref(), target.revision.as_deref()),
        (Some("/copies/old"), None)
    );
    store.close().await;
}

#[tokio::test]
async fn a_message_a_person_wrote_is_not_extended_but_the_choice_is_recorded() {
    let (_dir, store, first, second) =
        stopped_with_copy(Outcome::new(RunStatus::Failed).error("exit 1")).await;
    assert_eq!(apply(&store, second, false).await, Some(first));
    let got = store.read(move |c| get_run(c, second)).await.unwrap();
    assert_eq!(got.message, "do it");
    assert_eq!(got.run.continues_run, Some(first));
    store.close().await;
}

#[tokio::test]
async fn finished_or_declined_work_is_not_continued() {
    // Succeeded, and canceled by a person.
    for outcome in [
        Outcome::new(RunStatus::Succeeded),
        Outcome::new(RunStatus::Canceled),
    ] {
        let (_dir, store, _, second) = stopped_with_copy(outcome).await;
        assert_eq!(apply(&store, second, true).await, None);
        store.close().await;
    }

    // A person asked for a fresh start.
    let (_dir, store, _, second) =
        stopped_with_copy(Outcome::new(RunStatus::Failed).error("exit 1")).await;
    store
        .write(move |tx| run_continue::mark_fresh(tx, second))
        .await
        .unwrap();
    assert_eq!(apply(&store, second, true).await, None);
    store.close().await;

    // The earlier copy has no changes, or was removed.
    for state in [
        "UPDATE run SET has_changes = 0 WHERE id = 1",
        "UPDATE run SET worktree_state = 'removed' WHERE id = 1",
    ] {
        let (_dir, store, first, second) =
            stopped_with_copy(Outcome::new(RunStatus::Failed).error("exit 1")).await;
        assert_eq!(first, 1);
        store
            .write(move |tx| {
                tx.execute_batch(state)?;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(apply(&store, second, true).await, None);
        store.close().await;
    }
}

#[tokio::test]
async fn the_usage_limit_counts_as_stopped_work() {
    let mut outcome = Outcome::new(RunStatus::Canceled).error("usage limit reached");
    outcome.limit_hit = Some(runs::LimitHit { reset_at: None });
    let (_dir, store, agent, _) = world().await;
    let first = started(&store, agent, "TRK", 1).await;
    // The automatic restart queued by the limit is the next run of the card.
    assert!(finish(&store, first, 100, outcome).await);
    leave_copy(&store, first).await;
    let restart: i64 = store
        .write(move |tx| {
            let id = tx.query_row("SELECT id FROM run WHERE restart_of = ?1", [first], |row| {
                row.get(0)
            })?;
            tx.execute(
                "UPDATE run SET status = 'starting', worktree_state = 'created',
                        worktree_repo = '/repo' WHERE id = ?1",
                [id],
            )?;
            Ok(id)
        })
        .await
        .unwrap();
    assert_eq!(apply(&store, restart, true).await, Some(first));
    store.close().await;
}

#[tokio::test]
async fn a_copy_that_cannot_be_carried_over_makes_the_run_start_fresh_and_say_so() {
    let (_dir, store, _, second) =
        stopped_with_copy(Outcome::new(RunStatus::Failed).error("exit 1")).await;
    apply(&store, second, true).await.unwrap();
    store
        .write(move |tx| run_continue::fall_back(tx, second, "the earlier working copy is gone"))
        .await
        .unwrap();
    let got = store.read(move |c| get_run(c, second)).await.unwrap();
    assert_eq!(got.run.continues_run, None);
    assert!(got.message.contains("could not be carried over"));
    assert!(!got.message.contains("was carried into"), "{}", got.message);
    assert!(
        store
            .read(move |c| run_continue::target(c, second))
            .await
            .unwrap()
            .is_none()
    );
    store.close().await;
}

#[tokio::test]
async fn a_stopped_copy_is_taken_over_only_when_it_holds_the_newest_revision() {
    for (built_on_it, expected_copy) in [(true, true), (false, false)] {
        let (_dir, store, agent, _) = world().await;
        let first = started(&store, agent, "TRK", 1).await;
        assert!(finish(&store, first, 100, Outcome::new(RunStatus::Succeeded)).await);
        leave_copy(&store, first).await;
        store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO change (issue_id, project_id, provider, identifier, state,
                                         created, updated)
                     SELECT issue_id, project_id, 'git', 'aurora/old', 'open', 1, 1
                     FROM run WHERE id = ?1",
                    [first],
                )?;
                tx.execute(
                    "INSERT INTO change_revision (change_id, run_id, revision, created,
                                                  files_changed, files_cut)
                     VALUES (last_insert_rowid(), ?1, ?2, 1, 1, 0)",
                    rusqlite::params![first, "b".repeat(40)],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let second = started(&store, agent, "TRK", 1).await;
        let stopped = Outcome::new(RunStatus::Failed).error("exit 1");
        assert!(finish(&store, second, 200, stopped).await);
        leave_copy(&store, second).await;
        if built_on_it {
            store
                .write(move |tx| {
                    tx.execute(
                        "UPDATE run SET continues_run = ?1 WHERE id = ?2",
                        [first, second],
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
        }
        let third = next_run(&store, agent).await;
        let found = store
            .read(move |c| run_continue::find(c, third))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.path.is_some(), expected_copy);
        assert_eq!(found.run_id, if expected_copy { second } else { first });
        store.close().await;
    }
}
