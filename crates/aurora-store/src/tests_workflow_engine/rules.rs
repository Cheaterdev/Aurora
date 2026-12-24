//! What action blocks share with automation rules.

use serde_json::{Value, json};

use super::*;
use crate::automations::Limits;
use crate::initiatives::{self, InitiativeStatus, NewInitiative};
use crate::workflows::Edit;

/// Lets the engine read past what exists, turns off the workflow of [`world`]
/// and adds the enabled workflow `rules`, with a label `seen` to add.
async fn rules(store: &Store, links: Value) {
    run_engine(store, 10).await;
    store
        .write(move |tx| {
            workflows::set_enabled(tx, 20, &owner(), "TRK", "build", false)?;
            tx.execute(
                "INSERT INTO label (project_id, name, color)
                 SELECT id, 'seen', '#000000' FROM project",
                [],
            )?;
            let definition = json!({"name": "rules", "links": links,
                                    "budget": {"max_runs_per_day": 5}});
            workflows::create_workflow(tx, 21, &owner(), "TRK", Draft { definition })?;
            workflows::set_enabled(tx, 22, &owner(), "TRK", "rules", true)?;
            Ok(())
        })
        .await
        .unwrap();
}

/// Makes `rules` what the move of a rule without a budget would leave.
async fn took_over_a_rule(store: &Store) {
    store
        .write(|tx| {
            tx.execute(
                "UPDATE workflow SET from_rule_version = version, budget_json = '{}'
                 WHERE name = 'rules'",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn run_set(store: &Store, now: i64, settings: engine::Settings) {
    while store
        .write(move |tx| engine::step_with(tx, now, settings, &Starter))
        .await
        .unwrap()
        .more
    {}
}

fn by_person() -> Value {
    json!({"field": "actor_id", "op": "eq", "value": crate::tests_support::TEST_USER_ID})
}

fn on_change(key: &str, when: Value, action: Value) -> Value {
    json!({"key": key, "on": "issue.updated", "condition": when, "settle_seconds": 0,
           "action": action})
}

fn say(text: &str) -> Value {
    json!({"kind": "comment", "text": text})
}

async fn outcome(store: &Store, link: &'static str) -> Vec<(String, String)> {
    store
        .read(move |c| {
            let mut stmt = c.prepare(
                "SELECT state, reason FROM workflow_firing WHERE link_key = ?1 ORDER BY id",
            )?;
            let found = stmt.query_map([link], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(found.collect::<Result<_, _>>()?)
        })
        .await
        .unwrap()
}

const COMMENTS: &str = "SELECT COUNT(*) FROM comment";

#[tokio::test]
async fn blocks_run_with_agent_steps_off_and_node_links_do_not() {
    let (_dir, store) = world(0).await;
    run_engine(&store, 10).await;
    store
        .write(|tx| {
            let definition = json!({"name": "rules",
                "links": [on_change("note", by_person(), say("seen"))]});
            workflows::create_workflow(tx, 21, &owner(), "TRK", Draft { definition })?;
            workflows::set_enabled(tx, 22, &owner(), "TRK", "rules", true)?;
            Ok(())
        })
        .await
        .unwrap();
    retitle(&store, "two").await;
    let off = engine::Settings {
        agent_steps: false,
        ..Default::default()
    };
    run_set(&store, 100, off).await;
    assert_eq!(outcome(&store, "note").await[0].0, "fired");
    // `changed`, of the workflow `build`, leads to a node.
    assert_eq!(number(&store, FIRINGS).await, 1);
    assert_eq!(number(&store, RUNS).await, 0);
    assert_eq!(number(&store, COMMENTS).await, 1);
}

#[tokio::test]
async fn a_workflow_that_took_over_a_rule_needs_no_budget_until_it_is_edited() {
    let (_dir, store) = world(0).await;
    let start = on_change(
        "go",
        by_person(),
        json!({"kind": "start_agent", "agent": "bot"}),
    );
    rules(&store, json!([start])).await;
    took_over_a_rule(&store).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    assert_eq!(outcome(&store, "go").await[0].0, "fired");
    assert_eq!(number(&store, RUNS).await, 1);
    store
        .write(|tx| {
            workflows::set_enabled(tx, 110, &owner(), "TRK", "rules", false)?;
            let same = workflows::set_enabled(tx, 111, &owner(), "TRK", "rules", true)?;
            let mut definition = serde_json::to_value(&same.definition)?;
            let edit = |definition: Value| Edit {
                version: same.version,
                definition,
            };
            let kept = workflows::update_workflow(
                tx,
                112,
                &owner(),
                "TRK",
                "rules",
                edit(definition.clone()),
            )?;
            assert_eq!(kept.version, same.version);
            definition["description"] = json!("edited");
            let refused =
                workflows::update_workflow(tx, 113, &owner(), "TRK", "rules", edit(definition))
                    .unwrap_err();
            assert!(refused.to_string().contains("needs a budget"), "{refused}");
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn blocks_act_on_the_card_made_for_a_completed_initiative() {
    let (_dir, store) = world(0).await;
    let (todo, started): (i64, i64) = store
        .read(|c| {
            let column = |state: &str| {
                c.query_row(
                    "SELECT id FROM \"column\" WHERE state_type = ?1 ORDER BY position LIMIT 1",
                    [state],
                    |r| r.get(0),
                )
            };
            Ok((column("unstarted")?, column("started")?))
        })
        .await
        .unwrap();
    // The label of `rules` is the first of the project.
    rules(
        &store,
        json!([
            {"key": "make", "on": "initiative.completed", "settle_seconds": 0,
             "action": {"kind": "create_card", "title": "Test {initiative}", "column_id": todo}},
            {"key": "say", "after": "make", "action": say("{issue} {title}")},
            {"key": "tag", "after": "say", "action": {"kind": "add_label", "label_id": 1}},
            {"key": "move", "after": "tag", "action": {"kind": "move", "column_id": started}},
            {"key": "go", "after": "move", "action": {"kind": "start_agent", "agent": "bot"}},
        ]),
    )
    .await;
    store
        .write(|tx| {
            initiatives::create_initiative(
                tx,
                30,
                &owner(),
                "TRK",
                NewInitiative {
                    name: "Big".into(),
                    description: None,
                    status: Some(InitiativeStatus::Completed),
                    target_date: None,
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
    run_engine(&store, 100).await;
    assert_eq!(
        outcome(&store, "make").await,
        [("fired".into(), String::new())]
    );
    for done in [
        "SELECT COUNT(*) FROM issue WHERE number = 2 AND title = 'Test Big'
           AND initiative_id IS NOT NULL",
        "SELECT COUNT(*) FROM comment c JOIN issue i ON i.id = c.issue_id
           WHERE i.number = 2 AND c.body = 'TRK-2 Test Big'",
        "SELECT COUNT(*) FROM issue_label l JOIN issue i ON i.id = l.issue_id WHERE i.number = 2",
        "SELECT COUNT(*) FROM issue i JOIN \"column\" c ON c.id = i.column_id
           WHERE i.number = 2 AND c.state_type = 'started'",
        "SELECT COUNT(*) FROM run r JOIN issue i ON i.id = r.issue_id
           WHERE i.number = 2 AND r.workflow_link = 'make'",
    ] {
        assert_eq!(number(&store, done).await, 1, "{done}");
    }
}

#[tokio::test]
async fn what_took_over_a_rule_keeps_its_rate_limit() {
    let (_dir, store) = world(0).await;
    rules(&store, json!([on_change("note", by_person(), say("seen"))])).await;
    took_over_a_rule(&store).await;
    let settings = engine::Settings {
        rule_limits: Limits {
            per_minute: 1,
            ..Limits::default()
        },
        ..Default::default()
    };
    for (title, at) in [
        ("two", 100),
        ("three", 200),
        ("again", 300),
        ("four", 100_000),
    ] {
        retitle(&store, title).await;
        run_set(&store, at, settings).await;
    }
    let found = outcome(&store, "note").await;
    let states: Vec<&str> = found.iter().map(|f| f.0.as_str()).collect();
    assert_eq!(states, ["fired", "refused", "refused", "fired"]);
    // Two refusals within a minute are noted once.
    let noted = "SELECT COUNT(*) FROM event WHERE kind = 'workflow.rate_limited'";
    assert_eq!(number(&store, noted).await, 1);
    assert!(found[1].1.starts_with("rate limit"), "{}", found[1].1);
    // Refused as quietly as a rule: only the two blocks commented.
    assert_eq!(number(&store, COMMENTS).await, 2);
}

#[tokio::test]
async fn what_took_over_a_rule_keeps_its_chain_depth() {
    for took_over in [true, false] {
        let (_dir, store) = world(0).await;
        let labelled = json!({"field": "labels", "op": "contains", "value": 1});
        rules(
            &store,
            json!([
                on_change(
                    "tag",
                    by_person(),
                    json!({"kind": "add_label", "label_id": 1})
                ),
                on_change("note", labelled, say("tagged")),
            ]),
        )
        .await;
        if took_over {
            took_over_a_rule(&store).await;
        }
        let settings = engine::Settings {
            rule_limits: Limits {
                max_depth: 1,
                ..Limits::default()
            },
            ..Default::default()
        };
        retitle(&store, "two").await;
        run_set(&store, 100, settings).await;
        let found = outcome(&store, "note").await;
        let want = if took_over { "refused" } else { "fired" };
        assert_eq!(found[0].0, want, "{}", found[0].1);
        assert_eq!(number(&store, COMMENTS).await, i64::from(!took_over));
    }
}
