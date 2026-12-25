//! Migration 0081 and comments on a review: general and line threads, replies,
//! who is notified, who may resolve and reopen, edits, repeats that write
//! nothing twice, and replay agreement.

use std::time::Duration;

use crate::auth::{Principal, Scope};
use crate::comments::{self, NewComment};
use crate::migrations::MIGRATIONS;
use crate::projects::Rejection;
use crate::request_log::{self, Reply, RequestKey};
use crate::review_comments::{self, NewReviewComment, Side, Thread};
use crate::tests_reviews::{
    MIA, NED, REX, agent, ask, checks_green, count, events_of, member, open, owner, world,
};
use crate::tests_support::TEST_USER_ID;
use crate::{OpenOptions, Store, StoreError};

async fn add(
    store: &Store,
    by: Principal,
    review: i64,
    new: NewReviewComment,
) -> Result<Thread, StoreError> {
    store
        .write(move |tx| review_comments::add(tx, 200, &by, "AA", 1, review, new))
        .await
}

fn general(body: &str) -> NewReviewComment {
    NewReviewComment {
        body: body.into(),
        ..NewReviewComment::default()
    }
}

fn on_line(body: &str, line: i64) -> NewReviewComment {
    NewReviewComment {
        body: body.into(),
        path: Some("src/a.rs".into()),
        side: Some(Side::New),
        line: Some(line),
        ..NewReviewComment::default()
    }
}

fn reply(body: &str, parent: i64) -> NewReviewComment {
    NewReviewComment {
        body: body.into(),
        parent: Some(parent),
        ..NewReviewComment::default()
    }
}

async fn resolve(
    store: &Store,
    by: Principal,
    review: i64,
    comment: i64,
    resolved: bool,
) -> Result<Thread, StoreError> {
    store
        .write(move |tx| {
            review_comments::set_resolved(tx, 210, &by, "AA", 1, review, comment, resolved)
        })
        .await
}

async fn threads(store: &Store, review: i64) -> Vec<Thread> {
    store
        .read(move |c| review_comments::threads(c, "AA", 1, review))
        .await
        .unwrap()
}

async fn notified(store: &Store, comment: i64) -> Vec<i64> {
    store
        .read(move |c| {
            let mut stmt = c.prepare(
                "SELECT user_id FROM notification
                 WHERE kind = 'review_comment' AND comment_id = ?1 ORDER BY user_id",
            )?;
            let ids = stmt
                .query_map([comment], |r| r.get(0))?
                .collect::<Result<_, _>>()?;
            Ok(ids)
        })
        .await
        .unwrap()
}

fn rejection(result: Result<Thread, StoreError>) -> Rejection {
    match result {
        Err(StoreError::Rejected(r)) => r,
        other => panic!("expected a rejection, got {other:?}"),
    }
}

fn invalid(result: Result<Thread, StoreError>) {
    assert!(matches!(rejection(result), Rejection::Invalid(_)));
}

fn forbidden(result: Result<Thread, StoreError>) {
    assert!(matches!(rejection(result), Rejection::Forbidden(_)));
}

