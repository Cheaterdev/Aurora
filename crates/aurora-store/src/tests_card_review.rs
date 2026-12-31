//! The review built into every card: who reviews, what an approval, a request
//! for changes and a run without a decision lead to, and when a person is
//! asked instead.

use crate::agents::{self, NewAgent};
use crate::card_review::{self, MAX_ROUNDS, Next};
use crate::confirmation::{self, State};
use crate::issues::{self, MoveTarget};
use crate::outcome::{RepoEvidence, Statement};
use crate::reviews::{self, Verdict};
use crate::runs::{
    self, Limits, NewRun, Outcome, Promotion, RunReason, RunStatus, WorktreeEnd, create_run,
    finish_run, mark_running, mark_running_process,
};
use crate::tests_reviews::{World, agent, owner, run_stating, world};
use crate::tests_support::test_actor;

const HEADS: [&str; 3] = [
    "3333333333333333333333333333333333333333",
    "4444444444444444444444444444444444444444",
    "5555555555555555555555555555555555555555",
];

async fn team(w: &World, name: &'static str, model: Option<&'static str>) -> (i64, i64) {
    w.store
        .write(move |tx| {
            let actor = test_actor(tx);
            let made = agents::create_agent(
                tx,
                5,
                &actor,
                NewAgent {
                    name: Some(name.into()),
                    command: "x".into(),
                    model: model.map(String::from),
                    projects: vec!["AA".into()],
                    ..NewAgent::default()
                },
            )?;
            Ok((made.id, made.user_id))
        })
        .await
        .unwrap()
}

async fn number_in(w: &World, state_type: &'static str) {
    w.store
        .write(move |tx| {
            let column_id = tx.query_row(
                "SELECT c.id FROM \"column\" c JOIN project p ON p.id = c.project_id
                 WHERE p.key = 'AA' AND c.state_type = ?1",
                [state_type],
                |row| row.get(0),
            )?;
            let target = MoveTarget {
                column_id,
                ..MoveTarget::default()
            };
            issues::move_issue(tx, 6, &owner(), "AA", 1, target).map(|_| ())
        })
        .await
        .unwrap();
}

/// The builder reports the card finished with a new commit.
async fn finished(w: &World, head: &'static str) {
    run_stating(w, 200, head, None, Some(Statement::Finished)).await;
}

async fn row(w: &World) -> Option<(i64, i64, String, i64)> {
    w.store
        .read(|c| {
            let sql = "SELECT review_id, reviewer_user_id, state, rounds FROM card_review";
            let mut stmt = c.prepare(sql)?;
            let mut rows =
                stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
            Ok(rows.next().transpose()?)
        })
        .await
        .unwrap()
}

async fn confirmation_of(w: &World) -> (State, String) {
    let found = w
        .store
        .read(|c| confirmation::get_confirmation(c, "AA", 1))
        .await
        .unwrap();
    (found.state, found.note)
}

async fn decide(w: &World, by: i64, review: i64, verdict: Verdict) {
    w.store
        .write(move |tx| {
            let note = Some("name it better");
            reviews::decide(tx, 300, &agent(by), "AA", 1, review, verdict, note).map(|_| ())
        })
        .await
        .unwrap();
}

