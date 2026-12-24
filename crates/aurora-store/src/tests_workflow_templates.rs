//! Workflow templates: what the file holds and leaves out, the role mapping of
//! an import, and that the copy stands on its own.

use serde_json::{Value, json};

use crate::agents::NewAgent;
use crate::auth::{Principal, Role, Scope};
use crate::projects::Rejection;
use crate::tests_support::projects;
use crate::workflow_templates::{self, ExportOptions, Import, Imported, Template};
use crate::workflows::{self, Draft, Edit};
use crate::{Store, StoreError};

/// An API key by its shape.
fn pasted_key() -> String {
    format!("aur_{}", "a1".repeat(32))
}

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

fn message(err: StoreError) -> String {
    match err {
        StoreError::Rejected(
            Rejection::Invalid(why) | Rejection::Forbidden(why) | Rejection::Conflict(why),
        ) => why,
        other => panic!("expected a rejection, got {other}"),
    }
}

struct World {
    store: Store,
    _dir: tempfile::TempDir,
    /// (backlog column, completed column, label "hold") per project.
    source: (i64, i64, i64),
    target: (i64, i64, i64),
}

async fn ids(store: &Store, key: &'static str) -> (i64, i64, i64) {
    store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO label (project_id, name, color)
                 SELECT id, 'hold', '#000000' FROM project WHERE key = ?1",
                [key],
            )?;
            let label = tx.last_insert_rowid();
            let column = |state: &str| {
                tx.query_row(
                    "SELECT c.id FROM \"column\" c JOIN project p ON p.id = c.project_id
                     WHERE p.key = ?1 AND c.state_type = ?2 ORDER BY c.position LIMIT 1",
                    [key, state],
                    |r| r.get::<_, i64>(0),
                )
            };
            Ok((column("backlog")?, column("completed")?, label))
        })
        .await
        .unwrap()
}

