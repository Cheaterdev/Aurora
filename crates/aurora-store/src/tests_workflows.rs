//! Agent workflows in the data file: versions, events in the same transaction,
//! permissions, enabling, replay, backups and the migration. The validation
//! rules are tested next to the checker in `workflows.rs`.

use rusqlite::Connection;
use serde_json::{Value, json};

use crate::auth::{Principal, Role, Scope};
use crate::events::{self, Event, EventFilter};
use crate::invariants;
use crate::migrations::MIGRATIONS;
use crate::projects::Rejection;
use crate::replay;
use crate::snapshot;
use crate::tests_support::projects;
use crate::workflow_layout::{self, Layout};
use crate::workflows::{self, Draft, Edit};
use crate::{OpenOptions, Store, StoreError};

fn principal(user_id: i64, role: Role) -> Principal {
    Principal {
        user_id,
        role,
        scope: Scope::Write,
    }
}

fn owner() -> Principal {
    principal(1, Role::Owner)
}

fn member() -> Principal {
    principal(2, Role::Member)
}

/// The agent user `bot`.
fn bot() -> Principal {
    principal(3, Role::Agent)
}

fn rejection(err: StoreError) -> Rejection {
    match err {
        StoreError::Rejected(r) => r,
        other => panic!("expected a rejection, got {other}"),
    }
}

