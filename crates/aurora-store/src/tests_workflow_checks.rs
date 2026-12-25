//! `require_tests` blocks against the validation policy: each trigger must queue
//! the same from either for the same change.

use std::collections::BTreeSet;

use rusqlite::{Connection, Transaction, params};
use serde_json::{Value, json};

use crate::auth::{Principal, Role, Scope};
use crate::events::{self, EventFilter};
use crate::projects::emit_as;
use crate::test_definitions::{self, NewTestDefinition, TestDefinitionPatch};
use crate::tests_rules::{set_rules, set_task_rules};
use crate::tests_support::projects::create_project;
use crate::validation_gate::{self, Status};
use crate::validation_policy::{Mode, Rule, Trigger, task_policy};
use crate::validation_runs;
use crate::validation_triggers::{handle, run_manual};
use crate::workflow_checks::EVENTS;
use crate::workflows::{self, Draft, PauseRequest};
use crate::{Store, StoreError};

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

const NAMES: [&str; 7] = ["compile", "a", "b", "slow", "all", "hand", "extra"];

/// Project TRK with a repository and three tasks, each with one revision: task
/// 1 changed `crates/a` and `crates/b` and task 2 `docs`, both integrated; task
/// 3 has no files recorded and declares `crates/a`.
async fn world() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = Store::open(&path).unwrap();
    store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role, disabled) VALUES
                    (1, 'Owner', 'human', 'owner', 0), (2, 'Member', 'human', 'member', 0);",
            )?;
            create_project(tx, 1, "TRK", "TRK", None)?;
            for name in NAMES {
                let new = NewTestDefinition {
                    name: name.into(),
                    command: vec!["cargo".into()],
                    ..Default::default()
                };
                test_definitions::create(tx, 1, &owner(), "TRK", new)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    store.close().await;
    let mut conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        r#"PRAGMA foreign_keys = OFF;
         UPDATE project SET repo_path = '/repo';
         INSERT INTO "column" (id, project_id, name, state_type, position)
             VALUES (90, 1, 'Doing', 'started', 90), (91, 1, 'Over', 'completed', 91);
         INSERT INTO issue (id, project_id, number, type_id, column_id, title, description,
             position, created, updated)
             VALUES (1, 1, 1, 0, 91, 'One', '', 0, 1, 1), (2, 1, 2, 0, 91, 'Two', '', 1, 1, 1),
                    (3, 1, 3, 0, 91, 'Three', '', 2, 1, 1);
         INSERT INTO change VALUES (1, 1, 1, 'git', 'a', 'open', 1, 1),
             (2, 2, 1, 'git', 'b', 'open', 1, 1), (3, 3, 1, 'git', 'c', 'open', 1, 1);
         INSERT INTO change_revision (id, change_id, run_id, revision, created, files_changed, files)
             VALUES (1, 1, 1, 'abc1', 1, 2, '["crates/a/x.rs","crates/b/y.rs"]'),
                    (2, 2, 2, 'abc2', 1, 1, '["docs/z.md"]'),
                    (3, 3, 3, 'abc3', 1, 1, NULL);
         INSERT INTO change_integration (change_id, request_id, requested_by, target,
             revision, state, result, created, updated)
             VALUES (1, 'abc1', 1, 'main', 'abc1', 'integrated', 'main1', 1, 1),
                    (2, 'abc2', 1, 'main', 'abc2', 'integrated', 'main2', 2, 2);"#,
    )
    .unwrap();
    write(&mut conn, |tx| {
        crate::areas::set_areas(tx, 1, &owner(), "TRK", 3, &["crates/a".into()]).map(drop)
    });
    (dir, conn)
}

fn write<T>(conn: &mut Connection, f: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>) -> T {
    let tx = conn.transaction().unwrap();
    let out = f(&tx).unwrap();
    tx.commit().unwrap();
    out
}

fn refused<T: std::fmt::Debug>(
    conn: &mut Connection,
    f: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>,
) -> String {
    let tx = conn.transaction().unwrap();
    f(&tx).unwrap_err().to_string()
}