/// Starts the queued run of the builder and ends it with a new commit.
async fn rework(w: &World, head: &'static str) {
    w.store
        .write(move |tx| {
            let root = std::env::temp_dir().join("aurora-card-review");
            let scheduled =
                runs::schedule(tx, 400, "boot-1", root.to_str(), &Limits::default(), true)?;
            let [Promotion { created, .. }] = scheduled.promoted.as_slice() else {
                panic!("one run waits for the builder");
            };
            mark_running_process(tx, 401, created.run.id, 7, None)?;
            let mut outcome = Outcome::new(RunStatus::Succeeded);
            outcome.statement = Some(Statement::Finished);
            outcome.worktree = Some(WorktreeEnd::kept(true, 1, 1, None).with_evidence(
                RepoEvidence {
                    head: head.into(),
                    head_moved: true,
                    commit_count: 1,
                    last_commit: Some(head.into()),
                    ..RepoEvidence::default()
                },
            ));
            finish_run(tx, 402, None, created.run.id, outcome).map(|_| ())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn an_approval_by_the_chosen_reviewer_lets_the_change_be_merged_and_completed() {
    let w = world(None).await;
    let (_, other) = team(&w, "helper", Some("claude-opus")).await;
    let (_, rex) = team(&w, "Reviewer two", Some("claude-haiku")).await;
    number_in(&w, "started").await;
    finished(&w, HEADS[0]).await;

    let (review, reviewer, state, _) = row(&w).await.unwrap();
    assert_eq!((reviewer, state.as_str()), (rex, "reviewing"));
    assert_ne!(reviewer, other);
    assert_ne!(reviewer, w.bot, "no self-review");
    assert_eq!(confirmation_of(&w).await.0, State::None);
    assert!(w.store.read(card_review::waiting).await.unwrap().is_empty());

    decide(&w, rex, review, Verdict::Approve).await;
    let waiting = w.store.read(card_review::waiting).await.unwrap();
    let card = waiting.first().unwrap().clone();
    let revision: i64 = w
        .store
        .read(move |c| {
            let sql = "SELECT revision_id FROM review WHERE id = ?1";
            let id = c.query_row(sql, [review], |r| r.get(0))?;
            assert!(reviews::revision_approved(c, id)?, "the agent's counts");
            Ok(id)
        })
        .await
        .unwrap();
    assert!(revision > 0);

    // Aurora merges in the owner's name.
    w.store
        .write(|tx| {
            let sql = "UPDATE user SET role = 'owner' WHERE id = ?1";
            tx.execute(sql, [crate::tests_support::TEST_USER_ID])?;
            Ok(())
        })
        .await
        .unwrap();

    // Integration is the owner's switch: off, a person is asked.
    let asked = card.clone();
    let next = w
        .store
        .read(move |c| card_review::next(c, &asked))
        .await
        .unwrap();
    assert!(matches!(next, Next::Person(why) if why.contains("integration is off")));
    w.store
        .write(|tx| crate::integration::set_allowed(tx, 7, &owner(), "AA", true))
        .await
        .unwrap();
    let asked = card.clone();
    let next = w
        .store
        .read(move |c| card_review::next(c, &asked))
        .await
        .unwrap();
    assert!(matches!(next, Next::Merge { check: None, .. }), "{next:?}");

    w.store
        .write(move |tx| card_review::complete(tx, 500, &card))
        .await
        .unwrap();
    let column: String = w
        .store
        .read(|c| {
            let sql = "SELECT col.state_type FROM issue i JOIN \"column\" col
                       ON col.id = i.column_id";
            Ok(c.query_row(sql, [], |r| r.get(0))?)
        })
        .await
        .unwrap();
    assert_eq!(column, "completed");
    assert_eq!(row(&w).await.unwrap().2, "done");
}

#[tokio::test]
async fn without_another_team_a_person_is_asked_and_told_why() {
    let w = world(None).await;
    number_in(&w, "started").await;
    finished(&w, HEADS[0]).await;
    assert!(row(&w).await.is_none());
    let (state, note) = confirmation_of(&w).await;
    assert_eq!(state, State::Ready);
    assert!(note.contains("no other agent team"), "{note}");
}

#[tokio::test]
async fn requested_changes_go_back_to_the_builder_a_limited_number_of_times() {
    let w = world(None).await;
    let (_, rex) = team(&w, "reviewer", None).await;
    number_in(&w, "started").await;
    finished(&w, HEADS[0]).await;

    for round in 1..=MAX_ROUNDS {
        let (review, _, _, _) = row(&w).await.unwrap();
        decide(&w, rex, review, Verdict::RequestChanges).await;
        let (_, _, state, rounds) = row(&w).await.unwrap();
        assert_eq!((state.as_str(), rounds), ("returned", round));
        assert_eq!(confirmation_of(&w).await.0, State::None);
        rework(&w, HEADS[usize::try_from(round).unwrap()]).await;
        let (next, _, state, _) = row(&w).await.unwrap();
        assert_eq!(state, "reviewing");
        assert_ne!(next, review, "the new revision has its own review");
    }
    let (review, ..) = row(&w).await.unwrap();
    decide(&w, rex, review, Verdict::RequestChanges).await;
    assert_eq!(row(&w).await.unwrap().2, "person");
    let (state, note) = confirmation_of(&w).await;
    assert_eq!(state, State::Ready);
    assert!(note.contains("name it better"), "{note}");
    let queued: i64 = w
        .store
        .read(|c| {
            let sql = "SELECT COUNT(*) FROM run WHERE status = 'queued'";
            Ok(c.query_row(sql, [], |r| r.get(0))?)
        })
        .await
        .unwrap();
    assert_eq!(queued, 0);
}

#[tokio::test]
async fn a_reviewer_that_cannot_check_the_work_hands_it_to_a_person() {
    let w = world(None).await;
    let (rex_agent, _) = team(&w, "reviewer", None).await;
    number_in(&w, "started").await;
    finished(&w, HEADS[0]).await;
    let (review, ..) = row(&w).await.unwrap();

    w.store
        .write(move |tx| {
            let new = NewRun {
                agent_id: rex_agent,
                project: "AA".into(),
                number: 1,
                reason: RunReason::Mentioned,
                trigger_event_id: None,
                message: Some("review".into()),
                template_source: Some("inline".into()),
                template_id: None,
                edited: true,
                boot_id: "boot-1".into(),
                failed: None,
                worktree_root: None,
                base_branch: None,
                comment_id: None,
                limits: None,
            };
            let id = create_run(tx, 210, None, new)?.run.id;
            card_review::mark_run(tx, id, review)?;
            mark_running(tx, 211, id, 8)?;
            let mut outcome = Outcome::new(RunStatus::Succeeded);
            outcome.statement = Some(Statement::NotFinished("the file is elsewhere".into()));
            finish_run(tx, 212, None, id, outcome).map(|_| ())
        })
        .await
        .unwrap();

    assert_eq!(row(&w).await.unwrap().2, "person");
    let (state, note) = confirmation_of(&w).await;
    assert_eq!(state, State::Ready);
    assert!(note.contains("the file is elsewhere"), "{note}");
    let runs: i64 = w
        .store
        .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM run", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert_eq!(runs, 3, "a reviewer's run is not tried again");
}

#[tokio::test]
async fn a_card_a_person_must_confirm_waits_for_the_person_after_the_review() {
    let w = world(None).await;
    let (_, rex) = team(&w, "reviewer", None).await;
    number_in(&w, "started").await;
    w.store
        .write(|tx| confirmation::set_required(tx, 8, &owner(), "AA", 1, true))
        .await
        .unwrap();
    finished(&w, HEADS[0]).await;
    assert_eq!(confirmation_of(&w).await.0, State::Required);

    let (review, ..) = row(&w).await.unwrap();
    decide(&w, rex, review, Verdict::Approve).await;
    assert_eq!(confirmation_of(&w).await.0, State::Ready);
    assert!(w.store.read(card_review::waiting).await.unwrap().is_empty());

    w.store
        .write(|tx| confirmation::confirm(tx, 9, &owner(), "AA", 1, None))
        .await
        .unwrap();
    // The person completed it; the change is still to be merged.
    assert_eq!(w.store.read(card_review::waiting).await.unwrap().len(), 1);
}
