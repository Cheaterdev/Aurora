//! What the settings page relies on: deleting a context, what a context has
//! been used for, the history of its instructions and the preview text.

use super::resume::{end_run, more_issues, start_run};
use super::*;
use crate::contexts::{delete_context, instruction_history, usage_of_agent};
use crate::prompt::{ContextLayer, render_context_layer};
use crate::runs::{Outcome, RunStatus, Usage as RunUsage, finish_run, get_run};

async fn delete(w: &World, who: Principal, id: i64) -> Result<(), StoreError> {
    w.store
        .write(move |tx| delete_context(tx, 900, &who, id))
        .await
}

async fn finish_with_cost(w: &World, run: i64, cost: Option<i64>) {
    w.store
        .write(move |tx| {
            let mut outcome = Outcome::new(RunStatus::Succeeded);
            outcome.usage = Some(RunUsage {
                cost_micros: cost,
                input_tokens: Some(10),
                ..RunUsage::default()
            });
            finish_run(tx, 200, None, run, outcome)
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_never_used_context_can_be_deleted_and_the_event_is_logged() {
    let w = world().await;
    let (agent, _) = w.builder;
    let id = make(&w, agent, "UI").await.id;
    delete(&w, owner(), id).await.unwrap();
    let err = w
        .store
        .read(move |c| contexts::context_config(c, id))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::NotFound(_)));
    let events = context_events(&w.store).await;
    let last = events.last().unwrap();
    assert_eq!(last.kind, "agent_context.deleted");
    assert_eq!(last.entity_id, id);
    assert_eq!(last.payload["name"], "UI");
    assert_eq!(last.actor, Some(1));
    // The log still replays: the check includes the delete.
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_used_context_must_be_archived_first() {
    let w = world().await;
    let (agent, _) = w.builder;
    let id = make(&w, agent, "UI").await.id;
    let run = start_run(&w, agent, 1, Some(id)).await.run.id;
    end_run(&w, run).await;
    let err = delete(&w, owner(), id).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));
    w.store
        .write(move |tx| contexts::archive_context(tx, 300, &owner(), id))
        .await
        .unwrap();
    delete(&w, owner(), id).await.unwrap();
}

#[tokio::test]
async fn delete_is_refused_while_a_run_of_the_context_is_going() {
    let w = world().await;
    let (agent, _) = w.builder;
    let id = make(&w, agent, "UI").await.id;
    start_run(&w, agent, 1, Some(id)).await;
    // Archived, but its run is still going.
    w.store
        .write(move |tx| contexts::archive_context(tx, 300, &owner(), id))
        .await
        .unwrap();
    let err = delete(&w, owner(), id).await.unwrap_err();
    let Rejection::Conflict(why) = rejection(err) else {
        panic!("expected a conflict");
    };
    assert!(why.contains("waiting or going"), "{why}");
    assert!(
        w.store
            .read(move |c| contexts::context_config(c, id))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn runs_keep_the_name_of_a_deleted_context() {
    let w = world().await;
    let (agent, _) = w.builder;
    let id = make(&w, agent, "Old work").await.id;
    let run = start_run(&w, agent, 1, Some(id)).await.run.id;
    end_run(&w, run).await;
    w.store
        .write(move |tx| contexts::archive_context(tx, 300, &owner(), id))
        .await
        .unwrap();
    delete(&w, owner(), id).await.unwrap();
    let detail = w.store.read(move |c| get_run(c, run)).await.unwrap();
    assert_eq!(detail.run.context_id, None);
    assert_eq!(
        detail.run.context_name.as_deref(),
        Some("deleted context Old work")
    );
    checks_green(&w.store).await;
}

#[tokio::test]
async fn delete_follows_the_write_permissions() {
    let w = world().await;
    let (builder, builder_user) = w.builder;
    let (coordinator, coordinator_user) = w.coordinator;
    let mine = make(&w, builder, "mine").await.id;
    let theirs = make(&w, coordinator, "theirs").await.id;
    // The builder agent may manage its own contexts, not another agent's.
    delete(&w, agent_principal(builder_user), theirs)
        .await
        .unwrap_err();
    // The coordinator may not manage contexts at all.
    let err = delete(&w, agent_principal(coordinator_user), theirs)
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Forbidden(_)));
    delete(&w, agent_principal(builder_user), mine)
        .await
        .unwrap();
    delete(&w, member(), theirs).await.unwrap();
}

