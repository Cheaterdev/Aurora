//! A run that could not finish: one more try, then one item in the inbox, and
//! nothing that follows a success starts.

use crate::Store;
use crate::comments::{self, NewComment};
use crate::inbox::{self, Kind};
use crate::links::{self, LinkKind};
use crate::outcome::Statement;
use crate::reviews;
use crate::run_restart;
use crate::runs::{
    self, Limits, NewRun, Outcome, Promotion, Run, RunReason, RunStatus, create_run, get_run,
    mark_running_process,
};
use crate::tests_0019::{finish, started, world};
use crate::tests_reviews::{self, REX, SECOND, owner, run_stating};
use crate::tests_support::test_actor;

/// Ends `run` with what the agent stated, or the question it asked.
async fn end(store: &Store, run: i64, statement: Statement, question: Option<&str>) {
    let mut outcome = Outcome::new(RunStatus::Succeeded);
    outcome.statement = Some(statement);
    outcome.question = question.map(String::from);
    assert!(finish(store, run, 20, outcome).await);
}

fn stuck() -> Statement {
    Statement::NotFinished("a check fails".into())
}

async fn runs_of(store: &Store) -> Vec<Run> {
    store
        .read(|c| {
            let ids: Vec<i64> = c
                .prepare("SELECT id FROM run ORDER BY id")?
                .query_map([], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            ids.into_iter().map(|id| Ok(get_run(c, id)?.run)).collect()
        })
        .await
        .unwrap()
}

/// The kind and reason of every inbox item.
async fn asked(store: &Store) -> Vec<(Kind, String)> {
    store
        .read(|c| inbox::items(c, 100, None, None))
        .await
        .unwrap()
        .into_iter()
        .map(|item| (item.kind, item.reason))
        .collect()
}

/// Starts the queued run the way the scheduler does.
async fn promote(store: &Store) -> Vec<i64> {
    store
        .write(|tx| {
            let scheduled = runs::schedule(tx, 30, "boot-1", None, &Limits::default(), true)?;
            let mut ids = Vec::new();
            for Promotion { created, .. } in scheduled.promoted {
                mark_running_process(tx, 31, created.run.id, 4242, None)?;
                ids.push(created.run.id);
            }
            Ok(ids)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn an_unfinished_run_is_tried_once_more_and_then_asked_about_once() {
    let (_dir, store, agent, _) = world().await;
    let first = started(&store, agent, "TRK", 1).await;
    store
        .write(move |tx| {
            let step = "UPDATE run SET workflow_node = 'builder', workflow_link = 'build'
                        WHERE id = ?1";
            tx.execute(step, [first])?;
            Ok(())
        })
        .await
        .unwrap();
    end(&store, first, stuck(), None).await;
    // The second try is the same workflow step.
    let steps: i64 = store
        .read(|c| {
            let same = "SELECT COUNT(*) FROM run
                        WHERE workflow_node = 'builder' AND workflow_link = 'build'";
            Ok(c.query_row(same, [], |r| r.get(0))?)
        })
        .await
        .unwrap();
    assert_eq!(steps, 2);
    let runs = runs_of(&store).await;
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1].restart_of, Some(first));
    assert_eq!(runs[1].status, RunStatus::Queued);
    assert!(asked(&store).await.is_empty());

    let second = runs[1].id;
    assert_eq!(promote(&store).await, [second]);
    end(&store, second, stuck(), None).await;
    assert_eq!(runs_of(&store).await.len(), 2);
    let items = asked(&store).await;
    assert_eq!(items.len(), 1, "{items:?}");
    assert_eq!(items[0].0, Kind::NeedsPerson);
    assert!(items[0].1.contains("tried once more"), "{}", items[0].1);
    store.close().await;
}

#[tokio::test]
async fn a_question_and_a_silent_run_go_to_a_person_without_a_second_try() {
    let (_dir, store, agent, _) = world().await;
    let run = started(&store, agent, "TRK", 1).await;
    end(&store, run, Statement::Silent, Some("Which account?")).await;
    assert_eq!(runs_of(&store).await.len(), 1);
    assert_eq!(asked(&store).await.len(), 1);

    let run = started(&store, agent, "TRK", 2).await;
    end(&store, run, Statement::Silent, None).await;
    assert_eq!(runs_of(&store).await.len(), 2);
    assert_eq!(asked(&store).await.len(), 2);
    store.close().await;
}

#[tokio::test]
async fn a_second_try_that_never_starts_leaves_the_question() {
    let (_dir, store, agent, _) = world().await;
    let first = started(&store, agent, "TRK", 1).await;
    end(&store, first, stuck(), None).await;
    let second = runs_of(&store).await[1].id;
    assert!(finish(&store, second, 25, Outcome::new(RunStatus::Canceled)).await);
    assert_eq!(asked(&store).await.len(), 1);
    store.close().await;
}

#[tokio::test]
async fn a_persons_answer_queues_the_team_again_with_a_fresh_second_try() {
    let (_dir, store, agent, _) = world().await;
    let first = started(&store, agent, "TRK", 1).await;
    end(&store, first, Statement::Silent, Some("Which account?")).await;
    let went_on = store
        .write(move |tx| {
            let actor = test_actor(tx);
            let new = NewComment {
                body: "The second one.".into(),
                parent: None,
            };
            comments::add_comment(tx, 25, &actor, "TRK", 1, new)?;
            run_restart::answered(tx, 25, first)
        })
        .await
        .unwrap();
    assert!(went_on);
    let again = runs_of(&store).await[1].clone();
    assert_eq!(again.restart_of, Some(first));
    assert_eq!(promote(&store).await, [again.id]);

    // The answer started the count again.
    end(&store, again.id, stuck(), None).await;
    assert_eq!(runs_of(&store).await.len(), 3);
    assert!(asked(&store).await.is_empty());
    store.close().await;
}

/// A run on `number` asked for with the server's limits, so gates apply.
async fn queued(store: &Store, agent: i64, number: i64) -> i64 {
    store
        .write(move |tx| {
            let new = NewRun {
                agent_id: agent,
                project: "TRK".into(),
                number,
                reason: RunReason::Manual,
                trigger_event_id: None,
                message: Some("hello".into()),
                template_source: Some("inline".into()),
                template_id: None,
                edited: true,
                boot_id: "boot-1".into(),
                failed: None,
                worktree_root: None,
                base_branch: None,
                comment_id: None,
                limits: Some(Limits::default()),
            };
            Ok(create_run(tx, 10, None, new)?.run.id)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn a_card_waiting_for_the_unfinished_one_does_not_start() {
    let (_dir, store, agent, helper) = world().await;
    store
        .write(|tx| {
            let actor = test_actor(tx);
            links::add_link(tx, 4, &actor, "TRK", 1, 2, LinkKind::Blocks).map(drop)
        })
        .await
        .unwrap();
    let first = started(&store, agent, "TRK", 1).await;
    // Queued, not started: its card waits for card 1.
    let waiting = queued(&store, helper, 2).await;
    end(&store, first, stuck(), None).await;
    let retry = runs_of(&store).await.last().unwrap().id;
    assert_eq!(promote(&store).await, [retry]);
    end(&store, retry, stuck(), None).await;
    assert!(promote(&store).await.is_empty());
    let run = store.read(move |c| get_run(c, waiting)).await.unwrap().run;
    assert_eq!(run.status, RunStatus::Queued);
    store.close().await;
}

#[tokio::test]
async fn an_unfinished_revision_gets_its_review_only_once_the_card_is_finished() {
    let w = tests_reviews::world(None).await;
    w.store
        .write(|tx| {
            let review = reviews::open(tx, 20, &owner(), "AA", 1, None)?.id;
            reviews::request_reviewer(tx, 21, &owner(), "AA", 1, review, REX).map(drop)
        })
        .await
        .unwrap();
    let count = async || -> i64 {
        w.store
            .read(|c| Ok(c.query_row("SELECT COUNT(*) FROM review", [], |r| r.get(0))?))
            .await
            .unwrap()
    };
    run_stating(&w, 30, SECOND, None, Some(stuck())).await;
    assert_eq!(count().await, 1);

    let retry = promote(&w.store).await[0];
    end(&w.store, retry, Statement::Finished, None).await;
    assert_eq!(count().await, 2);
    w.store.close().await;
}
