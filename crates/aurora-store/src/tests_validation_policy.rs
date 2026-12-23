use rusqlite::{Connection, Transaction};

use crate::areas;
use crate::auth::{Principal, Role, Scope};
use crate::issues::{self, NewIssue};
use crate::project_contexts::{self, ContextInput};
use crate::test_definitions::{self, NewTestDefinition};
use crate::tests_support::projects::{create_issue_type, create_project};
use crate::validation_policy::*;
use crate::{Rejection, Store, StoreError};

fn person(user_id: i64, role: Role) -> Principal {
    Principal {
        user_id,
        role,
        scope: Scope::Write,
    }
}

/// A project TRK with one issue, a named area `@ui` and definitions
/// `compile`, `unit` and `full`.
async fn world() -> (tempfile::TempDir, Connection, Principal) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = Store::open(&path).unwrap();
    let owner = person(1, Role::Owner);
    store
        .write(move |tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role, disabled) VALUES
                    (1, 'Owner', 'human', 'owner', 0);",
            )?;
            create_project(tx, 1, "TRK", "TRK", None)?;
            create_issue_type(tx, 1, "TRK", "Task")?;
            let issue = NewIssue {
                title: "One".into(),
                ..Default::default()
            };
            issues::create_issue(tx, 1, &owner, "TRK", issue)?;
            let ui = ContextInput {
                name: "ui".into(),
                paths: Some(vec!["crates/aurora/assets".into()]),
                ..ContextInput::default()
            };
            project_contexts::save(tx, 1, &owner, "TRK", None, ui)?;
            for name in ["compile", "unit", "full"] {
                let new = NewTestDefinition {
                    name: name.into(),
                    command: vec!["cargo".into()],
                    ..Default::default()
                };
                test_definitions::create(tx, 1, &owner, "TRK", new)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    store.close().await;
    let conn = Connection::open(&path).unwrap();
    (dir, conn, owner)
}

fn write<T>(
    conn: &mut Connection,
    f: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    let tx = conn.transaction().unwrap();
    let out = f(&tx)?;
    tx.commit().unwrap();
    Ok(out)
}

fn rule(trigger: Trigger, names: &[&str]) -> Rule {
    Rule {
        trigger,
        mode: Mode::Add,
        definitions: names.iter().map(|n| n.to_string()).collect(),
        postpone_to: None,
    }
}

fn replacing(mut rule: Rule) -> Rule {
    rule.mode = Mode::Replace;
    rule
}

fn later(mut rule: Rule, to: Trigger) -> Rule {
    rule.postpone_to = Some(to);
    rule
}

fn set(conn: &mut Connection, owner: &Principal, area: Option<&str>, rules: &[Rule]) {
    write(conn, |tx| set_rules(tx, 2, owner, "TRK", area, rules)).unwrap();
}

fn declare(conn: &mut Connection, owner: &Principal, list: &[&str]) {
    let list: Vec<String> = list.iter().map(|a| a.to_string()).collect();
    write(conn, |tx| areas::set_areas(tx, 2, owner, "TRK", 1, &list)).unwrap();
}

/// `name@level` for what runs, `name>target@level` for what is postponed.
fn shown(conn: &Connection, trigger: Trigger) -> Vec<String> {
    let policy = task_policy(conn, "TRK", 1).unwrap().effective;
    let found = policy
        .triggers
        .into_iter()
        .find(|t| t.trigger == trigger)
        .unwrap();
    let level = |s: &Source| format!("{:?}", s.level).to_lowercase();
    let run = found
        .run
        .iter()
        .map(|d| format!("{}@{}", d.definition, level(&d.from)));
    let postponed = found
        .postponed
        .iter()
        .map(|p| format!("{}>{:?}@{}", p.definition, p.to, level(&p.from)));
    run.chain(postponed).collect()
}

#[tokio::test]
async fn an_empty_policy_runs_nothing() {
    let (_dir, conn, _) = world().await;
    let policy = task_policy(&conn, "TRK", 1).unwrap();
    assert!(policy.rules.is_empty());
    assert_eq!(policy.effective.triggers.len(), TRIGGERS.len());
    assert!(
        policy
            .effective
            .triggers
            .iter()
            .all(|t| t.run.is_empty() && t.postponed.is_empty())
    );
}