#[tokio::test]
async fn a_version_eighty_database_keeps_its_notifications_and_gains_the_columns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..80]).unwrap();
    assert_eq!(old.schema_version(), 80);
    old.write(|tx| {
        tx.execute_batch(
            "INSERT INTO user (id, name, kind, role) VALUES (900, 'Old', 'human', 'member');
             INSERT INTO notification (user_id, message, kind, created)
             VALUES (900, 'stuck', 'triage_stuck', 5)",
        )?;
        Ok(())
    })
    .await
    .unwrap();
    old.close().await;
    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    assert_eq!(count(&store, "SELECT COUNT(*) FROM notification").await, 1);
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM comment WHERE review_id IS NOT NULL OR resolved IS NOT NULL"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn general_and_line_threads_with_replies() {
    let w = world(Some(MIA)).await;
    let id = open(&w.store, owner()).await.unwrap().id;
    let g = add(&w.store, owner(), id, general(" looks fine overall "))
        .await
        .unwrap();
    assert_eq!(g.anchor, None);
    assert_eq!(g.comment.body, "looks fine overall");
    let l = add(&w.store, owner(), id, on_line("off by one", 3))
        .await
        .unwrap();
    let anchor = l.anchor.clone().unwrap();
    assert_eq!(
        (anchor.path.as_str(), anchor.side, anchor.line),
        ("src/a.rs", Side::New, 3)
    );
    let r = add(&w.store, member(MIA), id, reply("fixed", l.comment.id))
        .await
        .unwrap();
    assert_eq!(r.comment.id, l.comment.id);
    assert_eq!(r.comment.replies.len(), 1);
    assert_eq!(r.anchor, l.anchor);

    let all = threads(&w.store, id).await;
    assert_eq!(all.len(), 2);
    assert_eq!(review_comments::open_count(&all), 2);
    // The task's own discussion leaves them out.
    let own = w
        .store
        .read(|c| comments::list_comments(c, "AA", 1))
        .await
        .unwrap();
    assert!(own.is_empty());
    let created = events_of(&w.store, "comment.created").await;
    assert_eq!(created.len(), 3);
    assert_eq!(created[1].payload["anchor"]["line"], 3);
    assert_eq!(created[0].payload["review_id"], id);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn bad_anchors_and_replies_are_refused() {
    let w = world(None).await;
    let id = open(&w.store, owner()).await.unwrap().id;
    let mut half = on_line("x", 1);
    half.side = None;
    invalid(add(&w.store, owner(), id, half).await);
    invalid(add(&w.store, owner(), id, on_line("x", 0)).await);
    let mut long = on_line("x", 1);
    long.path = Some("p".repeat(review_comments::MAX_PATH_CHARS + 1));
    invalid(add(&w.store, owner(), id, long).await);
    invalid(add(&w.store, owner(), id, general("   ")).await);

    let root = add(&w.store, owner(), id, general("root")).await.unwrap();
    let mut anchored_reply = reply("x", root.comment.id);
    anchored_reply.path = Some("a".into());
    anchored_reply.side = Some(Side::Old);
    anchored_reply.line = Some(1);
    invalid(add(&w.store, owner(), id, anchored_reply).await);
    let first = add(&w.store, owner(), id, reply("one", root.comment.id))
        .await
        .unwrap();
    let nested = first.comment.replies[0].id;
    invalid(add(&w.store, owner(), id, reply("two", nested)).await);

    // A comment of the task is not a thread of the review, and the other way.
    let plain = w
        .store
        .write(|tx| {
            comments::add_comment(
                tx,
                1,
                &owner(),
                "AA",
                1,
                NewComment {
                    body: "plain".into(),
                    parent: None,
                },
            )
        })
        .await
        .unwrap();
    invalid(add(&w.store, owner(), id, reply("x", plain.id)).await);
    let root_id = root.comment.id;
    let wrong_way = w
        .store
        .write(move |tx| {
            comments::add_comment(
                tx,
                1,
                &owner(),
                "AA",
                1,
                NewComment {
                    body: "x".into(),
                    parent: Some(root_id),
                },
            )
        })
        .await;
    assert!(matches!(
        wrong_way,
        Err(StoreError::Rejected(Rejection::Invalid(_)))
    ));
    // A read-only key adds nothing.
    let read_only = Principal {
        scope: Scope::Read,
        ..owner()
    };
    forbidden(add(&w.store, read_only, id, general("x")).await);
    // An unknown review.
    assert!(matches!(
        rejection(add(&w.store, owner(), id + 99, general("x")).await),
        Rejection::NotFound(_)
    ));
}