/// Project TRK with the agent `bot`, registered for it and for no other, and
/// project OTH.
async fn world() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                     (1, 'owner', 'human', 'owner'),
                     (2, 'member', 'human', 'member'),
                     (3, 'bot', 'agent', 'agent');",
            )?;
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_project(tx, 1, "OTH", "Other", None)?;
            crate::agents::create_agent(
                tx,
                2,
                &owner(),
                crate::agents::NewAgent {
                    user_id: Some(3),
                    command: "agent".into(),
                    projects: vec!["TRK".into()],
                    ..Default::default()
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
    (dir, store)
}

fn definition(name: &str) -> Value {
    json!({
        "name": name,
        "budget": {"max_runs_per_day": 5},
        "nodes": [{"key": "build", "role": "Builder", "agent": "bot",
                   "message": "secret words"}],
        "links": [{"key": "start", "on": "issue.created",
                   "action": {"kind": "start_node"}, "to": "build"}]
    })
}

async fn create(
    store: &Store,
    actor: Principal,
    project: &'static str,
    def: Value,
) -> Result<workflows::Workflow, StoreError> {
    store
        .write(move |tx| {
            workflows::create_workflow(tx, 10, &actor, project, Draft { definition: def })
        })
        .await
}

async fn update(
    store: &Store,
    actor: Principal,
    version: i64,
    def: Value,
) -> Result<workflows::Workflow, StoreError> {
    store
        .write(move |tx| {
            let edit = Edit {
                version,
                definition: def,
            };
            workflows::update_workflow(tx, 11, &actor, "TRK", "build", edit)
        })
        .await
}

async fn switch(
    store: &Store,
    actor: Principal,
    on: bool,
) -> Result<workflows::Workflow, StoreError> {
    store
        .write(move |tx| workflows::set_enabled(tx, 12, &actor, "TRK", "build", on))
        .await
}

async fn remove(store: &Store, actor: Principal) -> Result<(), StoreError> {
    store
        .write(move |tx| workflows::delete_workflow(tx, 13, &actor, "TRK", "build"))
        .await
}

async fn all_events(store: &Store) -> Vec<Event> {
    store
        .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
}

async fn log(store: &Store) -> Vec<(String, Value)> {
    all_events(store)
        .await
        .into_iter()
        .filter(|e| e.entity_kind == "workflow")
        .map(|e| (e.kind, e.payload))
        .collect()
}

async fn enabled(store: &Store) -> usize {
    store
        .read(|c| Ok(workflows::enabled_workflows(c, "TRK")?.len()))
        .await
        .unwrap()
}

/// The invariants hold and the log replays to what the tables say.
async fn replay_agrees(store: &Store) {
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
    let from_log = replay::replay(&all_events(store).await).unwrap();
    let from_tables = store.read(replay::table_snapshot).await.unwrap();
    assert_eq!(replay::diff(&from_log, &from_tables), Vec::<String>::new());
}

#[tokio::test]
async fn the_definition_is_stored_and_the_version_rises_on_every_edit() {
    let (_dir, store) = world().await;
    let made = create(&store, member(), "TRK", definition("build"))
        .await
        .unwrap();
    assert_eq!((made.version, made.enabled), (1, false));
    assert_eq!(made.definition.nodes[0].rights, ["read"]);
    assert_eq!(made.definition.caps, workflows::Caps::default());

    let mut next = definition("build");
    next["description"] = json!("v2");
    let edited = update(&store, member(), 1, next.clone()).await.unwrap();
    assert_eq!(edited.version, 2);
    // The same definition again changes nothing.
    assert_eq!(
        update(&store, member(), 2, next.clone())
            .await
            .unwrap()
            .version,
        2
    );
    let stale = update(&store, member(), 1, definition("build"))
        .await
        .unwrap_err();
    assert!(matches!(rejection(stale), Rejection::Conflict(why) if why.contains("version 2")));
    next["description"] = json!("v3");
    assert_eq!(update(&store, member(), 2, next).await.unwrap().version, 3);

    // Turning it on and off is not an edit.
    assert_eq!(enabled(&store).await, 0);
    assert_eq!(switch(&store, member(), true).await.unwrap().version, 3);
    switch(&store, member(), true).await.unwrap();
    assert_eq!(enabled(&store).await, 1);
    switch(&store, member(), false).await.unwrap();
    assert_eq!(enabled(&store).await, 0, "a disabled workflow does nothing");

    let read = store
        .read(|c| workflows::get_workflow(c, &owner(), "TRK", "BUILD"))
        .await
        .unwrap();
    assert_eq!(read.definition.description, "v3");
    assert_eq!(read.definition.links[0].to.as_deref(), Some("build"));
    replay_agrees(&store).await;

    remove(&store, member()).await.unwrap();
    let kinds: Vec<String> = log(&store).await.into_iter().map(|(k, _)| k).collect();
    assert_eq!(
        kinds,
        [
            "workflow.created",
            "workflow.updated",
            "workflow.updated",
            "workflow.enabled",
            "workflow.disabled",
            "workflow.deleted"
        ]
    );
    for (_, payload) in log(&store).await {
        assert!(!payload.to_string().contains("secret words"));
        assert_eq!(payload["nodes"][0]["message_chars"], 12);
    }
    replay_agrees(&store).await;
}

#[tokio::test]
async fn a_refused_definition_or_a_failed_transaction_leaves_nothing() {
    let (_dir, store) = world().await;
    let mut broken = definition("build");
    broken["nodes"][0]["agent"] = json!("nobody");
    broken["budget"] = json!({});
    let err = create(&store, member(), "TRK", broken).await.unwrap_err();
    let Rejection::Invalid(why) = rejection(err) else {
        panic!("expected invalid");
    };
    assert!(
        why.contains("nodes[0].agent") && why.contains("budget"),
        "{why}"
    );

    let mut huge = definition("build");
    huge["description"] = json!("x".repeat(workflows::MAX_DEFINITION_BYTES));
    let err = create(&store, member(), "TRK", huge).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Invalid(why) if why.contains("larger than")));

    let rolled_back = store
        .write(|tx| {
            let draft = Draft {
                definition: definition("build"),
            };
            workflows::create_workflow(tx, 10, &member(), "TRK", draft)?;
            Err::<(), _>(StoreError::Panicked)
        })
        .await;
    assert!(rolled_back.is_err());
    assert!(log(&store).await.is_empty());
    let rows: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT (SELECT COUNT(*) FROM workflow) + (SELECT COUNT(*) FROM workflow_node)
                      + (SELECT COUNT(*) FROM workflow_link)",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(rows, 0);

    create(&store, member(), "TRK", definition("build"))
        .await
        .unwrap();
    let twice = create(&store, member(), "TRK", definition("Build"))
        .await
        .unwrap_err();
    assert!(matches!(rejection(twice), Rejection::Conflict(_)));
}