/// Project TRK with the agents `src-build` and `src-check`, project OTH with
/// `dst-build` and `dst-check`, each project with a label `hold`.
async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                     (1, 'owner', 'human', 'owner'),
                     (2, 'member', 'human', 'member');",
            )?;
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_project(tx, 1, "OTH", "Other", None)?;
            for (name, project) in [
                ("src-build", "TRK"),
                ("src-check", "TRK"),
                ("dst-build", "OTH"),
                ("dst-check", "OTH"),
            ] {
                crate::agents::create_agent(
                    tx,
                    2,
                    &owner(),
                    NewAgent {
                        name: Some(name.into()),
                        command: "very-private-command".into(),
                        instructions: Some("very private instructions".into()),
                        projects: vec![project.into()],
                        ..Default::default()
                    },
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
    let source = ids(&store, "TRK").await;
    let target = ids(&store, "OTH").await;
    World {
        _dir: dir,
        store,
        source,
        target,
    }
}

fn definition((backlog, completed, label): (i64, i64, i64)) -> Value {
    json!({
        "name": "build",
        "description": "Build, then check",
        "round_limit": 3,
        "budget": {"max_runs_per_day": 5},
        "hold_label": label,
        "nodes": [
            {"key": "build", "role": "Builder", "agent": "src-build", "context": "main",
             "create_context": true, "message": format!("Use {} to build", pasted_key()),
             "rights": ["read", "move"],
             "scope": {"projects": ["TRK"], "labels": [label]}},
            {"key": "check", "role": "Validator", "agent": "src-check"}
        ],
        "links": [
            {"key": "start", "on": "issue.created",
             "condition": {"field": "column_id", "op": "eq", "value": backlog},
             "action": {"kind": "start_node"}, "to": "build"},
            {"key": "built", "from": "build", "on": "run.finished",
             "condition": {"all": [
                 {"field": "run_agent", "op": "eq", "value": "src-build"},
                 {"field": "labels", "op": "contains", "value": label}]},
             "action": {"kind": "start_node"}, "to": "check"},
            {"key": "done", "from": "check", "on": "run.finished",
             "action": {"kind": "move", "column_id": completed}}
        ]
    })
}

async fn create(store: &Store, def: Value) {
    store
        .write(move |tx| {
            workflows::create_workflow(tx, 10, &owner(), "TRK", Draft { definition: def })
        })
        .await
        .unwrap();
}

async fn export(store: &Store, options: ExportOptions) -> Result<Template, StoreError> {
    store
        .read(move |c| workflow_templates::export(c, &owner(), "TRK", "build", options))
        .await
}

fn file(template: &Template) -> Value {
    serde_json::to_value(template).unwrap()
}

async fn import(store: &Store, actor: Principal, body: Value) -> Result<Imported, StoreError> {
    let request: Import = serde_json::from_value(body).unwrap();
    store
        .write(move |tx| workflow_templates::import(tx, 20, &actor, "OTH", request))
        .await
}

async fn counts(store: &Store) -> (i64, i64) {
    store
        .read(|c| {
            Ok((
                c.query_row("SELECT COUNT(*) FROM workflow", [], |r| r.get(0))?,
                c.query_row("SELECT COUNT(*) FROM agent", [], |r| r.get(0))?,
            ))
        })
        .await
        .unwrap()
}

fn mapped(template: &Value) -> Value {
    json!({"template": template, "roles": {"builder": "dst-build", "Validator": "DST-CHECK"}})
}

#[tokio::test]
async fn the_file_has_roles_and_names_and_nothing_of_the_source() {
    let w = world().await;
    create(&w.store, definition(w.source)).await;
    let template = export(&w.store, ExportOptions::default()).await.unwrap();
    assert_eq!(
        (template.name.as_str(), template.version),
        ("build", 1),
        "the workflow's own by default"
    );
    assert_eq!(template.description, "Build, then check");
    assert_eq!(template.roles, ["Builder", "Validator"]);

    let file = file(&template);
    let body = &file["workflow"];
    assert_eq!(body["hold_label"], json!({"$label": "hold"}));
    assert_eq!(body["nodes"][0]["scope"]["projects"], json!(["$own"]));
    assert_eq!(body["nodes"][0]["context"], "main");
    assert!(body["nodes"][0].get("agent").is_none());
    assert_eq!(
        body["links"][0]["condition"]["value"],
        json!({"$column": {"state_type": "backlog", "nth": 0}})
    );
    assert_eq!(
        body["links"][1]["condition"]["all"][0]["value"],
        json!({"$agent": "Builder"})
    );
    let text = file.to_string();
    for secret in [
        "src-build",
        "src-check",
        "TRK",
        "very-private-command",
        "very private instructions",
        &pasted_key(),
    ] {
        assert!(!text.contains(secret), "{secret} is in {text}");
    }
    assert!(text.contains("aur_[redacted]"));

    let named = ExportOptions {
        name: Some("Build and check".into()),
        version: Some(7),
        description: Some("shared".into()),
    };
    let named = export(&w.store, named).await.unwrap();
    assert_eq!(
        (
            named.name.as_str(),
            named.version,
            named.description.as_str()
        ),
        ("Build and check", 7, "shared")
    );
    let zero = ExportOptions {
        version: Some(0),
        ..ExportOptions::default()
    };
    assert!(message(export(&w.store, zero).await.unwrap_err()).contains("version"));
}

#[tokio::test]
async fn what_cannot_be_carried_refuses_the_export() {
    let w = world().await;
    let mut cards = definition(w.source);
    cards["nodes"][0]["scope"] = json!({"cards": [1]});
    let mut person = definition(w.source);
    person["links"][0]["condition"] = json!({"field": "actor_id", "op": "eq", "value": 2});
    let mut payload = definition(w.source);
    payload["links"][0]["condition"] =
        json!({"field": "payload.column_id", "op": "eq", "value": w.source.0});
    create(&w.store, definition(w.source)).await;
    for (version, (def, path)) in (1_i64..).zip([
        (cards, "nodes[0].scope.cards"),
        (person, "links[0].condition"),
        (payload, "links[0].condition"),
    ]) {
        w.store
            .write(move |tx| {
                let edit = Edit {
                    version,
                    definition: def,
                };
                workflows::update_workflow(tx, 11, &owner(), "TRK", "build", edit)
            })
            .await
            .unwrap();
        let why = message(
            export(&w.store, ExportOptions::default())
                .await
                .unwrap_err(),
        );
        assert!(why.contains(path), "{why}");
    }
}

#[tokio::test]
async fn action_blocks_are_carried_and_their_agents_become_roles() {
    let w = world().await;
    let (_, completed, label) = w.source;
    let (_, _, target_label) = w.target;
    // A card type of the same name in both projects.
    let (checker_user, kind): (i64, i64) = w
        .store
        .write(|tx| {
            tx.execute(
                "INSERT INTO issue_type (project_id, name)
                 SELECT id, 'Chore' FROM project ORDER BY key = 'TRK'",
                [],
            )?;
            Ok((
                tx.query_row("SELECT id FROM user WHERE name = 'src-check'", [], |r| {
                    r.get(0)
                })?,
                tx.last_insert_rowid(),
            ))
        })
        .await
        .unwrap();
    let def = json!({
        "name": "build",
        "budget": {"max_runs_per_day": 5},
        "links": [
            {"key": "review", "on": "issue.moved",
             "action": {"kind": "start_agent", "agent": "src-build", "message": "Review."}},
            {"key": "give", "after": "review",
             "action": {"kind": "assign", "assignee_id": checker_user}},
            {"key": "tag", "after": "give", "action": {"kind": "add_label", "label_id": label}},
            {"key": "untag", "after": "tag",
             "action": {"kind": "remove_label", "label_id": label}},
            {"key": "free", "after": "untag",
             "action": {"kind": "assign", "assignee_id": null}},
            {"key": "card", "after": "free",
             "action": {"kind": "create_card", "title": "Next", "column_id": completed,
                        "type_id": kind}}
        ]
    });
    create(&w.store, def.clone()).await;
    let template = export(&w.store, ExportOptions::default()).await.unwrap();
    assert_eq!(template.roles, ["Agent of review", "Agent of give"]);
    let file = file(&template);
    let links = &file["workflow"]["links"];
    assert_eq!(
        links[0]["action"]["agent"],
        json!({"$agent": "Agent of review"})
    );
    assert_eq!(
        links[1]["action"]["assignee_id"],
        json!({"$agent_user": "Agent of give"})
    );
    assert_eq!(links[2]["action"]["label_id"], json!({"$label": "hold"}));
    assert_eq!(links[4]["action"]["assignee_id"], Value::Null);
    assert!(!file.to_string().contains("src-"), "{file}");

    let body = json!({"template": file, "roles": {
        "Agent of review": "dst-build", "Agent of give": "dst-check"}});
    let made = import(&w.store, member(), body).await.unwrap();
    let here = serde_json::to_value(&made.workflow.definition).unwrap();
    assert_eq!(here["links"][0]["action"]["agent"], "dst-build");
    assert!(here["links"][1]["action"]["assignee_id"].is_i64());
    assert_ne!(here["links"][1]["action"]["assignee_id"], checker_user);
    assert_eq!(here["links"][2]["action"]["label_id"], target_label);
    assert_ne!(here["links"][5]["action"]["type_id"], kind);

    // A newer file leaves the agents the blocks have here.
    let mut second = file.clone();
    second["version"] = json!(2);
    let offered = import(&w.store, member(), json!({"template": second}))
        .await
        .unwrap();
    assert!(offered.update.expect("an offer").unmapped_roles.is_empty());

    // A person and a context stay behind.
    w.store
        .write(|tx| {
            tx.execute(
                "INSERT INTO agent_context (agent_id, name, created_by, created, updated,
                                            instructions_by)
                 SELECT a.id, 'main', 1, 1, 1, 1 FROM agent a
                 JOIN user u ON u.id = a.user_id WHERE u.name = 'src-build'",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    for (at, action, path) in [
        (
            1,
            json!({"kind": "assign", "assignee_id": 2}),
            "links[1].action.assignee_id",
        ),
        (
            0,
            json!({"kind": "start_agent", "agent": "src-build", "context": "main"}),
            "links[0].action.context",
        ),
    ] {
        let mut wrong = def.clone();
        wrong["links"][at]["action"] = action;
        w.store
            .write(move |tx| {
                let current = workflows::get_workflow(tx, &owner(), "TRK", "build")?;
                let edit = Edit {
                    version: current.version,
                    definition: wrong,
                };
                workflows::update_workflow(tx, 11, &owner(), "TRK", "build", edit)
            })
            .await
            .unwrap();
        let why = message(
            export(&w.store, ExportOptions::default())
                .await
                .unwrap_err(),
        );
        assert!(why.contains(path), "{why}");
    }
}

#[tokio::test]
async fn an_import_is_refused_until_every_role_has_an_agent() {
    let w = world().await;
    create(&w.store, definition(w.source)).await;
    let template = file(&export(&w.store, ExportOptions::default()).await.unwrap());
    let before = counts(&w.store).await;
    let newcomer = json!({"create": {"name": "newcomer", "command": "agent"}});

    let none = import(&w.store, owner(), json!({"template": template}))
        .await
        .unwrap_err();
    let why = message(none);
    assert!(why.contains("not mapped: Builder, Validator"), "{why}");
    assert!(why.contains("dst-build, dst-check"), "{why}");

    for (roles, expected) in [
        (json!({"Builder": newcomer}), "not mapped: Validator"),
        (
            json!({"Builder": newcomer, "Validator": "src-check"}),
            "is not an agent of project OTH",
        ),
        (
            json!({"Builder": newcomer, "Validator": "dst-check", "Tester": "dst-check"}),
            "no role \"tester\"",
        ),
    ] {
        let body = json!({"template": template, "roles": roles});
        let why = message(import(&w.store, owner(), body).await.unwrap_err());
        assert!(why.contains(expected), "{why}");
        assert_eq!(counts(&w.store).await, before, "nothing is left behind");
    }

    // Registering an agent stays the owner's.
    let body = json!({"template": template,
                      "roles": {"Builder": newcomer, "Validator": "dst-check"}});
    let why = message(import(&w.store, member(), body.clone()).await.unwrap_err());
    assert!(why.contains("only the owner"), "{why}");

    let made = import(&w.store, owner(), body).await.unwrap();
    assert_eq!(made.created_agents, ["newcomer"]);
    assert_eq!(made.workflow.definition.nodes[0].agent, "newcomer");
    assert_eq!(counts(&w.store).await, (before.0 + 1, before.1 + 1));
}

#[tokio::test]
async fn the_import_uses_the_target_projects_agents_columns_and_labels() {
    let w = world().await;
    create(&w.store, definition(w.source)).await;
    let template = file(&export(&w.store, ExportOptions::default()).await.unwrap());
    let made = import(&w.store, member(), mapped(&template)).await.unwrap();
    assert_eq!(
        (made.template.as_str(), made.template_version),
        ("build", 1)
    );
    let workflow = made.workflow;
    assert_eq!(
        (
            workflow.project.as_str(),
            workflow.version,
            workflow.enabled
        ),
        ("OTH", 1, false)
    );
    let (backlog, completed, label) = w.target;
    let def = serde_json::to_value(&workflow.definition).unwrap();
    assert_eq!(def["hold_label"], label);
    assert_eq!(def["nodes"][0]["agent"], "dst-build");
    assert_eq!(def["nodes"][1]["agent"], "dst-check");
    assert_eq!(def["nodes"][0]["create_context"], true);
    assert_eq!(def["nodes"][0]["scope"]["projects"], json!(["OTH"]));
    assert_eq!(def["nodes"][0]["scope"]["labels"], json!([label]));
    assert_eq!(def["links"][0]["condition"]["value"], backlog);
    assert_eq!(def["links"][1]["condition"]["all"][0]["value"], "dst-build");
    assert_eq!(def["links"][2]["action"]["column_id"], completed);

    // A second import needs a name of its own.
    let again = import(&w.store, member(), mapped(&template))
        .await
        .unwrap_err();
    assert!(message(again).contains("already has a workflow"));

    let mut raw = template.clone();
    raw["workflow"]["links"][2]["action"]["column_id"] = json!(w.source.1);
    let why = message(import(&w.store, member(), mapped(&raw)).await.unwrap_err());
    assert!(why.contains("$column"), "{why}");

    w.store
        .write(|tx| {
            tx.execute("UPDATE label SET name = 'renamed'", [])?;
            Ok(())
        })
        .await
        .unwrap();
    let mut body = mapped(&template);
    body["name"] = json!("second");
    let why = message(import(&w.store, member(), body).await.unwrap_err());
    assert!(why.contains("has no label \"hold\""), "{why}");
}

#[tokio::test]
async fn a_newer_version_is_offered_with_its_differences_and_applied_on_request() {
    let w = world().await;
    create(&w.store, definition(w.source)).await;
    let first = file(&export(&w.store, ExportOptions::default()).await.unwrap());
    import(&w.store, member(), mapped(&first)).await.unwrap();

    let mut second = first.clone();
    second["version"] = json!(2);
    second["workflow"]["round_limit"] = json!(5);
    second["workflow"]["nodes"][1]["message"] = json!("check twice");
    let mut tester = second["workflow"]["nodes"][1].clone();
    tester["key"] = json!("test");
    tester["role"] = json!("Tester");
    let nodes = second["workflow"]["nodes"].as_array_mut().unwrap();
    nodes.push(tester);
    second["workflow"]["links"][2]["from"] = json!("test");
    second["workflow"]["links"]
        .as_array_mut()
        .unwrap()
        .push(json!(
            {"key": "tested", "from": "check", "on": "run.finished",
             "action": {"kind": "start_node"}, "to": "test"}
        ));

    let before = counts(&w.store).await;
    let offered = import(&w.store, member(), json!({"template": second}))
        .await
        .unwrap();
    assert_eq!(offered.workflow.version, 1);
    let update = offered.update.expect("an offer");
    assert_eq!(
        (update.applied, update.from_version, update.edited_here),
        (false, 1, false)
    );
    assert_eq!(update.unmapped_roles, ["Tester"]);
    let paths: Vec<&str> = update.differences.iter().map(|d| d.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            "workflow.links[done].from",
            "workflow.links[tested]",
            "workflow.nodes[check].message",
            "workflow.nodes[test]",
            "workflow.round_limit",
        ]
    );
    assert_eq!(
        (&update.differences[4].before, &update.differences[4].after),
        (&json!(3), &json!(5))
    );
    assert_eq!(counts(&w.store).await, before, "an offer writes nothing");

    let unmapped = json!({"template": second, "update": 1});
    let why = message(import(&w.store, member(), unmapped).await.unwrap_err());
    assert!(why.contains("not mapped: Tester"), "{why}");
    let stale = json!({"template": second, "update": 9, "roles": {"Tester": "dst-check"}});
    let why = message(import(&w.store, member(), stale).await.unwrap_err());
    assert!(why.contains("read it again"), "{why}");

    let apply = json!({"template": second, "update": 1, "roles": {"Tester": "dst-check"}});
    let done = import(&w.store, member(), apply).await.unwrap();
    assert!(done.update.expect("the update").applied);
    let def = &done.workflow.definition;
    assert_eq!((done.workflow.version, def.name.as_str()), (2, "build"));
    assert_eq!(def.round_limit, Some(5));
    let agents: Vec<&str> = def.nodes.iter().map(|n| n.agent.as_str()).collect();
    assert_eq!(agents, ["dst-build", "dst-check", "dst-check"]);
    assert_eq!(counts(&w.store).await, before);
    let source = export(&w.store, ExportOptions::default()).await.unwrap();
    assert_eq!(file(&source), first, "the source is as it was");

    // Edits made here are announced before a later version replaces them.
    let mut changed = serde_json::to_value(def).unwrap();
    changed["nodes"][0]["message"] = json!("only here");
    w.store
        .write(move |tx| {
            let edit = Edit {
                version: 2,
                definition: changed,
            };
            workflows::update_workflow(tx, 30, &member(), "OTH", "build", edit)
        })
        .await
        .unwrap();
    let mut third = second.clone();
    third["version"] = json!(3);
    let offered = import(&w.store, member(), json!({"template": third}))
        .await
        .unwrap();
    let update = offered.update.expect("an offer");
    assert_eq!((update.from_version, update.edited_here), (2, true));
    assert!(update.differences.is_empty());

    // A name of its own asks for a separate copy instead.
    let mut body = mapped(&third);
    body["roles"]["Tester"] = json!("dst-check");
    body["name"] = json!("apart");
    let copy = import(&w.store, member(), body).await.unwrap();
    assert!(copy.update.is_none());
    assert_eq!(counts(&w.store).await.0, before.0 + 1);
}

#[tokio::test]
async fn the_starter_template_imports_once_its_roles_are_mapped() {
    let w = world().await;
    let why = message(
        import(&w.store, owner(), json!({"template": "starter"}))
            .await
            .unwrap_err(),
    );
    let all = "Coordinator, Planner, Splitter, Dispatcher, Builder, Validator, Tester";
    assert!(why.contains(all), "{why}");
    let roles: serde_json::Map<String, Value> = all
        .split(", ")
        .map(|role| (role.to_string(), json!("dst-build")))
        .collect();
    let body = json!({"template": "starter", "roles": roles});
    let made = import(&w.store, member(), body).await.unwrap();
    assert_eq!(
        (made.template.as_str(), made.template_version),
        ("starter", 3)
    );
    assert_eq!(made.workflow.definition.nodes.len(), 8);
    let review = &made.workflow.definition.nodes[7];
    assert_eq!(review.context.as_deref(), Some("removal-review"));
    assert_eq!(review.rights, ["read", "removal_review"]);
    let triage = &made.workflow.definition.nodes[0];
    assert_eq!(triage.context.as_deref(), Some("triage"));
    assert!(triage.rights.iter().any(|r| r == "triage"));
    assert!(!made.workflow.enabled);
}

#[tokio::test]
async fn the_copy_and_the_source_change_apart() {
    let w = world().await;
    create(&w.store, definition(w.source)).await;
    let exported = export(&w.store, ExportOptions::default()).await.unwrap();
    let template = file(&exported);
    let copy = import(&w.store, member(), mapped(&template))
        .await
        .unwrap()
        .workflow;

    let mut changed = serde_json::to_value(&copy.definition).unwrap();
    changed["nodes"][0]["message"] = json!("only here");
    w.store
        .write(move |tx| {
            let edit = Edit {
                version: 1,
                definition: changed,
            };
            workflows::update_workflow(tx, 30, &member(), "OTH", "build", edit)
        })
        .await
        .unwrap();
    let source = export(&w.store, ExportOptions::default()).await.unwrap();
    assert_eq!(source, exported, "the source and its file are as they were");

    w.store
        .write(|tx| workflows::delete_workflow(tx, 31, &owner(), "TRK", "build"))
        .await
        .unwrap();
    let kept = w
        .store
        .read(|c| workflows::get_workflow(c, &owner(), "OTH", "build"))
        .await
        .unwrap();
    assert_eq!(kept.definition.nodes[0].message, "only here");
    assert_eq!(file(&exported), template);
}