fn deliver(conn: &mut Connection, kind: &str, entity: &str, id: i64, payload: Value) {
    write(conn, |tx| {
        emit_as(tx, 5, None, Some(1), entity, id, kind, &payload)?;
        let after = events::latest_event_id(tx)? - 1;
        let event = events::read_events(tx, after, Some(1), &EventFilter::default())?.remove(0);
        handle(tx, 5, &event)?;
        handle(tx, 6, &event).map(drop)
    });
}

/// Every trigger, for every task.
fn all_triggers(conn: &mut Connection) {
    for id in 1..=3 {
        let payload = json!({ "revision_id": id });
        deliver(conn, "change.revision_added", "change", id, payload);
        let payload = json!({ "from": { "column_id": 90 }, "to": { "column_id": 91 } });
        deliver(conn, "issue.moved", "issue", id, payload);
    }
    let cards: Vec<Value> = (1..=3)
        .map(|n| json!({ "number": n, "state_type": "completed" }))
        .collect();
    let payload = json!({ "cards": cards });
    deliver(conn, "initiative.completed", "initiative", 1, payload);
    for number in 1..=3 {
        // Nothing queued at all leaves nothing to start by hand either.
        write(conn, |tx| {
            run_manual(tx, 7, &owner(), "TRK", number).map(drop)
        });
    }
}

type Queued = BTreeSet<(String, String, String, i64, Vec<i64>)>;

fn queued(conn: &Connection) -> Queued {
    validation_runs::list(conn, "TRK", None)
        .unwrap()
        .into_iter()
        .map(|r| {
            let trigger = r.trigger.map_or("", Trigger::as_str).to_string();
            (trigger, r.definition.name, r.revision, r.number, r.covered)
        })
        .collect()
}

/// The rules of one scope: an area, a task, or else the project.
#[derive(Clone)]
struct Scoped {
    area: Option<&'static str>,
    issue: Option<i64>,
    rules: Vec<Rule>,
}

fn project(rules: Vec<Rule>) -> Scoped {
    Scoped {
        area: None,
        issue: None,
        rules,
    }
}

fn area(area: &'static str, rules: Vec<Rule>) -> Scoped {
    Scoped {
        area: Some(area),
        issue: None,
        rules,
    }
}

fn task(issue: i64, rules: Vec<Rule>) -> Scoped {
    Scoped {
        area: None,
        issue: Some(issue),
        rules,
    }
}

fn add(trigger: Trigger, definitions: &[&str]) -> Rule {
    Rule {
        trigger,
        mode: Mode::Add,
        definitions: definitions.iter().map(|d| d.to_string()).collect(),
        postpone_to: None,
    }
}

fn replace(trigger: Trigger, definitions: &[&str]) -> Rule {
    Rule {
        mode: Mode::Replace,
        ..add(trigger, definitions)
    }
}

fn postpone(trigger: Trigger, to: Trigger, definitions: &[&str]) -> Rule {
    Rule {
        postpone_to: Some(to),
        ..add(trigger, definitions)
    }
}

fn links(scoped: &Scoped, prefix: &str) -> Vec<Value> {
    scoped
        .rules
        .iter()
        .enumerate()
        .map(|(n, rule)| {
            let on = EVENTS.iter().find(|(_, t)| *t == rule.trigger).unwrap().0;
            json!({
                "key": format!("{prefix}-{n}"),
                "on": on,
                "action": {
                    "kind": "require_tests",
                    "definitions": rule.definitions,
                    "replace": rule.mode == Mode::Replace,
                    "postpone_to": rule.postpone_to,
                    "area": scoped.area,
                    "issue": scoped.issue,
                },
            })
        })
        .collect()
}

fn save(tx: &Transaction<'_>, name: &str, links: Vec<Value>) -> Result<(), StoreError> {
    let draft = Draft {
        definition: json!({ "name": name, "links": links }),
    };
    workflows::create_workflow(tx, 2, &owner(), "TRK", draft)?;
    workflows::set_enabled(tx, 3, &owner(), "TRK", name, true)?;
    Ok(())
}