#[tokio::test]
async fn turning_on_checks_the_definition_again() {
    let (_dir, store) = world().await;
    create(&store, member(), "TRK", definition("build"))
        .await
        .unwrap();
    store
        .write(|tx| Ok(tx.execute("DELETE FROM agent_project", [])?))
        .await
        .unwrap();
    let err = switch(&store, member(), true).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Invalid(why) if why.contains("not registered")));
    assert_eq!(enabled(&store).await, 0);
}

#[tokio::test]
async fn an_agent_needs_the_flag_and_the_project_and_never_turns_one_on() {
    let (_dir, store) = world().await;
    let forbidden = |err: StoreError| match rejection(err) {
        Rejection::Forbidden(why) => why,
        other => panic!("expected forbidden, got {other}"),
    };
    forbidden(
        create(&store, bot(), "TRK", definition("build"))
            .await
            .unwrap_err(),
    );
    forbidden(
        store
            .read(|c| workflows::list_workflows(c, &bot(), "TRK"))
            .await
            .unwrap_err(),
    );
    store
        .write(|tx| {
            let patch = crate::agents::AgentPatch {
                manage_workflows: Some(true),
                ..Default::default()
            };
            crate::agents::update_agent(tx, 5, &owner(), 1, patch)
        })
        .await
        .unwrap();
    // Not a project on its list.
    forbidden(
        create(&store, bot(), "OTH", definition("build"))
            .await
            .unwrap_err(),
    );
    create(&store, bot(), "TRK", definition("build"))
        .await
        .unwrap();
    forbidden(switch(&store, bot(), true).await.unwrap_err());
    switch(&store, member(), true).await.unwrap();
    let mut next = definition("build");
    next["description"] = json!("more");
    forbidden(update(&store, bot(), 1, next.clone()).await.unwrap_err());
    forbidden(remove(&store, bot()).await.unwrap_err());
    // Turning off only takes authority away.
    switch(&store, bot(), false).await.unwrap();
    assert_eq!(update(&store, bot(), 1, next).await.unwrap().version, 2);
    remove(&store, bot()).await.unwrap();
    replay_agrees(&store).await;
}

#[tokio::test]
async fn backups_hold_the_definitions_and_reopening_reads_them_back() {
    let (dir, store) = world().await;
    let made = create(&store, member(), "TRK", definition("build"))
        .await
        .unwrap();
    let path = dir.path().join("test.db");
    let (_, manifest) = snapshot::take(&path, &dir.path().join("backups")).unwrap();
    assert_eq!(manifest.tables["workflow"], 1);
    assert_eq!(manifest.tables["workflow_node"], 1);
    assert_eq!(manifest.tables["workflow_link"], 1);
    store.close().await;
    let store = Store::open(&path).unwrap();
    let read = store
        .read(|c| workflows::get_workflow(c, &owner(), "TRK", "build"))
        .await
        .unwrap();
    assert_eq!(read, made);
}

#[tokio::test]
async fn migration_on_a_populated_database_adds_the_tables_and_the_flag_off() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..38]).unwrap();
    assert_eq!(old.schema_version(), 38);
    old.close().await;
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO user (id, name, kind, role) VALUES (1, 'bot', 'agent', 'agent');
         INSERT INTO project (id, key, name, created, next_issue_number) VALUES (1, 'AA', 'First', 10, 1);
         INSERT INTO agent (id, user_id, description, command, args, instructions, max_concurrent,
                            timeout_seconds, on_assign, on_mention, enabled, created, updated)
             VALUES (1, 1, '', 'agent', '[]', '', 1, 60, 1, 1, 1, 1, 1);",
    )
    .unwrap();
    drop(raw);
    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    let agent = store
        .read(|c| crate::agents::agent_config(c, 1))
        .await
        .unwrap();
    assert!(!agent.manage_workflows);
    let list = store
        .read(|c| workflows::enabled_workflows(c, "AA"))
        .await
        .unwrap();
    assert!(list.is_empty());
    store.close().await;
}