#[tokio::test]
async fn usage_sums_the_cost_the_runs_reported() {
    let w = world().await;
    let (agent, _) = w.builder;
    more_issues(&w, 3).await;
    let none = make(&w, agent, "none").await.id;
    let all = make(&w, agent, "all").await.id;
    let some = make(&w, agent, "some").await.id;
    let _ = none;
    let a = start_run(&w, agent, 1, Some(all)).await.run.id;
    finish_with_cost(&w, a, Some(1_500_000)).await;
    let b = start_run(&w, agent, 2, Some(all)).await.run.id;
    finish_with_cost(&w, b, Some(500_000)).await;
    let c = start_run(&w, agent, 3, Some(some)).await.run.id;
    finish_with_cost(&w, c, Some(250_000)).await;
    let d = start_run(&w, agent, 4, Some(some)).await.run.id;
    finish_with_cost(&w, d, None).await;
    let usage = w
        .store
        .read(move |c| usage_of_agent(c, &owner(), agent))
        .await
        .unwrap();
    let of = |id: i64| usage.iter().find(|u| u.context_id == id).unwrap();
    assert_eq!((of(none).runs, of(none).runs_with_cost), (0, 0));
    assert_eq!(of(all).runs, 2);
    assert_eq!(
        (of(all).runs_with_cost, of(all).cost_micros),
        (2, 2_000_000)
    );
    assert_eq!((of(some).runs, of(some).runs_with_cost), (2, 1));
    assert_eq!(of(some).cost_micros, 250_000);
    // Newest issue first; the issues are TRK-3 and TRK-4 for `some`.
    assert_eq!(
        of(some).issues,
        vec![("TRK".to_string(), 4), ("TRK".to_string(), 3)]
    );
    assert_eq!(of(some).issue_count, 2);
}

#[tokio::test]
async fn usage_lists_at_most_five_issues_and_counts_all() {
    let w = world().await;
    let (agent, _) = w.builder;
    more_issues(&w, 6).await;
    let id = make(&w, agent, "busy").await.id;
    for number in 1..=7 {
        let run = start_run(&w, agent, number, Some(id)).await.run.id;
        end_run(&w, run).await;
    }
    let usage = w
        .store
        .read(move |c| usage_of_agent(c, &owner(), agent))
        .await
        .unwrap();
    assert_eq!(usage[0].issues.len(), 5);
    assert_eq!(usage[0].issue_count, 7);
    assert_eq!(usage[0].issues[0].1, 7);
}

#[tokio::test]
async fn an_agent_reads_only_its_own_usage() {
    let w = world().await;
    let (builder, _) = w.builder;
    let (_, coordinator_user) = w.coordinator;
    let err = w
        .store
        .read(move |c| usage_of_agent(c, &agent_principal(coordinator_user), builder))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Forbidden(_)));
}

#[tokio::test]
async fn the_history_lists_each_version_with_its_author() {
    let w = world().await;
    let (agent, _) = w.builder;
    let id = make(&w, agent, "UI").await.id;
    for (user, text, now) in [(owner(), "one", 20), (member(), "two", 30)] {
        w.store
            .write(move |tx| {
                contexts::update_context(
                    tx,
                    now,
                    &user,
                    id,
                    ContextPatch {
                        name: None,
                        instructions: Some(text.into()),
                    },
                )
            })
            .await
            .unwrap();
    }
    let history = w
        .store
        .read(move |c| instruction_history(c, &owner(), id, 10))
        .await
        .unwrap();
    let seen: Vec<(i64, &str)> = history.iter().map(|r| (r.version, r.by.as_str())).collect();
    assert_eq!(seen, vec![(3, "member"), (2, "owner"), (1, "owner")]);
    let limited = w
        .store
        .read(move |c| instruction_history(c, &owner(), id, 2))
        .await
        .unwrap();
    assert_eq!(limited.len(), 2);
}