#[tokio::test]
async fn the_author_reviewers_and_the_thread_are_notified_never_the_writer_or_an_agent() {
    let w = world(Some(MIA)).await;
    let id = open(&w.store, owner()).await.unwrap().id;
    ask(&w.store, owner(), id, NED).await.unwrap();
    ask(&w.store, owner(), id, REX).await.unwrap();

    let t = add(&w.store, member(NED), id, on_line("why?", 2))
        .await
        .unwrap();
    assert_eq!(notified(&w.store, t.comment.id).await, vec![MIA]);

    let r = add(&w.store, member(MIA), id, reply("because", t.comment.id))
        .await
        .unwrap();
    assert_eq!(notified(&w.store, r.comment.replies[0].id).await, vec![NED]);

    let r = add(&w.store, owner(), id, reply("ok", t.comment.id))
        .await
        .unwrap();
    assert_eq!(
        notified(&w.store, r.comment.replies[1].id).await,
        vec![MIA, NED]
    );
    // An agent's comment notifies the people too.
    let a = add(&w.store, agent(REX), id, general("lgtm"))
        .await
        .unwrap();
    assert_eq!(notified(&w.store, a.comment.id).await, vec![MIA, NED]);
    let message: String = w
        .store
        .read(move |c| {
            Ok(c.query_row(
                "SELECT message FROM notification WHERE comment_id = ?1 AND user_id = ?2",
                rusqlite::params![t.comment.id, MIA],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(
        message,
        "Ned commented in the review on src/a.rs line 2 (new): why?"
    );
    let listed = w
        .store
        .read(|c| crate::notifications::list(c, MIA))
        .await
        .unwrap();
    assert!(listed.iter().any(|n| n.kind == "review_comment"));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn who_may_resolve_and_reopen() {
    let w = world(Some(MIA)).await;
    let id = open(&w.store, owner()).await.unwrap().id;
    ask(&w.store, owner(), id, NED).await.unwrap();
    let t = add(&w.store, owner(), id, on_line("rename this", 4))
        .await
        .unwrap();
    let root = t.comment.id;

    // An agent that is neither asked nor the run's agent may not.
    forbidden(resolve(&w.store, agent(REX), id, root, true).await);
    let read_only = Principal {
        scope: Scope::Read,
        ..member(NED)
    };
    forbidden(resolve(&w.store, read_only, id, root, true).await);

    // A requested reviewer resolves; resolving again changes nothing.
    let done = resolve(&w.store, member(NED), id, root, true)
        .await
        .unwrap();
    assert_eq!(done.resolved, Some(210));
    assert_eq!(done.resolved_by, Some(NED));
    resolve(&w.store, member(NED), id, root, true)
        .await
        .unwrap();
    assert_eq!(events_of(&w.store, "review.thread_resolved").await.len(), 1);
    assert_eq!(review_comments::open_count(&threads(&w.store, id).await), 0);

    // The person who started the revision's run reopens; so may its agent.
    let again = resolve(&w.store, member(MIA), id, root, false)
        .await
        .unwrap();
    assert_eq!(again.resolved, None);
    resolve(&w.store, agent(w.bot), id, root, true)
        .await
        .unwrap();
    // A reply names its thread too.
    let r = add(&w.store, member(NED), id, reply("done", root))
        .await
        .unwrap();
    let reply_id = r.comment.replies[0].id;
    resolve(&w.store, owner(), id, reply_id, false)
        .await
        .unwrap();
    assert_eq!(events_of(&w.store, "review.thread_reopened").await.len(), 2);
    let may = w
        .store
        .read(move |c| review_comments::may_resolve_any(c, &agent(REX), "AA", 1, id))
        .await
        .unwrap();
    assert!(!may);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn only_the_writer_or_the_owner_edits() {
    let w = world(Some(MIA)).await;
    let id = open(&w.store, owner()).await.unwrap().id;
    let t = add(&w.store, member(NED), id, general("first"))
        .await
        .unwrap();
    let c = t.comment.id;
    let other = w
        .store
        .write(move |tx| review_comments::edit(tx, 220, &member(MIA), "AA", 1, id, c, "mine"))
        .await;
    forbidden(other);
    let edited = w
        .store
        .write(move |tx| review_comments::edit(tx, 220, &member(NED), "AA", 1, id, c, "second"))
        .await
        .unwrap();
    assert_eq!(edited.comment.body, "second");
    assert!(edited.comment.edited.is_some());
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_repeated_request_writes_one_comment() {
    let w = world(Some(MIA)).await;
    let id = open(&w.store, owner()).await.unwrap().id;
    for _ in 0..2 {
        w.store
            .write(move |tx| {
                let key = RequestKey::new(TEST_USER_ID, "comment-0001", &[b"test", b"comment"])?;
                request_log::run(tx, Some(&key), 230, Duration::from_secs(3600), || {
                    let thread =
                        review_comments::add(tx, 230, &owner(), "AA", 1, id, general("once"))?;
                    Ok(Reply::new(200, serde_json::to_string(&thread)?))
                })
            })
            .await
            .unwrap();
    }
    assert_eq!(
        count(
            &w.store,
            "SELECT COUNT(*) FROM comment WHERE review_id IS NOT NULL"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &w.store,
            "SELECT COUNT(*) FROM notification WHERE kind = 'review_comment'"
        )
        .await,
        1
    );
    checks_green(&w.store).await;
}

#[tokio::test]
async fn the_next_runs_message_lists_the_decision_and_the_open_threads() {
    let w = world(Some(MIA)).await;
    let section = || async {
        w.store
            .read(|c| {
                let issue: i64 =
                    c.query_row("SELECT id FROM issue WHERE number = 1", [], |r| r.get(0))?;
                crate::review_notes::section(c, issue)
            })
            .await
            .unwrap()
    };
    let offer = |by: Principal| {
        let store = w.store.clone();
        async move {
            store
                .read(move |c| crate::review_notes::rework(c, &by, "AA", 1))
                .await
                .unwrap()
        }
    };
    let id = open(&w.store, owner()).await.unwrap().id;
    assert_eq!(section().await, None);

    let line = add(&w.store, owner(), id, on_line("off by one\nfix it", 3))
        .await
        .unwrap();
    add(&w.store, member(MIA), id, reply("agreed", line.comment.id))
        .await
        .unwrap();
    let done = add(&w.store, owner(), id, general("already settled"))
        .await
        .unwrap();
    resolve(&w.store, owner(), id, done.comment.id, true)
        .await
        .unwrap();
    assert_eq!(offer(owner()).await, None);
    w.store
        .write(move |tx| {
            crate::reviews::decide(
                tx,
                220,
                &owner(),
                "AA",
                1,
                id,
                crate::reviews::Verdict::RequestChanges,
                Some("add a test"),
            )
        })
        .await
        .unwrap();

    let text = section().await.unwrap();
    for wanted in [
        "is changes requested.",
        "request_changes",
        "> add a test",
        "Open comment threads: 1.",
        "src/a.rs line 3 (new side)",
        "> off by one\n> fix it",
        "> agreed",
    ] {
        assert!(text.contains(wanted), "{wanted} is missing in {text}");
    }
    assert!(!text.contains("already settled"), "{text}");
    assert!(offer(owner()).await.is_some());
    assert!(offer(member(MIA)).await.is_some());
    assert_eq!(offer(agent(REX)).await, None);
}