async fn arrange(
    store: &Store,
    actor: Principal,
    layout: &[(&str, [i32; 2])],
) -> Result<workflows::Workflow, StoreError> {
    let layout: Layout = layout
        .iter()
        .map(|(key, at)| ((*key).to_string(), *at))
        .collect();
    store
        .write(move |tx| workflow_layout::set_layout(tx, 14, &actor, "TRK", "build", layout))
        .await
}

#[tokio::test]
async fn positions_are_kept_apart_from_the_definition() {
    let (_dir, store) = world().await;
    let made = create(&store, owner(), "TRK", definition("build"))
        .await
        .unwrap();
    assert!(made.layout.is_empty());
    assert!(serde_json::to_value(&made).unwrap().get("layout").is_none());
    switch(&store, owner(), true).await.unwrap();

    let sent = [("build", [40, -8]), ("", [0, 0]), ("gone", [1, 1])];
    let placed = arrange(&store, owner(), &sent).await.unwrap();
    assert_eq!(placed.layout.len(), 2);
    assert_eq!(placed.layout["build"], [40, -8]);
    assert_eq!((placed.version, placed.enabled), (1, true));
    assert_eq!(placed.definition, made.definition);
    assert!(placed.paused.is_none());

    let events = all_events(&store).await.len();
    arrange(&store, owner(), &sent).await.unwrap();
    assert_eq!(all_events(&store).await.len(), events);

    let refused = rejection(
        arrange(&store, owner(), &[("build", [200_000, 0])])
            .await
            .unwrap_err(),
    );
    assert!(matches!(refused, Rejection::Invalid(_)));

    // A definition edit keeps them.
    let mut next = definition("build");
    next["description"] = json!("v2");
    let edited = update(&store, owner(), 1, next).await.unwrap();
    assert_eq!((edited.version, edited.layout.len()), (2, 2));
    replay_agrees(&store).await;
}

#[tokio::test]
async fn migration_gives_saved_workflows_no_positions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..64]).unwrap();
    old.close().await;
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO user (id, name, kind, role) VALUES (1, 'o', 'human', 'owner');
         INSERT INTO project (id, key, name, created, next_issue_number)
             VALUES (1, 'AA', 'First', 10, 1);
         INSERT INTO workflow (project_id, name, description, budget_json, caps_json,
                               created_by, updated_by, created, updated)
             VALUES (1, 'build', '', '{}', '{}', 1, 1, 10, 10);",
    )
    .unwrap();
    drop(raw);
    let store = Store::open(&path).unwrap();
    let list = store
        .read(|c| workflows::list_workflows(c, &owner(), "AA"))
        .await
        .unwrap();
    assert!(list[0].layout.is_empty());
    store.close().await;
}