#[tokio::test]
async fn narrower_levels_add_or_replace_by_trigger() {
    let (_dir, mut conn, owner) = world().await;
    set(
        &mut conn,
        &owner,
        None,
        &[
            rule(Trigger::TaskCompletion, &["full"]),
            rule(Trigger::Manual, &["unit"]),
        ],
    );
    set(
        &mut conn,
        &owner,
        Some("@ui"),
        &[replacing(rule(Trigger::TaskCompletion, &["compile"]))],
    );
    // No areas: the project's rules.
    assert_eq!(shown(&conn, Trigger::TaskCompletion), ["full@project"]);

    declare(&mut conn, &owner, &["@ui"]);
    assert_eq!(shown(&conn, Trigger::TaskCompletion), ["compile@area"]);
    assert_eq!(shown(&conn, Trigger::Manual), ["unit@project"]);

    // A file inside the area is covered; a folder around it only overlaps.
    declare(&mut conn, &owner, &["crates/aurora/assets/app.css"]);
    assert_eq!(shown(&conn, Trigger::TaskCompletion), ["compile@area"]);
    declare(&mut conn, &owner, &["crates"]);
    assert_eq!(
        shown(&conn, Trigger::TaskCompletion),
        ["full@project", "compile@area"]
    );

    // A second area without rules keeps the project's.
    declare(&mut conn, &owner, &["@ui", "docs"]);
    assert_eq!(
        shown(&conn, Trigger::TaskCompletion),
        ["compile@area", "full@project"]
    );

    let own = [replacing(rule(Trigger::TaskCompletion, &["unit"]))];
    write(&mut conn, |tx| {
        set_task_rules(tx, 2, &owner, "TRK", 1, &own)
    })
    .unwrap();
    assert_eq!(shown(&conn, Trigger::TaskCompletion), ["unit@task"]);
    assert_eq!(shown(&conn, Trigger::Manual), ["unit@project"]);
    let off = [replacing(rule(Trigger::Manual, &[]))];
    write(&mut conn, |tx| {
        set_task_rules(tx, 2, &owner, "TRK", 1, &off)
    })
    .unwrap();
    assert!(shown(&conn, Trigger::Manual).is_empty());
}

#[tokio::test]
async fn a_postponed_check_runs_at_the_later_trigger() {
    let (_dir, mut conn, owner) = world().await;
    set(
        &mut conn,
        &owner,
        None,
        &[rule(Trigger::TaskCompletion, &["full"])],
    );
    set(
        &mut conn,
        &owner,
        Some("@ui"),
        &[later(
            rule(Trigger::TaskCompletion, &["full"]),
            Trigger::InitiativeCompletion,
        )],
    );
    declare(&mut conn, &owner, &["@ui"]);
    assert_eq!(
        shown(&conn, Trigger::TaskCompletion),
        ["full>InitiativeCompletion@area"]
    );
    assert_eq!(shown(&conn, Trigger::InitiativeCompletion), ["full@area"]);

    // Another area still needs it now.
    declare(&mut conn, &owner, &["@ui", "docs"]);
    assert_eq!(shown(&conn, Trigger::TaskCompletion), ["full@project"]);
    assert!(shown(&conn, Trigger::InitiativeCompletion).is_empty());

    // A replacement at the target does not lose the postponed check.
    declare(&mut conn, &owner, &["@ui"]);
    let own = [replacing(rule(Trigger::InitiativeCompletion, &["unit"]))];
    write(&mut conn, |tx| {
        set_task_rules(tx, 2, &owner, "TRK", 1, &own)
    })
    .unwrap();
    assert_eq!(
        shown(&conn, Trigger::InitiativeCompletion),
        ["unit@task", "full@area"]
    );
}

#[tokio::test]
async fn only_the_owner_writes_and_bad_rules_are_refused() {
    let (_dir, mut conn, owner) = world().await;
    let rules = [rule(Trigger::Manual, &["unit"])];
    for role in [Role::Member, Role::Agent] {
        let other = person(owner.user_id, role);
        for refused in [
            write(&mut conn, |tx| {
                set_rules(tx, 2, &other, "TRK", None, &rules).map(drop)
            }),
            write(&mut conn, |tx| {
                set_task_rules(tx, 2, &other, "TRK", 1, &rules).map(drop)
            }),
        ] {
            assert!(matches!(
                refused,
                Err(StoreError::Rejected(Rejection::Forbidden(_)))
            ));
        }
    }
    for bad in [
        rule(Trigger::Manual, &["nothing"]),
        rule(Trigger::Manual, &[]),
        later(rule(Trigger::TaskCompletion, &["unit"]), Trigger::Revision),
        later(rule(Trigger::TaskCompletion, &["unit"]), Trigger::Manual),
    ] {
        let bad = [bad];
        assert!(write(&mut conn, |tx| set_rules(tx, 2, &owner, "TRK", None, &bad)).is_err());
    }
    assert!(
        write(&mut conn, |tx| {
            set_rules(tx, 2, &owner, "TRK", Some("@nowhere"), &rules)
        })
        .is_err()
    );
}

#[tokio::test]
async fn repeating_writes_nothing_and_a_used_definition_stays() {
    let (_dir, mut conn, owner) = world().await;
    let rules = [rule(Trigger::Manual, &["unit"])];
    set(&mut conn, &owner, None, &rules);
    set(&mut conn, &owner, None, &rules);
    let events = |conn: &Connection| -> i64 {
        conn.query_row(
            "SELECT COUNT(*) FROM event WHERE kind = 'validation_policy.changed'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    };
    assert_eq!(events(&conn), 1);
    let unit = test_definitions::get_by_name(&conn, "TRK", "unit").unwrap();
    let delete = |conn: &mut Connection| {
        write(conn, |tx| {
            test_definitions::delete(tx, 3, &owner, "TRK", unit.id)
        })
    };
    assert!(matches!(
        delete(&mut conn),
        Err(StoreError::Rejected(Rejection::Conflict(_)))
    ));
    set(&mut conn, &owner, None, &[]);
    assert_eq!(events(&conn), 2);
    delete(&mut conn).unwrap();
}
