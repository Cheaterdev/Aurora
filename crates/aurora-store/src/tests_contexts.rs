//! Agent contexts: storage, names, versions, events, permissions, limits and
//! the migration.

use rusqlite::Connection;

use crate::agents::{self, AgentPatch, NewAgent};
use crate::auth::{Principal, Role, Scope};
use crate::contexts::{
    self, ContextPatch, MAX_INSTRUCTIONS_CHARS, MAX_NAME_CHARS, NewContext, create_context,
};
use crate::events::{self, Event, EventFilter};
use crate::invariants;
use crate::migrations::MIGRATIONS;
use crate::projects::Rejection;
use crate::runs::{NewRun, RunReason, create_run};
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::projects;
use crate::{OpenOptions, Store, StoreError};

mod manage;
mod resume;
mod rules;

const SECRET: &str = "SENTINEL-session-secret";

fn owner() -> Principal {
    Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

fn member() -> Principal {
    Principal {
        user_id: 2,
        role: Role::Member,
        scope: Scope::Write,
    }
}

fn agent_principal(user_id: i64) -> Principal {
    Principal {
        user_id,
        role: Role::Agent,
        scope: Scope::Write,
    }
}

fn rejection(err: StoreError) -> Rejection {
    match err {
        StoreError::Rejected(r) => r,
        other => panic!("expected a rejection, got {other}"),
    }
}

fn named(name: &str) -> NewContext {
    NewContext {
        name: name.into(),
        instructions: None,
    }
}

/// An owner (1), a member (2), project TRK with one issue, and two agents:
/// `builder` (may manage contexts) and `coordinator` (may not). Returns the
/// store and the two agents' ids and user ids.
struct World {
    _dir: tempfile::TempDir,
    store: Store,
    builder: (i64, i64),
    coordinator: (i64, i64),
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (builder, coordinator) = store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                     (1, 'owner', 'human', 'owner'),
                     (2, 'member', 'human', 'member');",
            )?;
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_issue_type(tx, 1, "TRK", "Task")?;
            issues::create_issue(
                tx,
                2,
                "TRK",
                NewIssue {
                    title: "one".into(),
                    ..NewIssue::default()
                },
            )?;
            let make = |tx: &rusqlite::Transaction<'_>, name: &str, manage: bool| {
                agents::create_agent(
                    tx,
                    3,
                    &owner(),
                    NewAgent {
                        name: Some(name.into()),
                        command: "x".into(),
                        projects: vec!["TRK".into()],
                        manage_contexts: Some(manage),
                        ..NewAgent::default()
                    },
                )
                .map(|a| (a.id, a.user_id))
            };
            Ok((make(tx, "builder", true)?, make(tx, "coordinator", false)?))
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

async fn make(w: &World, agent: i64, name: &str) -> contexts::Context {
    let name = name.to_string();
    w.store
        .write(move |tx| create_context(tx, 10, &owner(), agent, named(&name)))
        .await
        .unwrap()
}

async fn context_events(store: &Store) -> Vec<Event> {
    store
        .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.entity_kind == "agent_context")
        .collect()
}

async fn checks_green(store: &Store) {
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
}

#[tokio::test]
async fn migration_adds_contexts_to_a_populated_version_twenty_two_database() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let v22 =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..22]).unwrap();
    assert_eq!(v22.schema_version(), 22);
    v22.close().await;
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner'),
                                                       (3, 'bot', 'agent', 'agent');
         INSERT INTO agent (id, user_id, command, created, updated) VALUES (1, 3, 'x', 1, 1);",
    )
    .unwrap();
    drop(raw);

    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    let agent = store.read(|c| agents::agent_config(c, 1)).await.unwrap();
    assert_eq!(agent.context_mode, "multi");
    assert!(!agent.manage_contexts);
    let none = store
        .read(|c| contexts::list_contexts(c, &owner(), 1, true))
        .await
        .unwrap();
    assert!(none.is_empty());
    // The hand-made agent row has no event, so the checker is not run here.
}