#[tokio::test]
async fn upgrade_switches_off_block_workflows_only_when_the_engine_is_off() {
    for agent_steps in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        let old = Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..100])
            .unwrap();
        old.write(|tx| {
            tx.execute_batch(crate::tests_idea_conversion::NO_CYCLES)?;
            tx.execute_batch(
                r#"INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner');"#,
            )?;
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            crate::tests_support::projects::create_issue_type(tx, 2, "TRK", "Task")?;
            crate::issues::create_issue(
                tx,
                2,
                &owner(),
                "TRK",
                crate::issues::NewIssue {
                    title: "card".into(),
                    ..Default::default()
                },
            )?;
            let note = json!({"key": "note", "on": "issue.moved",
                              "action": {"kind": "comment", "text": "moved"}});
            let start = json!({"key": "start", "on": "issue.created",
                               "action": {"kind": "start_node"}, "to": "build"});
            for (id, name, link) in [(1, "blocks", note), (2, "steps", start)] {
                tx.execute(
                    "INSERT INTO workflow (id, project_id, name, description, budget_json,
                                           caps_json, enabled, created_by, updated_by, created,
                                           updated)
                     VALUES (?1, 1, ?2, '', '{}', '{}', 1, 1, 1, 10, 10)",
                    rusqlite::params![id, name],
                )?;
                tx.execute(
                    "INSERT INTO workflow_link
                         (workflow_id, position, link_key, trigger_kind, body_json)
                     VALUES (?1, 0, ?2, ?3, ?4)",
                    rusqlite::params![
                        id,
                        link["key"].as_str(),
                        link["on"].as_str(),
                        link.to_string()
                    ],
                )?;
                for (kind, enabled) in [("workflow.created", false), ("workflow.enabled", true)] {
                    crate::projects::emit_as(
                        tx,
                        10,
                        Some(1),
                        Some(1),
                        "workflow",
                        id,
                        kind,
                        &json!({"name": name, "enabled": enabled, "version": 1}),
                    )?;
                }
                // Matched and still waiting out its settle time.
                tx.execute(
                    "INSERT INTO workflow_firing (workflow_id, workflow_name, workflow_version,
                         link_key, project_id, issue_id, first_event_id, latest_event_id,
                         created, due, body_json, state)
                     VALUES (?1, ?2, 1, ?3, 1, (SELECT id FROM issue), 1, 1, 10, 20, ?4,
                             'pending')",
                    rusqlite::params![
                        id,
                        name,
                        link["key"].as_str(),
                        json!({"link": link, "node": null}).to_string()
                    ],
                )?;
            }
            tx.execute_batch(crate::tests_idea_conversion::DROP_NO_CYCLES)?;
            Ok(())
        })
        .await
        .unwrap();
        old.close().await;

        let store = Store::open(&path).unwrap();
        for now in [30, 40] {
            store
                .write(move |tx| workflows::finish_block_upgrade(tx, now, agent_steps))
                .await
                .unwrap();
        }
        let list = store
            .read(|c| workflows::list_workflows(c, &owner(), "TRK"))
            .await
            .unwrap();
        let of = |name: &str| list.iter().find(|w| w.definition.name == name).unwrap();
        assert_eq!(of("blocks").enabled, agent_steps);
        assert_eq!(of("blocks").off_reason.contains("note."), !agent_steps);
        assert!(of("steps").enabled);
        let states: Vec<String> = store
            .read(|c| {
                let mut stmt =
                    c.prepare("SELECT state FROM workflow_firing ORDER BY workflow_id")?;
                let states = stmt.query_map([], |r| r.get(0))?;
                Ok(states.collect::<Result<_, _>>()?)
            })
            .await
            .unwrap();
        let blocks = if agent_steps {
            "pending"
        } else {
            "skipped_stale"
        };
        assert_eq!(states, [blocks, "pending"]);
        replay_agrees(&store).await;
        store.close().await;
    }
}