#[tokio::test]
async fn the_preview_is_the_block_a_run_puts_in_its_first_message() {
    let layer = ContextLayer {
        name: "UI".into(),
        resumed: false,
        instructions: Some("Use the design tokens.".into()),
        standing_sent: None,
    };
    let text = render_context_layer(&layer).unwrap();
    assert!(
        text.contains("Your context for this task is \"UI\"."),
        "{text}"
    );
    assert!(text.contains("## Instructions for this context"), "{text}");
    assert!(text.contains("Use the design tokens."), "{text}");
    // The same text a run starts with: the built-in template places this block.
    let w = world().await;
    let (agent, _) = w.builder;
    let again = layer.clone();
    let rendered = w
        .store
        .read(move |c| {
            crate::prompt::render_prompt_with(
                c,
                1_000,
                &crate::prompt::PromptRequest {
                    agent_id: agent,
                    project: "TRK",
                    number: 1,
                    trigger: crate::prompt::TriggerCtx {
                        kind: crate::prompt::TriggerKind::Manual,
                        comment_id: None,
                        actor_id: None,
                    },
                    workdir: None,
                    branch: None,
                    run_id: None,
                    public_url: None,
                    override_template: Some("{{context.name}}"),
                },
                Some(&again),
            )
        })
        .await
        .unwrap();
    // A template that places no `context.*` variable gets the block in front.
    let unplaced = w
        .store
        .read(move |c| {
            crate::prompt::render_prompt_with(
                c,
                1_000,
                &crate::prompt::PromptRequest {
                    agent_id: agent,
                    project: "TRK",
                    number: 1,
                    trigger: crate::prompt::TriggerCtx {
                        kind: crate::prompt::TriggerKind::Manual,
                        comment_id: None,
                        actor_id: None,
                    },
                    workdir: None,
                    branch: None,
                    run_id: None,
                    public_url: None,
                    override_template: Some("task"),
                },
                Some(&layer),
            )
        })
        .await
        .unwrap();
    assert_eq!(rendered.text.trim(), "UI");
    assert_eq!(unplaced.text, format!("{}\ntask", text.trim_end()));
}

#[tokio::test]
async fn migration_lets_a_populated_version_twenty_six_database_delete_contexts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let v26 =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..26]).unwrap();
    assert_eq!(v26.schema_version(), 26);
    v26.close().await;
    let raw = rusqlite::Connection::open(&path).unwrap();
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
         INSERT INTO agent_context (id, agent_id, name, status, created_by, created, updated,
                                    instructions_by)
             VALUES (1, 1, 'kept', 'archived', 1, 1, 1, 1);
         INSERT INTO run (id, agent_id, issue_id, project_id, reason, status, boot_id, message,
                          created, started, finished, context_id)
             VALUES (8, 1, 1, 1, 'manual', 'succeeded', 'old', 'again', 13, 14, 20, 1);",
    )
    .unwrap();
    drop(raw);

    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    let run = store.read(|c| get_run(c, 8)).await.unwrap().run;
    assert_eq!(run.context_name.as_deref(), Some("kept"));
    store
        .write(|tx| delete_context(tx, 900, &owner(), 1))
        .await
        .unwrap();
    let run = store.read(|c| get_run(c, 8)).await.unwrap().run;
    assert_eq!(run.context_id, None);
    assert_eq!(run.context_name.as_deref(), Some("deleted context kept"));
}