/// What the gate and the effective policy say of each task: its state, whether
/// integration is blocked, the required checks, and what is listed per trigger.
type Stands = Vec<(Status, bool, BTreeSet<(String, &'static str)>, Listed)>;
type Listed = Vec<(&'static str, BTreeSet<String>, BTreeSet<String>)>;

fn stands(conn: &mut Connection) -> Stands {
    write(conn, |tx| {
        validation_gate::set_required(tx, 8, &owner(), "TRK", true).map(drop)
    });
    (1..=3)
        .map(|n| {
            let found = validation_gate::for_issue(conn, "TRK", n).unwrap();
            let blocked = validation_gate::blocks(conn, 1, n).unwrap();
            let checks = found
                .checks
                .iter()
                .map(|c| (c.definition.clone(), c.state.as_str()))
                .collect();
            let listed = task_policy(conn, "TRK", n)
                .unwrap()
                .effective
                .triggers
                .into_iter()
                .map(|t| {
                    let run = t.run.into_iter().map(|d| d.definition).collect();
                    let later = t.postponed.into_iter().map(|p| p.definition).collect();
                    (t.trigger.as_str(), run, later)
                })
                .collect();
            (found.state, blocked, checks, listed)
        })
        .collect()
}

async fn from_rules(policy: &[Scoped]) -> (Queued, Stands) {
    let (_dir, mut conn) = world().await;
    write(&mut conn, |tx| {
        for scoped in policy {
            match scoped.issue {
                Some(n) => set_task_rules(tx, 1, &owner(), "TRK", n, &scoped.rules).map(drop)?,
                None => set_rules(tx, 1, &owner(), "TRK", scoped.area, &scoped.rules).map(drop)?,
            }
        }
        Ok(())
    });
    all_triggers(&mut conn);
    (queued(&conn), stands(&mut conn))
}

/// The same policy as one workflow, or as one workflow for each scope.
async fn from_workflows(policy: &[Scoped], split: bool) -> (Queued, Stands) {
    let (_dir, mut conn) = world().await;
    write(&mut conn, |tx| {
        if split {
            for (i, scoped) in policy.iter().enumerate() {
                save(tx, &format!("checks {i}"), links(scoped, "r"))?;
            }
        } else {
            let all = policy
                .iter()
                .enumerate()
                .flat_map(|(i, scoped)| links(scoped, &format!("s{i}")))
                .collect();
            save(tx, "checks", all)?;
        }
        Ok(())
    });
    all_triggers(&mut conn);
    (queued(&conn), stands(&mut conn))
}

async fn same(policy: &[Scoped]) -> Queued {
    let expected = from_rules(policy).await;
    assert!(!expected.0.is_empty());
    assert!(expected.1.iter().any(|(_, blocked, ..)| *blocked));
    assert_eq!(
        from_workflows(policy, false).await,
        expected,
        "one workflow"
    );
    assert_eq!(from_workflows(policy, true).await, expected, "split");
    expected.0
}

#[tokio::test]
async fn the_gate_follows_the_workflows_that_are_on() {
    let (_dir, mut conn) = world().await;
    let rules = project(vec![add(Trigger::Revision, &["compile", "a"])]);
    write(&mut conn, |tx| save(tx, "checks", links(&rules, "r")));
    let found = stands(&mut conn);
    assert_eq!((found[0].0, found[0].1), (Status::Pending, true));
    let policy = task_policy(&conn, "TRK", 1).unwrap().effective;
    let from = &policy.triggers[0].run[0].from;
    assert_eq!(from.workflow.as_deref(), Some("checks"));

    // A required name without a definition can never be met.
    conn.execute_batch(
        "UPDATE workflow_link SET body_json =
             json_set(body_json, '$.action.definitions', json('[\"gone\"]'))",
    )
    .unwrap();
    let found = stands(&mut conn);
    assert_eq!((found[0].0, found[0].1), (Status::Inconclusive, true));

    write(&mut conn, |tx| {
        workflows::set_enabled(tx, 9, &owner(), "TRK", "checks", false).map(drop)
    });
    let found = stands(&mut conn);
    assert_eq!((found[0].0, found[0].1), (Status::NotRequired, false));
}

#[tokio::test]
async fn only_the_owner_can_stop_a_workflow_that_runs_a_test() {
    let (_dir, mut conn) = world().await;
    let step = json!({ "key": "t", "on": "issue.updated",
                       "action": { "kind": "run_test", "definition": "a" } });
    write(&mut conn, |tx| {
        let draft = Draft {
            definition: json!({ "name": "steps", "links": [step],
                                "budget": { "max_runs_per_day": 5 } }),
        };
        workflows::create_workflow(tx, 2, &owner(), "TRK", draft)?;
        workflows::set_enabled(tx, 3, &owner(), "TRK", "steps", true).map(drop)
    });
    for error in [
        refused(&mut conn, |tx| {
            workflows::set_enabled(tx, 4, &member(), "TRK", "steps", false)
        }),
        refused(&mut conn, |tx| {
            workflows::delete_workflow(tx, 4, &member(), "TRK", "steps")
        }),
        refused(&mut conn, |tx| {
            let request = PauseRequest {
                reason: "later".into(),
                stop_runs: false,
            };
            workflows::pause(tx, 4, &member(), "TRK", "steps", request)
        }),
    ] {
        assert!(error.contains("only the owner"), "{error}");
    }
}

fn has(found: &Queued, trigger: &str, definition: &str, number: i64) -> bool {
    found
        .iter()
        .any(|(t, d, _, n, _)| t == trigger && d == definition && *n == number)
}

#[tokio::test]
async fn areas_inherit_and_add() {
    use Trigger::{InitiativeCompletion, Manual, Revision, TaskCompletion};
    let found = same(&[
        project(vec![
            add(Revision, &["compile"]),
            add(InitiativeCompletion, &["all"]),
            add(Manual, &["hand"]),
        ]),
        area(
            "crates/a",
            vec![add(Revision, &["a"]), add(TaskCompletion, &["slow"])],
        ),
        area("crates/b", vec![add(Revision, &["b"])]),
    ])
    .await;
    for definition in ["compile", "a", "b"] {
        assert!(has(&found, "revision", definition, 1), "{definition}");
    }
    assert!(!has(&found, "revision", "a", 2));
    assert!(has(&found, "revision", "a", 3), "declared areas");
    assert!(has(&found, "manual", "hand", 2));
}

#[tokio::test]
async fn replace_drops_only_what_it_covers() {
    use Trigger::{Manual, Revision, TaskCompletion};
    let found = same(&[
        project(vec![
            add(Revision, &["compile"]),
            add(TaskCompletion, &["all"]),
            add(Manual, &["hand"]),
        ]),
        area("crates", vec![replace(Revision, &["a"])]),
        area("docs", vec![replace(Revision, &[])]),
        task(1, vec![replace(TaskCompletion, &["extra"])]),
        task(3, vec![replace(Manual, &[]), add(Revision, &["b"])]),
    ])
    .await;
    assert!(!has(&found, "revision", "compile", 1));
    assert!(!has(&found, "revision", "compile", 2));
    assert!(has(&found, "task_completion", "extra", 1));
    assert!(!has(&found, "task_completion", "all", 1));
    assert!(!has(&found, "manual", "hand", 3));
    assert!(has(&found, "revision", "b", 3));
}

#[tokio::test]
async fn postponed_tests_run_later_and_running_wins_between_areas() {
    use Trigger::{InitiativeCompletion, Revision, TaskCompletion};
    let found = same(&[
        project(vec![
            add(Revision, &["compile"]),
            postpone(Revision, InitiativeCompletion, &["slow"]),
            // The later statement of a scope wins.
            postpone(Revision, TaskCompletion, &["compile"]),
        ]),
        area("crates/a", vec![postpone(Revision, TaskCompletion, &["b"])]),
        area("crates/b", vec![add(Revision, &["b"])]),
        task(
            2,
            vec![postpone(Revision, InitiativeCompletion, &["extra"])],
        ),
    ])
    .await;
    assert!(has(&found, "revision", "b", 1), "running wins");
    assert!(!has(&found, "revision", "b", 3));
    assert!(has(&found, "task_completion", "b", 3));
    assert!(!has(&found, "revision", "compile", 2));
    assert!(has(&found, "task_completion", "compile", 2));
    // Tasks 1 and 2 are one batch.
    assert!(found.iter().any(|(t, d, revision, _, covered)| {
        t == "initiative_completion" && d == "slow" && revision == "main2" && covered == &[1, 2]
    }));
}

#[tokio::test]
async fn only_the_owner_can_weaken_them_and_names_follow() {
    let (_dir, mut conn) = world().await;
    let rules = project(vec![add(Trigger::Revision, &["compile", "a"])]);
    write(&mut conn, |tx| save(tx, "checks", links(&rules, "r")));
    for error in [
        refused(&mut conn, |tx| {
            workflows::set_enabled(tx, 4, &member(), "TRK", "checks", false)
        }),
        refused(&mut conn, |tx| {
            workflows::delete_workflow(tx, 4, &member(), "TRK", "checks")
        }),
    ] {
        assert!(error.contains("only the owner"), "{error}");
    }

    write(&mut conn, |tx| {
        let id = test_definitions::get_by_name(tx, "TRK", "a")?.id;
        let patch = TestDefinitionPatch {
            name: Some("renamed".into()),
            ..Default::default()
        };
        test_definitions::update(tx, 4, &owner(), "TRK", id, patch).map(drop)
    });
    let in_use = refused(&mut conn, |tx| {
        let id = test_definitions::get_by_name(tx, "TRK", "renamed")?.id;
        test_definitions::delete(tx, 4, &owner(), "TRK", id)
    });
    assert!(in_use.contains("checks"), "{in_use}");

    // A pause holds the engine's work, not what must be tested.
    write(&mut conn, |tx| {
        let request = PauseRequest {
            reason: "replanning".into(),
            stop_runs: false,
        };
        workflows::pause(tx, 4, &member(), "TRK", "checks", request).map(drop)
    });
    let payload = json!({ "revision_id": 1 });
    deliver(&mut conn, "change.revision_added", "change", 1, payload);
    let names: Vec<String> = queued(&conn).into_iter().map(|q| q.1).collect();
    assert_eq!(names, ["compile", "renamed"]);

    // Off requires nothing, and what happened then is not made up for.
    write(&mut conn, |tx| {
        emit_as(
            tx,
            5,
            None,
            Some(1),
            "change",
            2,
            "change.revision_added",
            &json!({ "revision_id": 2 }),
        )?;
        workflows::set_enabled(tx, 5, &owner(), "TRK", "checks", false)?;
        workflows::set_enabled(tx, 6, &owner(), "TRK", "checks", true)?;
        let after = events::latest_event_id(tx)? - 3;
        let event = events::read_events(tx, after, Some(1), &EventFilter::default())?.remove(0);
        assert_eq!(event.kind, "change.revision_added");
        assert_eq!(handle(tx, 7, &event)?, 0);
        Ok(())
    });
}

#[tokio::test]
async fn a_block_says_no_more_than_a_rule() {
    let (_dir, mut conn) = world().await;
    let link = |extra: Value, action: Value| {
        let mut link = json!({ "key": "r", "on": "change.revision_added", "action": action });
        link.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        link
    };
    let plain = json!({ "kind": "require_tests", "definitions": ["a"] });
    let cases = [
        link(json!({ "on": "issue.moved" }), plain.clone()),
        link(json!({ "settle_seconds": 5 }), plain.clone()),
        link(
            json!({ "condition": { "field": "priority", "op": "eq", "value": "low" } }),
            plain.clone(),
        ),
        link(json!({}), json!({ "kind": "require_tests" })),
        link(
            json!({}),
            json!({ "kind": "require_tests", "definitions": ["nope"] }),
        ),
        link(
            json!({}),
            json!({ "kind": "require_tests", "definitions": ["a"], "postpone_to": "revision" }),
        ),
        link(
            json!({}),
            json!({ "kind": "require_tests", "definitions": ["a"], "area": "docs", "issue": 1 }),
        ),
    ];
    for case in cases {
        let tx = conn.transaction().unwrap();
        assert!(save(&tx, "bad", vec![case.clone()]).is_err(), "{case}");
    }
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM workflow WHERE name = ?1",
            params!["bad"],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 0);
}