#[tokio::test]
async fn creating_records_the_context_its_author_and_one_event() {
    let w = world().await;
    let (agent, _) = w.builder;
    let made = w
        .store
        .write(move |tx| {
            create_context(
                tx,
                10,
                &member(),
                agent,
                NewContext {
                    name: "  UI  ".into(),
                    instructions: Some("Work on the UI.".into()),
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(made.name, "UI");
    assert_eq!(made.status, "active");
    assert_eq!(made.created_by.name, "member");
    assert_eq!(made.created_by.kind, "human");
    assert_eq!(made.instructions, "Work on the UI.");
    assert_eq!(made.instructions_version, 1);
    assert_eq!(made.instructions_by.id, 2);
    assert!(!made.has_session);
    assert_eq!((made.last_used, made.last_run_id), (None, None));

    let events = context_events(&w.store).await;
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, "agent_context.created");
    assert_eq!(events[0].actor, Some(2));
    assert_eq!(events[0].entity_id, made.id);
    assert_eq!(events[0].payload["instructions_chars"], 15);
    assert!(!events[0].payload.to_string().contains("Work on the UI"));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn names_are_unique_per_agent_not_across_agents() {
    let w = world().await;
    make(&w, w.builder.0, "UI").await;
    make(&w, w.coordinator.0, "UI").await;
    let agent = w.builder.0;
    let again = w
        .store
        .write(move |tx| create_context(tx, 11, &owner(), agent, named("UI")))
        .await;
    assert!(matches!(
        rejection(again.unwrap_err()),
        Rejection::Conflict(_)
    ));
    let other = make(&w, agent, "Core").await;
    let clash = w
        .store
        .write(move |tx| {
            contexts::update_context(
                tx,
                12,
                &owner(),
                other.id,
                ContextPatch {
                    name: Some("UI".into()),
                    ..ContextPatch::default()
                },
            )
        })
        .await;
    assert!(matches!(
        rejection(clash.unwrap_err()),
        Rejection::Conflict(_)
    ));
    // The refused rename left nothing behind.
    let kinds: Vec<String> = context_events(&w.store)
        .await
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert!(!kinds.contains(&"agent_context.renamed".to_string()));
    for bad in ["", "   ", "tab\tname"] {
        let name = bad.to_string();
        let result = w
            .store
            .write(move |tx| create_context(tx, 13, &owner(), agent, named(&name)))
            .await;
        assert!(matches!(
            rejection(result.unwrap_err()),
            Rejection::Invalid(_)
        ));
    }
    let long = "x".repeat(MAX_NAME_CHARS + 1);
    let result = w
        .store
        .write(move |tx| create_context(tx, 13, &owner(), agent, named(&long)))
        .await;
    assert!(matches!(
        rejection(result.unwrap_err()),
        Rejection::Invalid(_)
    ));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_failed_change_leaves_neither_row_nor_event() {
    let w = world().await;
    let agent = w.builder.0;
    let before = context_events(&w.store).await.len();
    let result: Result<(), StoreError> = w
        .store
        .write(move |tx| {
            create_context(tx, 10, &owner(), agent, named("UI"))?;
            Err(StoreError::Panicked)
        })
        .await;
    assert!(result.is_err());
    let rows = w
        .store
        .read(move |c| contexts::list_contexts(c, &owner(), agent, true))
        .await
        .unwrap();
    assert!(rows.is_empty());
    assert_eq!(context_events(&w.store).await.len(), before);
}

#[tokio::test]
async fn editing_instructions_raises_the_version_only_when_the_text_changes() {
    let w = world().await;
    let (agent, agent_user) = w.builder;
    let ctx = make(&w, agent, "UI").await;
    let id = ctx.id;
    let edit = |text: &'static str, who: Principal, at: i64| {
        let store = w.store.clone();
        async move {
            store
                .write(move |tx| {
                    contexts::update_context(
                        tx,
                        at,
                        &who,
                        id,
                        ContextPatch {
                            instructions: Some(text.into()),
                            ..ContextPatch::default()
                        },
                    )
                })
                .await
                .unwrap()
        }
    };
    let second = edit("one", owner(), 20).await;
    assert_eq!(second.instructions_version, 2);
    assert_eq!(second.instructions_by.kind, "human");
    let same = edit("one", owner(), 21).await;
    assert_eq!(same.instructions_version, 2);
    assert_eq!(same.updated, 20, "an unchanged edit touches nothing");
    // An agent with the permission edits its own context and is recorded.
    let third = edit("two", agent_principal(agent_user), 22).await;
    assert_eq!(third.instructions_version, 3);
    assert_eq!(third.instructions_by.id, agent_user);
    assert_eq!(third.instructions_by.kind, "agent");
    assert_eq!(third.created_by.id, 1, "the creator stays");

    let changed: Vec<Event> = context_events(&w.store)
        .await
        .into_iter()
        .filter(|e| e.kind == "agent_context.instructions_changed")
        .collect();
    assert_eq!(changed.len(), 2);
    assert_eq!(changed[1].payload["version"], 3);
    assert_eq!(changed[1].actor, Some(agent_user));
    assert!(!changed[1].payload.to_string().contains("two"));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn renaming_and_archiving_write_events_and_a_repeat_writes_none() {
    let w = world().await;
    let agent = w.builder.0;
    let ctx = make(&w, agent, "UI").await;
    let id = ctx.id;
    w.store
        .write(move |tx| {
            contexts::update_context(
                tx,
                20,
                &member(),
                id,
                ContextPatch {
                    name: Some("Front".into()),
                    ..ContextPatch::default()
                },
            )
        })
        .await
        .unwrap();
    for at in [21, 22] {
        let archived = w
            .store
            .write(move |tx| contexts::archive_context(tx, at, &owner(), id))
            .await
            .unwrap();
        assert_eq!(archived.status, "archived");
        assert_eq!(archived.name, "Front");
    }
    let kinds: Vec<String> = context_events(&w.store)
        .await
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            "agent_context.created",
            "agent_context.renamed",
            "agent_context.archived"
        ]
    );
    // Archived contexts are hidden from the default list and read-only.
    let active = w
        .store
        .read(move |c| contexts::list_contexts(c, &owner(), agent, false))
        .await
        .unwrap();
    assert!(active.is_empty());
    let edit = w
        .store
        .write(move |tx| {
            contexts::update_context(
                tx,
                30,
                &owner(),
                id,
                ContextPatch {
                    instructions: Some("x".into()),
                    ..ContextPatch::default()
                },
            )
        })
        .await;
    assert!(matches!(
        rejection(edit.unwrap_err()),
        Rejection::Conflict(_)
    ));
    // The name of an archived context can be freed by renaming it.
    make_again(&w, agent).await;
    checks_green(&w.store).await;
}

async fn make_again(w: &World, agent: i64) {
    let clash = w
        .store
        .write(move |tx| create_context(tx, 40, &owner(), agent, named("Front")))
        .await;
    assert!(
        matches!(rejection(clash.unwrap_err()), Rejection::Conflict(_)),
        "an archived context keeps its name"
    );
}

#[tokio::test]
async fn instructions_have_a_size_cap() {
    let w = world().await;
    let agent = w.builder.0;
    let at_cap = "é".repeat(MAX_INSTRUCTIONS_CHARS);
    let ok = w
        .store
        .write(move |tx| {
            create_context(
                tx,
                10,
                &owner(),
                agent,
                NewContext {
                    name: "a".into(),
                    instructions: Some(at_cap),
                },
            )
        })
        .await
        .unwrap();
    let over = "x".repeat(MAX_INSTRUCTIONS_CHARS + 1);
    let id = ok.id;
    let created = w
        .store
        .write({
            let over = over.clone();
            move |tx| {
                create_context(
                    tx,
                    11,
                    &owner(),
                    agent,
                    NewContext {
                        name: "b".into(),
                        instructions: Some(over),
                    },
                )
            }
        })
        .await;
    assert!(matches!(
        rejection(created.unwrap_err()),
        Rejection::Invalid(_)
    ));
    let edited = w
        .store
        .write(move |tx| {
            contexts::update_context(
                tx,
                12,
                &owner(),
                id,
                ContextPatch {
                    instructions: Some(over),
                    ..ContextPatch::default()
                },
            )
        })
        .await;
    assert!(matches!(
        rejection(edited.unwrap_err()),
        Rejection::Invalid(_)
    ));
}

#[tokio::test]
async fn agents_need_the_permission_and_only_touch_their_own_contexts() {
    let w = world().await;
    let (builder, builder_user) = w.builder;
    let (coordinator, coordinator_user) = w.coordinator;
    let theirs = make(&w, coordinator, "main").await;

    // With the permission: creates its own, and the author is the agent.
    let own = w
        .store
        .write(move |tx| {
            create_context(tx, 10, &agent_principal(builder_user), builder, named("UI"))
        })
        .await
        .unwrap();
    assert_eq!(own.created_by.kind, "agent");

    // Without it, and for somebody else's agent, it is forbidden.
    let denied = w
        .store
        .write(move |tx| {
            create_context(
                tx,
                11,
                &agent_principal(coordinator_user),
                coordinator,
                named("x"),
            )
        })
        .await;
    assert!(matches!(
        rejection(denied.unwrap_err()),
        Rejection::Forbidden(_)
    ));
    let foreign = w
        .store
        .write(move |tx| {
            create_context(
                tx,
                12,
                &agent_principal(builder_user),
                coordinator,
                named("x"),
            )
        })
        .await;
    assert!(matches!(
        rejection(foreign.unwrap_err()),
        Rejection::Forbidden(_)
    ));
    let theirs_id = theirs.id;
    for result in [
        w.store
            .write(move |tx| {
                contexts::reset_context(tx, 13, &agent_principal(builder_user), theirs_id)
            })
            .await,
        w.store
            .write(move |tx| {
                contexts::archive_context(tx, 13, &agent_principal(coordinator_user), theirs_id)
            })
            .await,
    ] {
        assert!(matches!(
            rejection(result.unwrap_err()),
            Rejection::Forbidden(_)
        ));
    }
    // An agent user that is not registered has no rights either.
    let stranger = w
        .store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (9, 'stranger', 'agent', 'agent')",
                [],
            )?;
            Ok(())
        })
        .await;
    stranger.unwrap();
    let nobody = w
        .store
        .write(move |tx| create_context(tx, 14, &agent_principal(9), builder, named("y")))
        .await;
    assert!(matches!(
        rejection(nobody.unwrap_err()),
        Rejection::Forbidden(_)
    ));

    // Reading: a person reads everything; an agent only its own, without the
    // saved session.
    let both = w
        .store
        .read(move |c| {
            Ok((
                contexts::list_contexts(c, &member(), coordinator, false)?,
                contexts::list_contexts(c, &agent_principal(builder_user), coordinator, false),
                contexts::get_context(c, &agent_principal(coordinator_user), theirs_id),
                contexts::get_context(c, &agent_principal(coordinator_user), own.id),
            ))
        })
        .await
        .unwrap();
    assert_eq!(both.0.len(), 1);
    assert!(matches!(
        rejection(both.1.unwrap_err()),
        Rejection::Forbidden(_)
    ));
    assert!(both.2.is_ok(), "may read without the permission to write");
    assert!(matches!(
        rejection(both.3.unwrap_err()),
        Rejection::Forbidden(_)
    ));
    // Nothing the refused calls tried was written.
    assert_eq!(context_events(&w.store).await.len(), 2);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn the_saved_session_is_recorded_hidden_from_agents_and_reset_by_a_person() {
    let w = world().await;
    let (agent, agent_user) = w.builder;
    let ctx = make(&w, agent, "UI").await;
    let id = ctx.id;
    let run = w
        .store
        .write(move |tx| {
            create_run(
                tx,
                20,
                None,
                NewRun {
                    agent_id: agent,
                    project: "TRK".into(),
                    number: 1,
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
                    limits: None,
                },
            )
            .map(|c| c.run.id)
        })
        .await
        .unwrap();
    let used = w
        .store
        .write(move |tx| contexts::record_use(tx, 30, id, run, Some(SECRET)))
        .await
        .unwrap();
    assert_eq!(used.last_used, Some(30));
    assert_eq!(used.last_run_id, Some(run));
    assert_eq!(used.session_ref.as_deref(), Some(SECRET));
    assert!(used.has_session);
    // A later use without a reference keeps the saved one.
    let kept = w
        .store
        .write(move |tx| contexts::record_use(tx, 31, id, run, None))
        .await
        .unwrap();
    assert_eq!(kept.session_ref.as_deref(), Some(SECRET));
    // A run of another agent cannot claim the context.
    let other = w.coordinator.0;
    let wrong = w
        .store
        .write(move |tx| {
            let foreign = make_run_for(tx, other);
            contexts::record_use(tx, 32, id, foreign?, None)
        })
        .await;
    assert!(wrong.is_err());

    let seen = w
        .store
        .read(move |c| contexts::get_context(c, &agent_principal(agent_user), id))
        .await
        .unwrap();
    assert!(seen.has_session);
    assert!(
        !serde_json::to_string(&seen).unwrap().contains(SECRET),
        "an agent never gets the session"
    );
    let person = w
        .store
        .read(move |c| contexts::get_context(c, &member(), id))
        .await
        .unwrap();
    assert!(serde_json::to_string(&person).unwrap().contains(SECRET));

    let reset = w
        .store
        .write(move |tx| contexts::reset_context(tx, 40, &member(), id))
        .await
        .unwrap();
    assert!(!reset.has_session);
    assert_eq!(reset.last_run_id, Some(run), "the history stays");
    let again = w
        .store
        .write(move |tx| contexts::reset_context(tx, 41, &member(), id))
        .await
        .unwrap();
    assert_eq!(again.updated, 40);
    let events = context_events(&w.store).await;
    assert_eq!(
        events
            .iter()
            .filter(|e| e.kind == "agent_context.reset")
            .count(),
        1
    );
    let log = serde_json::to_string(&events).unwrap();
    assert!(!log.contains(SECRET), "the session never reaches the log");
    checks_green(&w.store).await;
}

fn make_run_for(tx: &rusqlite::Transaction<'_>, agent: i64) -> Result<i64, StoreError> {
    tx.execute(
        "INSERT INTO issue (project_id, number, type_id, column_id, title, position, created, updated)
         SELECT project_id, 2, type_id, column_id, 'two', 2.0, 1, 1 FROM issue WHERE number = 1",
        [],
    )?;
    create_run(
        tx,
        25,
        None,
        NewRun {
            agent_id: agent,
            project: "TRK".into(),
            number: 2,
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
            limits: None,
        },
    )
    .map(|c| c.run.id)
}

#[tokio::test]
async fn a_single_context_agent_has_one_lasting_context() {
    let w = world().await;
    let agent = w.coordinator.0;
    w.store
        .write(move |tx| {
            agents::update_agent(
                tx,
                20,
                &owner(),
                agent,
                AgentPatch {
                    context_mode: Some("single".into()),
                    ..AgentPatch::default()
                },
            )
        })
        .await
        .unwrap();
    let first = make(&w, agent, "main").await;
    let second = w
        .store
        .write(move |tx| create_context(tx, 21, &owner(), agent, named("second")))
        .await;
    assert!(matches!(
        rejection(second.unwrap_err()),
        Rejection::Conflict(_)
    ));
    // Archiving the lasting one makes room for the next.
    let id = first.id;
    w.store
        .write(move |tx| contexts::archive_context(tx, 22, &owner(), id))
        .await
        .unwrap();
    make(&w, agent, "second").await;

    // A multi-context agent with two active contexts cannot become single.
    let builder = w.builder.0;
    make(&w, builder, "a").await;
    make(&w, builder, "b").await;
    let refused = w
        .store
        .write(move |tx| {
            agents::update_agent(
                tx,
                23,
                &owner(),
                builder,
                AgentPatch {
                    context_mode: Some("single".into()),
                    ..AgentPatch::default()
                },
            )
        })
        .await;
    assert!(matches!(
        rejection(refused.unwrap_err()),
        Rejection::Conflict(_)
    ));
    let bad = w
        .store
        .write(move |tx| {
            agents::update_agent(
                tx,
                24,
                &owner(),
                builder,
                AgentPatch {
                    context_mode: Some("several".into()),
                    ..AgentPatch::default()
                },
            )
        })
        .await;
    assert!(matches!(rejection(bad.unwrap_err()), Rejection::Invalid(_)));
    // An agent with contexts on record is disabled, not deleted.
    let delete = w
        .store
        .write(move |tx| agents::delete_agent(tx, 25, &owner(), builder))
        .await;
    assert!(matches!(
        rejection(delete.unwrap_err()),
        Rejection::Conflict(_)
    ));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn contexts_survive_a_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = Store::open(&path).unwrap();
    let agent = store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner');",
            )?;
            agents::create_agent(
                tx,
                1,
                &owner(),
                NewAgent {
                    name: Some("bot".into()),
                    command: "x".into(),
                    ..NewAgent::default()
                },
            )
            .map(|a| a.id)
        })
        .await
        .unwrap();
    store
        .write(move |tx| {
            create_context(
                tx,
                2,
                &owner(),
                agent,
                NewContext {
                    name: "UI".into(),
                    instructions: Some("keep".into()),
                },
            )
        })
        .await
        .unwrap();
    store.close().await;
    let store = Store::open(&path).unwrap();
    let list = store
        .read(move |c| contexts::list_contexts(c, &owner(), agent, true))
        .await
        .unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].instructions, "keep");
    checks_green(&store).await;
}
