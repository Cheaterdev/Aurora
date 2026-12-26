//! Runs that use a context: the saved session of the latest run, approval of
//! instructions, what a run is told, restarts, one run at a time per context
//! and the migration.

use super::*;
use crate::runs::{
    CONTEXT_BUSY, Created, Limits, Outcome, RunStatus, create_run_with, finish_run, get_run,
    queue_view, schedule,
};

pub(super) fn new_run(agent: i64, number: i64) -> NewRun {
    NewRun {
        agent_id: agent,
        project: "TRK".into(),
        number,
        reason: RunReason::Manual,
        trigger_event_id: None,
        message: None,
        template_source: None,
        template_id: None,
        edited: false,
        boot_id: "b".into(),
        failed: None,
        worktree_root: None,
        base_branch: None,
        comment_id: None,
        limits: Some(Limits::default()),
    }
}

/// Issues TRK-2 and up (TRK-1 exists already).
pub(super) async fn more_issues(w: &World, count: usize) {
    w.store
        .write(move |tx| {
            for _ in 0..count {
                issues::create_issue(
                    tx,
                    2,
                    "TRK",
                    NewIssue {
                        title: "another".into(),
                        ..NewIssue::default()
                    },
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
}

pub(super) async fn start_run(w: &World, agent: i64, number: i64, context: Option<i64>) -> Created {
    w.store
        .write(move |tx| create_run_with(tx, 100, None, new_run(agent, number), context))
        .await
        .unwrap()
}

pub(super) async fn end_run(w: &World, run: i64) {
    w.store
        .write(move |tx| finish_run(tx, 200, None, run, Outcome::new(RunStatus::Succeeded)))
        .await
        .unwrap();
}

/// One scheduler pass: how many queued runs it started.
async fn promoted(w: &World) -> usize {
    w.store
        .write(|tx| {
            schedule(tx, 150, "b", None, &Limits::default(), true).map(|s| s.promoted.len())
        })
        .await
        .unwrap()
}

async fn context_of(w: &World, id: i64) -> contexts::Context {
    w.store
        .read(move |c| contexts::context_config(c, id))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_late_report_of_an_older_run_does_not_overwrite_a_newer_session() {
    let w = world().await;
    let (agent, _) = w.builder;
    more_issues(&w, 1).await;
    let ctx = make(&w, agent, "UI").await.id;
    let older = start_run(&w, agent, 1, Some(ctx)).await.run.id;
    end_run(&w, older).await;
    let newer = start_run(&w, agent, 2, Some(ctx)).await.run.id;
    assert!(older < newer);
    w.store
        .write(move |tx| contexts::record_use(tx, 300, ctx, older, Some("first")))
        .await
        .unwrap();
    w.store
        .write(move |tx| contexts::record_use(tx, 310, ctx, newer, Some("second")))
        .await
        .unwrap();
    // The finish event of the older run arrives again, late.
    w.store
        .write(move |tx| contexts::record_use(tx, 320, ctx, older, Some("first")))
        .await
        .unwrap();
    w.store
        .write(move |tx| contexts::mark_instructions_sent(tx, ctx, older, 7))
        .await
        .unwrap();
    let kept = context_of(&w, ctx).await;
    assert_eq!(kept.session_ref.as_deref(), Some("second"));
    assert_eq!(kept.last_run_id, Some(newer));
    assert_eq!(kept.last_used, Some(310));
    assert_eq!(kept.instructions_sent_version, 0, "nor the version sent");
    // The same run may repeat its own report.
    w.store
        .write(move |tx| contexts::record_use(tx, 330, ctx, newer, Some("second")))
        .await
        .unwrap();
    assert_eq!(
        context_of(&w, ctx).await.session_ref.as_deref(),
        Some("second")
    );
}

#[tokio::test]
async fn only_a_person_approves_and_only_the_version_they_read() {
    let w = world().await;
    let (agent, agent_user) = w.builder;
    let written = w
        .store
        .write(move |tx| {
            create_context(
                tx,
                10,
                &agent_principal(agent_user),
                agent,
                NewContext {
                    name: "self-written".into(),
                    instructions: Some("Be quick.".into()),
                },
            )
        })
        .await
        .unwrap();
    assert!(!written.instructions_approved, "an agent wrote it");
    assert_eq!(written.instructions_by.kind, "agent");
    let id = written.id;

    let refused = w
        .store
        .write(move |tx| {
            contexts::approve_instructions(tx, 20, &agent_principal(agent_user), id, 1)
        })
        .await
        .unwrap_err();
    assert!(matches!(rejection(refused), Rejection::Forbidden(_)));
    let stale = w
        .store
        .write(move |tx| contexts::approve_instructions(tx, 20, &member(), id, 2))
        .await
        .unwrap_err();
    assert!(matches!(rejection(stale), Rejection::Conflict(_)));
    assert!(!context_of(&w, id).await.instructions_approved);

    let approved = w
        .store
        .write(move |tx| contexts::approve_instructions(tx, 30, &member(), id, 1))
        .await
        .unwrap();
    assert!(approved.instructions_approved);
    assert_eq!(approved.instructions_approved_by.unwrap().id, 2);
    let again = w
        .store
        .write(move |tx| contexts::approve_instructions(tx, 31, &owner(), id, 1))
        .await
        .unwrap();
    assert_eq!(
        again.instructions_approved_by.unwrap().id,
        2,
        "the first approval stands"
    );
    let approvals = context_events(&w.store)
        .await
        .into_iter()
        .filter(|e| e.kind == "agent_context.instructions_approved")
        .count();
    assert_eq!(approvals, 1, "approving what is approved writes no event");

    // The next edit by the agent is a new version and waits again.
    let edited = w
        .store
        .write(move |tx| {
            contexts::update_context(
                tx,
                40,
                &agent_principal(agent_user),
                id,
                ContextPatch {
                    name: None,
                    instructions: Some("Be slow.".into()),
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(edited.instructions_version, 2);
    assert!(!edited.instructions_approved);
    assert!(edited.instructions_approved_by.is_none());

    // What a person wrote needs no approval.
    let by_person = w
        .store
        .write(move |tx| {
            create_context(
                tx,
                50,
                &owner(),
                agent,
                NewContext {
                    name: "by hand".into(),
                    instructions: Some("Hello".into()),
                },
            )
        })
        .await
        .unwrap();
    assert!(by_person.instructions_approved);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn instructions_go_out_with_a_fresh_session_and_after_an_edit_only() {
    let w = world().await;
    let (agent, agent_user) = w.builder;
    let ctx = w
        .store
        .write(move |tx| {
            create_context(
                tx,
                10,
                &owner(),
                agent,
                NewContext {
                    name: "UI".into(),
                    instructions: Some("Use tabs.".into()),
                },
            )
        })
        .await
        .unwrap()
        .id;
    let plan = contexts::plan_start(&context_of(&w, ctx).await);
    assert!(!plan.resume);
    assert_eq!(plan.instructions, Some(("Use tabs.".to_string(), 1)));
    assert_eq!(plan.note, None);

    // The first run sent them and left a session.
    let run = start_run(&w, agent, 1, Some(ctx)).await.run.id;
    w.store
        .write(move |tx| {
            contexts::mark_instructions_sent(tx, ctx, run, 1)?;
            contexts::record_use(tx, 20, ctx, run, Some("s1")).map(|_| ())
        })
        .await
        .unwrap();
    let plan = contexts::plan_start(&context_of(&w, ctx).await);
    assert!(plan.resume);
    assert_eq!(
        plan.instructions, None,
        "not repeated for a resumed session"
    );

    // An edit by a person is sent again, once.
    w.store
        .write(move |tx| {
            contexts::update_context(
                tx,
                30,
                &member(),
                ctx,
                ContextPatch {
                    name: None,
                    instructions: Some("Use spaces.".into()),
                },
            )
        })
        .await
        .unwrap();
    let plan = contexts::plan_start(&context_of(&w, ctx).await);
    assert!(plan.resume);
    assert_eq!(plan.instructions, Some(("Use spaces.".to_string(), 2)));

    // An edit by the agent is held back and the run is told so.
    w.store
        .write(move |tx| {
            contexts::update_context(
                tx,
                40,
                &agent_principal(agent_user),
                ctx,
                ContextPatch {
                    name: None,
                    instructions: Some("Use anything.".into()),
                },
            )
        })
        .await
        .unwrap();
    let plan = contexts::plan_start(&context_of(&w, ctx).await);
    assert_eq!(plan.instructions, None);
    assert!(plan.note.unwrap().contains("approval"));
    // Without any text there is nothing to send or to say.
    let empty = make(&w, agent, "empty").await;
    let plan = contexts::plan_start(&empty);
    assert_eq!((plan.instructions, plan.note), (None, None));
}

#[tokio::test]
async fn a_restart_drops_the_session_counts_it_and_logs_it_without_the_session() {
    let w = world().await;
    let (agent, _) = w.builder;
    let ctx = make(&w, agent, "UI").await.id;
    let run = start_run(&w, agent, 1, Some(ctx)).await.run.id;
    w.store
        .write(move |tx| {
            contexts::mark_instructions_sent(tx, ctx, run, 1)?;
            contexts::record_use(tx, 20, ctx, run, Some(SECRET)).map(|_| ())
        })
        .await
        .unwrap();
    let restarted = w
        .store
        .write(move |tx| contexts::restart_context(tx, 30, ctx, run))
        .await
        .unwrap();
    assert!(!restarted.has_session);
    assert_eq!(restarted.restarts, 1);
    assert_eq!(restarted.restarted_at, Some(30));
    assert_eq!(restarted.instructions_sent_version, 0);
    let events: Vec<Event> = context_events(&w.store)
        .await
        .into_iter()
        .filter(|e| e.kind == "agent_context.restarted")
        .collect();
    assert_eq!(events.len(), 1);
    assert!(!events[0].payload.to_string().contains(SECRET));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_second_run_of_a_busy_context_waits_with_a_reason_and_starts_after_the_first() {
    let w = world().await;
    let (agent, _) = w.builder;
    more_issues(&w, 2).await;
    w.store
        .write(move |tx| {
            agents::update_agent(
                tx,
                5,
                &owner(),
                agent,
                AgentPatch {
                    max_concurrent: Some(4),
                    ..AgentPatch::default()
                },
            )
            .map(|_| ())
        })
        .await
        .unwrap();
    let ctx = make(&w, agent, "UI").await.id;
    let first = start_run(&w, agent, 1, Some(ctx)).await;
    assert_eq!(first.run.status, RunStatus::Starting);
    assert_eq!(first.run.context_id, Some(ctx));
    let second = start_run(&w, agent, 2, Some(ctx)).await;
    assert_eq!(second.run.status, RunStatus::Queued, "limits had room");
    assert_eq!(second.run.context_id, Some(ctx));
    // A run without that context is not held back by it.
    let other = start_run(&w, agent, 3, None).await;
    assert_eq!(other.run.status, RunStatus::Starting);

    let queue = w.store.read(|c| queue_view(c, None, None)).await.unwrap();
    assert_eq!(queue.queued.len(), 1);
    assert_eq!(queue.queued[0].run_id, second.run.id);
    assert_eq!(queue.queued[0].waiting_on, "context");
    assert_eq!(queue.queued[0].reason, CONTEXT_BUSY);

    assert_eq!(promoted(&w).await, 0, "the context is still busy");
    end_run(&w, first.run.id).await;
    assert_eq!(promoted(&w).await, 1);
    let started = w
        .store
        .read(move |c| get_run(c, second.run.id))
        .await
        .unwrap()
        .run;
    assert_eq!(started.status, RunStatus::Starting);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_single_context_agent_uses_its_one_context_and_a_named_one_must_be_its_own() {
    let w = world().await;
    let (builder, _) = w.builder;
    let (coordinator, _) = w.coordinator;
    more_issues(&w, 2).await;
    w.store
        .write(move |tx| {
            agents::update_agent(
                tx,
                50,
                &owner(),
                coordinator,
                AgentPatch {
                    context_mode: Some("single".into()),
                    ..AgentPatch::default()
                },
            )
            .map(|_| ())
        })
        .await
        .unwrap();
    let first = start_run(&w, coordinator, 1, None).await;
    let ctx = first.run.context_id.expect("the single context is used");
    end_run(&w, first.run.id).await;
    let second = start_run(&w, coordinator, 2, None).await;
    assert_eq!(second.run.context_id, Some(ctx));
    let made = context_of(&w, ctx).await;
    assert_eq!(made.name, "main");
    assert_eq!(made.created_by.kind, "agent");
    let list = w
        .store
        .read(move |c| contexts::list_contexts(c, &owner(), coordinator, true))
        .await
        .unwrap();
    assert_eq!(list.len(), 1);

    // A multi-context agent runs without one unless it is named.
    let plain = start_run(&w, builder, 3, None).await;
    assert_eq!(plain.run.context_id, None);
    end_run(&w, plain.run.id).await;
    let theirs = w
        .store
        .write(move |tx| create_run_with(tx, 100, None, new_run(builder, 3), Some(ctx)))
        .await
        .unwrap_err();
    assert!(matches!(rejection(theirs), Rejection::Invalid(_)));
    let own = make(&w, builder, "UI").await.id;
    w.store
        .write(move |tx| contexts::archive_context(tx, 60, &owner(), own))
        .await
        .unwrap();
    let archived = w
        .store
        .write(move |tx| create_run_with(tx, 100, None, new_run(builder, 3), Some(own)))
        .await
        .unwrap_err();
    assert!(matches!(rejection(archived), Rejection::Conflict(_)));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn migration_adds_the_resume_columns_to_a_populated_version_twenty_four_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let v24 =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..24]).unwrap();
    assert_eq!(v24.schema_version(), 24);
    v24.close().await;
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner'),
                                                       (3, 'bot', 'agent', 'agent');
         INSERT INTO project (id, key, name, created, next_issue_number) VALUES (1, 'AA', 'First', 10, 2);
         INSERT INTO \"column\" (id, project_id, name, state_type, position)
             VALUES (1, 1, 'Todo', 'unstarted', 0);
         INSERT INTO issue_type (id, project_id, name) VALUES (1, 1, 'Task');
         INSERT INTO issue (id, project_id, number, type_id, column_id, title, position, created, updated)
             VALUES (1, 1, 1, 1, 1, 'one', 1.0, 1, 1);
         INSERT INTO agent (id, user_id, command, created, updated) VALUES (1, 3, 'x', 1, 1);
         INSERT INTO run (id, agent_id, issue_id, project_id, reason, status, boot_id, message,
                          created, started, finished)
             VALUES (8, 1, 1, 1, 'manual', 'succeeded', 'old', 'again', 13, 14, 20);
         INSERT INTO agent_context (id, agent_id, name, created_by, created, updated, session_ref,
                                    instructions, instructions_version, instructions_by)
             VALUES (1, 1, 'by hand', 1, 1, 1, 'kept-session', 'text', 3, 1),
                    (2, 1, 'by agent', 3, 1, 1, NULL, 'text', 2, 3);",
    )
    .unwrap();
    drop(raw);

    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    let run = store.read(|c| get_run(c, 8)).await.unwrap().run;
    assert_eq!(
        (run.context_id, run.context_resumed, run.context_note),
        (None, false, None)
    );
    let (by_hand, by_agent) = store
        .read(|c| {
            Ok((
                contexts::context_config(c, 1)?,
                contexts::context_config(c, 2)?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(by_hand.session_ref.as_deref(), Some("kept-session"));
    assert_eq!(
        (by_hand.instructions_sent_version, by_hand.restarts),
        (0, 0)
    );
    assert!(by_hand.instructions_approved, "a person wrote it");
    assert!(!by_agent.instructions_approved, "an agent wrote it");
    store.close().await;
}

#[tokio::test]
async fn a_review_neither_resumes_the_saved_session_nor_replaces_it() {
    let w = world().await;
    let (agent, _) = w.builder;
    let ctx = make(&w, agent, "UI").await.id;
    let built = start_run(&w, agent, 1, Some(ctx)).await.run.id;
    w.store
        .write(move |tx| contexts::record_use(tx, 20, ctx, built, Some("built")))
        .await
        .unwrap();
    end_run(&w, built).await;

    // What makes each a review: a block's key, its message, being a restart
    // of a review, and being asked for by a review request.
    for mark in [
        "workflow_link = 'review'",
        "workflow_link = 'link', workflow_message = 'Review the result'",
        "restart_of = (SELECT MAX(id) FROM run r WHERE r.id < run.id)",
        "trigger_event_id = (SELECT MAX(id) FROM event WHERE kind = 'review.opened')",
    ] {
        let review = start_run(&w, agent, 1, Some(ctx)).await.run.id;
        w.store
            .write(move |tx| {
                if mark.starts_with("trigger") {
                    tx.execute(
                        "INSERT INTO event (time, entity_kind, entity_id, kind, payload_json)
                         VALUES (25, 'review', 1, 'review.opened', '{}')",
                        [],
                    )?;
                }
                tx.execute(&format!("UPDATE run SET {mark} WHERE id = ?1"), [review])?;
                let context = contexts::context_config(tx, ctx)?;
                let plan = contexts::plan_run(tx, &context, review)?;
                assert!(!plan.resume, "{mark}");
                assert!(plan.note.is_some_and(|n| n.contains("fresh session")));
                contexts::record_use(tx, 30, ctx, review, Some("reviewed"))?;
                contexts::mark_standing_sent(tx, ctx, review, "seen by the review")?;
                assert_eq!(contexts::standing_sent(tx, ctx)?, None, "{mark}");
                Ok(())
            })
            .await
            .unwrap();
        end_run(&w, review).await;
    }

    // Sent back: the build's own session, also when its message names a review.
    let back = start_run(&w, agent, 1, Some(ctx)).await.run.id;
    let resumed = w
        .store
        .write(move |tx| {
            tx.execute(
                "UPDATE run SET workflow_link = 'build',
                        workflow_message = 'Build it and leave it for review' WHERE id = ?1",
                [back],
            )?;
            let context = contexts::context_config(tx, ctx)?;
            Ok((
                contexts::plan_run(tx, &context, back)?.resume,
                context.session_ref,
            ))
        })
        .await
        .unwrap();
    assert_eq!(resumed, (true, Some("built".to_string())));
}
