//! Workflows read and written as rules answer and refuse as rules do, and give
//! nobody a right over a rule that managing rules would not.

use serde_json::{Value, json};

use super::*;
use crate::automations::{self, NewRule, Rule, RulePatch, TestRequest};
use crate::projects::Rejection;
use crate::workflows::rule_view;

fn as_agent(user_id: i64) -> Principal {
    Principal {
        user_id,
        role: Role::Agent,
        scope: Scope::Write,
    }
}

fn new_rule(value: Value) -> NewRule {
    serde_json::from_value(value).unwrap()
}

fn note(name: &str) -> NewRule {
    new_rule(json!({"name": name, "trigger": "issue.updated",
                    "condition": {"field": "actor_id", "op": "eq", "value": 1},
                    "actions": [{"kind": "add_label", "label_id": 1}]}))
}

async fn labelled_world() -> (tempfile::TempDir, Store) {
    let (dir, store) = world(0).await;
    more_agents(&store).await;
    store
        .write(|tx| {
            tx.execute(
                "INSERT INTO label (project_id, name, color)
                 SELECT id, 'seen', '#000000' FROM project",
                [],
            )?;
            workflows::set_enabled(tx, 8, &owner(), "TRK", "build", false)?;
            // `helper` manages rules, `scout` manages workflows.
            tx.execute(
                "UPDATE agent SET manage_automations = 1 WHERE user_id = 4",
                [],
            )?;
            tx.execute(
                "UPDATE agent SET manage_workflows = 1 WHERE user_id = 5",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    (dir, store)
}

fn said<T: serde::Serialize>(result: Result<T, StoreError>) -> String {
    match result {
        Ok(value) => serde_json::to_string(&value).unwrap(),
        Err(StoreError::Rejected(why)) => format!("{why:?}"),
        Err(other) => panic!("{other}"),
    }
}

/// The same operations on rules (`view` false) or on workflows seen as rules.
/// Returns what each of them answered.
async fn answers(view: bool) -> Vec<String> {
    let (_dir, store) = labelled_world().await;
    store
        .write(move |tx| {
            let mut out = Vec::new();
            let create = |who: Principal, new: NewRule| {
                if view {
                    rule_view::create_rule(tx, 20, &who, "TRK", new)
                } else {
                    automations::create_rule(tx, 20, &who, "TRK", new)
                }
            };
            let update = |who: Principal, id: i64, patch: Value| {
                let patch: RulePatch = serde_json::from_value(patch).unwrap();
                if view {
                    rule_view::update_rule(tx, 21, &who, "TRK", id, patch)
                } else {
                    automations::update_rule(tx, 21, &who, "TRK", id, patch)
                }
            };
            let switch = |who: Principal, id: i64, on: bool| {
                if view {
                    rule_view::set_enabled(tx, 22, &who, "TRK", id, on)
                } else {
                    automations::set_enabled(tx, 22, &who, "TRK", id, on)
                }
            };
            let remove = |who: Principal, id: i64| {
                if view {
                    rule_view::delete_rule(tx, 23, &who, "TRK", id)
                } else {
                    automations::delete_rule(tx, 23, &who, "TRK", id)
                }
            };
            let get = |id: i64| {
                if view {
                    rule_view::get_rule(tx, "TRK", id)
                } else {
                    automations::get_rule(tx, "TRK", id)
                }
            };
            let list = || -> Result<Vec<Rule>, StoreError> {
                if view {
                    rule_view::list_rules(tx, "TRK")
                } else {
                    automations::list_rules(tx, "TRK")
                }
            };
            let twice = json!({"name": "a/b", "trigger": "issue.updated",
                "condition": {"field": "actor_id", "op": "eq", "value": 1},
                "actions": [{"kind": "start_agent", "agent": "bot"},
                            {"kind": "comment", "text": "{rule}"},
                            {"kind": "start_agent", "agent": "BOT"}]});
            out.push(said(create(owner(), new_rule(twice.clone()))));
            out.push(said(create(owner(), new_rule(twice))));
            // A workflow that is no rule does not take a rule's name.
            let mut off = note("build");
            off.enabled = Some(false);
            out.push(said(create(as_agent(4), off)));
            for bad in [
                json!({"name": "x", "trigger": "nothing", "actions": []}),
                json!({"name": "x", "trigger": "issue.moved", "actions": []}),
                json!({"name": "x", "trigger": "issue.moved",
                       "actions": [{"kind": "move", "column_id": 999}]}),
                json!({"name": "x", "trigger": "issue.updated",
                       "actions": [{"kind": "add_label", "label_id": 1}]}),
            ] {
                let mut new = new_rule(bad);
                if new.actions.len() == 1 && new.trigger.event == "issue.updated" {
                    out.push(said(create(as_agent(5), new.clone())));
                    new.name = "A/B".into();
                }
                out.push(said(create(owner(), new)));
            }
            out.push(said(update(owner(), 2, json!({"name": "A/b"}))));
            out.push(said(update(as_agent(5), 2, json!({"name": "c"}))));
            out.push(said(update(as_agent(4), 2, json!({"name": "c"}))));
            out.push(said(update(owner(), 99, json!({"name": "d"}))));
            for (who, on) in [(5, true), (4, true), (4, true), (5, false), (4, false)] {
                out.push(said(switch(as_agent(who), 2, on)));
            }
            out.push(said(get(2)));
            out.push(said(get(99)));
            out.push(said(list()));
            for id in [1, 2] {
                let request = TestRequest {
                    rule: None,
                    rule_id: Some(id),
                    event_id: None,
                    issue: Some(1),
                };
                out.push(said(if view {
                    rule_view::test_rule(tx, "TRK", request)
                } else {
                    automations::test_rule(tx, "TRK", request)
                }));
            }
            out.push(said(remove(as_agent(5), 1)));
            out.push(said(remove(as_agent(4), 1)));
            out.push(said(remove(owner(), 1)));
            out.push(said(get(1)));
            // An id is not used again.
            out.push(said(create(owner(), note("again"))));
            out.push(said(list()));
            Ok(out)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn rule_operations_answer_and_refuse_as_for_rules() {
    let as_rules = answers(false).await;
    let as_workflows = answers(true).await;
    assert_eq!(as_rules.len(), as_workflows.len());
    for (n, (rule, workflow)) in as_rules.iter().zip(&as_workflows).enumerate() {
        assert_eq!(rule, workflow, "answer {n}");
    }
}

/// A rule `tag` made through the view, off; the workflow's definition.
async fn one_rule(store: &Store) -> Value {
    store
        .write(|tx| {
            let mut new = note("tag");
            new.enabled = Some(false);
            rule_view::create_rule(tx, 20, &owner(), "TRK", new)?;
            let workflow = workflows::get_workflow(tx, &owner(), "TRK", "tag")?;
            Ok(serde_json::to_value(workflow.definition)?)
        })
        .await
        .unwrap()
}

/// What managing workflows does to the workflow `tag`: edit, switch off and on,
/// delete. Each refusal, or "ok".
async fn as_workflow(store: &Store, who: Principal, definition: Value) -> Vec<String> {
    store
        .write(move |tx| {
            let edit = workflows::Edit {
                version: 1,
                definition,
            };
            let reason = serde_json::from_value(json!({"reason": "wait"}))?;
            let brief = |result: Result<(), StoreError>| match result {
                Ok(()) => "ok".to_string(),
                Err(StoreError::Rejected(Rejection::Forbidden(why))) => why,
                Err(StoreError::Rejected(why)) => format!("{why:?}"),
                Err(other) => panic!("{other}"),
            };
            Ok(vec![
                brief(workflows::update_workflow(tx, 30, &who, "TRK", "tag", edit).map(|_| ())),
                brief(workflows::set_enabled(tx, 31, &who, "TRK", "tag", false).map(|_| ())),
                brief(workflows::set_enabled(tx, 32, &who, "TRK", "tag", true).map(|_| ())),
                brief(workflows::pause(tx, 33, &who, "TRK", "tag", reason).map(|_| ())),
                brief(workflows::resume(tx, 34, &who, "TRK", "tag").map(|_| ())),
                brief(workflows::delete_workflow(tx, 35, &who, "TRK", "tag")),
            ])
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn managing_workflows_alone_changes_no_rule() {
    let (_dir, store) = labelled_world().await;
    let mut definition = one_rule(&store).await;
    definition["links"][0]["action"] = json!({"kind": "comment", "text": "mine"});
    let tried = as_workflow(&store, as_agent(5), definition.clone()).await;
    assert!(
        tried.iter().all(|why| why.contains("manage_automations")
            || why.contains("only a person may turn")),
        "{tried:?}"
    );
    // An extension's key, allowed to manage workflows and not rules.
    let user = store
        .write(|tx| {
            let manifest = crate::extensions::Manifest {
                name: "ext".into(),
                version: "1.0.0".into(),
                api_version: 1,
                description: String::new(),
                permissions: vec!["workflows.manage".into()],
                subscribes: None,
            };
            let start = crate::events::Start::Latest;
            let made = crate::extensions::register(tx, 25, &owner(), &manifest, start)?;
            Ok(made.extension.user_id)
        })
        .await
        .unwrap();
    let tried = as_workflow(&store, as_agent(user), definition.clone()).await;
    assert!(
        tried.iter().all(|why| why.contains("automations.manage")
            || why.contains("only a person may turn")),
        "{tried:?}"
    );
    let rule = store
        .read(|c| rule_view::get_rule(c, "TRK", 1))
        .await
        .unwrap();
    assert!(!rule.enabled);
    assert_eq!(
        rule.actions,
        [automations::Action::AddLabel { label_id: 1 }]
    );
    // With both rights the workflow is edited, and the rule says the new thing.
    store
        .write(|tx| {
            tx.execute(
                "UPDATE agent SET manage_automations = 1 WHERE user_id = 5",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let tried = as_workflow(&store, as_agent(5), definition).await;
    assert_eq!(tried[0], "ok");
}

#[tokio::test]
async fn a_workflow_edited_beyond_a_rule_leaves_the_list() {
    let (_dir, store) = labelled_world().await;
    let mut definition = one_rule(&store).await;
    definition["links"][0]["key"] = json!("renamed");
    definition["links"][0]["action"] = json!({"kind": "comment", "text": "edited"});
    let save = |version: i64, definition: Value| {
        store.write(move |tx| {
            let edit = workflows::Edit {
                version,
                definition,
            };
            workflows::update_workflow(tx, 30, &owner(), "TRK", "tag", edit)?;
            rule_view::list_rules(tx, "TRK")
        })
    };
    let listed = save(1, definition.clone()).await.unwrap();
    let text = "edited".to_string();
    assert_eq!(listed[0].actions, [automations::Action::Comment { text }]);
    definition["hold_label"] = json!(1);
    assert!(save(2, definition.clone()).await.unwrap().is_empty());
    let gone = store.read(|c| rule_view::get_rule(c, "TRK", 1)).await;
    assert!(matches!(
        gone,
        Err(StoreError::Rejected(Rejection::NotFound(_)))
    ));
    // A block that waits before it acts is no rule either.
    definition.as_object_mut().unwrap().remove("hold_label");
    definition["links"][0]["settle_seconds"] = json!(60);
    assert!(save(3, definition).await.unwrap().is_empty());
}