#[tokio::test]
async fn upgrade_switches_off_workflows_whose_node_less_links_would_start_acting() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..98]).unwrap();
    old.write(|tx| {
        tx.execute_batch(crate::tests_idea_conversion::NO_CYCLES)?;
        tx.execute_batch(
            r#"INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner');"#,
        )?;
        projects::create_project(tx, 1, "TRK", "Tracker", None)?;
        crate::tests_support::projects::create_issue_type(tx, 2, "TRK", "Task")?;
        crate::issues::create_issue(
            tx,
            2,
            &owner(),
            "TRK",
            crate::issues::NewIssue {
                title: "card".into(),
                ..Default::default()
            },
        )?;
        let (column, issue): (i64, i64) =
            tx.query_row("SELECT column_id, id FROM issue", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })?;
        let note = |key: &str| {
            json!({"key": key, "on": "issue.moved",
                   "action": {"kind": "comment", "text": "moved"}})
        };
        let start = json!({"key": "start", "on": "issue.created",
                           "action": {"kind": "start_node"}, "to": "build"});
        let from_node = json!({"key": "back", "on": "run.succeeded", "from": "build",
                               "action": {"kind": "move", "column_id": column}});
        let shift = json!({"key": "shift", "on": "issue.created",
                           "action": {"kind": "move", "column_id": column}});
        let saved = [
            (1, "acting", true, vec![note("note"), shift]),
            (2, "harmless", true, vec![start, from_node]),
            (3, "resting", false, vec![note("note")]),
        ];
        for (id, name, on, links) in saved {
            tx.execute(
                "INSERT INTO workflow (id, project_id, name, description, budget_json, caps_json,
                                       created_by, updated_by, created, updated)
                 VALUES (?1, 1, ?2, '', '{}', '{}', 1, 1, 10, 10)",
                rusqlite::params![id, name],
            )?;
            for (position, link) in links.iter().enumerate() {
                tx.execute(
                    "INSERT INTO workflow_link
                         (workflow_id, position, link_key, trigger_kind, body_json)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    rusqlite::params![
                        id,
                        position as i64,
                        link["key"].as_str(),
                        link["on"].as_str(),
                        link.to_string()
                    ],
                )?;
            }
            let mut kinds = vec![("workflow.created", false)];
            if on {
                tx.execute("UPDATE workflow SET enabled = 1 WHERE id = ?1", [id])?;
                kinds.push(("workflow.enabled", true));
            }
            for (kind, enabled) in kinds {
                crate::projects::emit_as(
                    tx,
                    10,
                    Some(1),
                    Some(1),
                    "workflow",
                    id,
                    kind,
                    &json!({"name": name, "enabled": enabled, "version": 1}),
                )?;
            }
            // Matched and still waiting out its settle time.
            tx.execute(
                "INSERT INTO workflow_firing (workflow_id, workflow_name, workflow_version,
                     link_key, project_id, issue_id, first_event_id, latest_event_id, created,
                     due, column_id, body_json, state)
                 VALUES (?1, ?2, 1, ?3, 1, ?4, 1, 1, 10, 20, ?5, '{}', 'pending')",
                rusqlite::params![id, name, links[0]["key"].as_str(), issue, column],
            )?;
        }
        tx.execute_batch(crate::tests_idea_conversion::DROP_NO_CYCLES)?;
        Ok(())
    })
    .await
    .unwrap();
    old.close().await;

    let store = Store::open(&path).unwrap();
    let list = store
        .read(|c| workflows::list_workflows(c, &owner(), "TRK"))
        .await
        .unwrap();
    let of = |name: &str| list.iter().find(|w| w.definition.name == name).unwrap();
    assert!(!of("acting").enabled);
    assert!(
        of("acting").off_reason.contains("note, shift."),
        "{}",
        of("acting").off_reason
    );
    assert!(of("harmless").enabled);
    assert_eq!(of("harmless").off_reason, "");
    assert!(!of("resting").enabled);
    assert_eq!(of("resting").off_reason, "");

    let states: Vec<String> = store
        .read(|c| {
            let mut stmt = c.prepare("SELECT state FROM workflow_firing ORDER BY workflow_id")?;
            let states = stmt.query_map([], |r| r.get(0))?;
            Ok(states.collect::<Result<_, _>>()?)
        })
        .await
        .unwrap();
    // `harmless` waits on `start`, which names a node; `resting` on a note.
    assert_eq!(states, ["skipped_stale", "pending", "skipped_stale"]);
    replay_agrees(&store).await;

    let on = store
        .write(|tx| workflows::set_enabled(tx, 30, &owner(), "TRK", "acting", true))
        .await
        .unwrap();
    assert!(on.enabled);
    assert_eq!(on.off_reason, "");
    replay_agrees(&store).await;
    store.close().await;

    let again = Store::open(&path).unwrap();
    assert_eq!(enabled(&again).await, 2);
    again.close().await;
}
