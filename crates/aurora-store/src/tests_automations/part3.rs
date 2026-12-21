//! Automations on `initiative.completed`: the event has no card, so a rule
//! makes one with `create_card` and its later actions work on it.

use serde_json::{Value, json};

use super::part2::{agent, invalid, pump_runs};
use super::*;
use crate::initiatives::{self, NewInitiative};

const COMPLETED: &str = "initiative.completed";

/// An initiative named `name` holding one new card; returns (initiative id,
/// card number).
async fn initiative_with_card(w: &World, name: &str) -> (i64, i64) {
    let name = name.to_string();
    w.store
        .write(move |tx| {
            let made = initiatives::create_initiative(
                tx,
                20,
                &owner(),
                "TRK",
                NewInitiative {
                    name,
                    description: None,
                    status: None,
                    target_date: None,
                },
            )?;
            let id = made.initiative.id;
            let card = issues::create_issue(
                tx,
                21,
                "TRK",
                NewIssue {
                    title: "the work".into(),
                    initiative: Some(id),
                    ..NewIssue::default()
                },
            )?;
            Ok((id, card.issue.number))
        })
        .await
        .unwrap()
}

fn create_card(column: i64, title: &str) -> Value {
    json!({"kind": "create_card", "title": title, "column_id": column})
}

async fn cards_of(w: &World, initiative: i64) -> Vec<(i64, String)> {
    w.store
        .read(move |c| {
            let mut stmt =
                c.prepare("SELECT number, title FROM issue WHERE initiative_id = ?1 ORDER BY id")?;
            Ok(stmt
                .query_map([initiative], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn combinations_that_cannot_work_are_refused_when_saved() {
    let w = world().await;
    agent(&w, "builder", &["TRK"], false).await;
    let on = |trigger: &str, actions: Vec<Value>| rule("r", trigger, json!({}), actions);
    let move_it = json!({"kind": "move", "column_id": w.done});
    let comment = json!({"kind": "comment", "text": "hi"});

    // Nothing that needs a card may come before the card is made.
    for action in [
        move_it.clone(),
        comment.clone(),
        json!({"kind": "add_label", "label_id": w.label}),
        json!({"kind": "assign", "assignee_id": null}),
        json!({"kind": "start_agent", "agent": "builder"}),
    ] {
        let why = invalid(add_rule_err(&w, on(COMPLETED, vec![action])).await);
        assert!(why.contains("needs a card"), "{why}");
    }
    let why = invalid(
        add_rule_err(
            &w,
            on(COMPLETED, vec![comment.clone(), create_card(w.todo, "x")]),
        )
        .await,
    );
    assert!(
        why.contains("action 1") && why.contains("create_card"),
        "{why}"
    );
    let why = invalid(
        add_rule_err(
            &w,
            on(
                COMPLETED,
                vec![create_card(w.todo, "a"), create_card(w.todo, "b")],
            ),
        )
        .await,
    );
    assert!(why.contains("at most one card"), "{why}");
    // A card-bearing event has its card already.
    let why = invalid(add_rule_err(&w, on("issue.moved", vec![create_card(w.todo, "x")])).await);
    assert!(
        why.contains("only for rules on initiative.completed"),
        "{why}"
    );
    // The card's own fields.
    let why = invalid(add_rule_err(&w, on(COMPLETED, vec![create_card(999, "x")])).await);
    assert!(why.contains("not a column of project TRK"), "{why}");
    let why = invalid(add_rule_err(&w, on(COMPLETED, vec![create_card(w.todo, "  ")])).await);
    assert!(why.contains("card title"), "{why}");
    let why = invalid(
        add_rule_err(
            &w,
            on(
                COMPLETED,
                vec![json!({"kind": "create_card", "title": "x", "column_id": w.todo, "type_id": 999})],
            ),
        )
        .await,
    );
    assert!(why.contains("not an issue type"), "{why}");

    let saved = add_rule(
        &w,
        on(
            COMPLETED,
            vec![
                create_card(w.todo, "Review {initiative}"),
                comment,
                json!({"kind": "start_agent", "agent": "builder"}),
            ],
        ),
    )
    .await;
    assert_eq!(
        saved.actions[0],
        automations::Action::CreateCard {
            title: "Review {initiative}".into(),
            column_id: w.todo,
            type_id: None,
            in_initiative: true,
        }
    );
    // The default is not written back.
    assert!(
        serde_json::to_value(&saved.actions[0]).unwrap()["in_initiative"].is_null(),
        "{:?}",
        saved.actions[0]
    );
    checks_green(&w.store).await;
}

#[tokio::test]
async fn the_rule_fires_once_creates_the_card_and_starts_the_agent_on_it() {
    let w = world().await;
    agent(&w, "builder", &["TRK"], false).await;
    add_rule(
        &w,
        rule(
            "retro",
            COMPLETED,
            json!({"field": "payload.marked", "op": "eq", "value": false}),
            vec![
                create_card(w.todo, "Retro of {initiative}"),
                json!({"kind": "comment", "text": "{issue} follows {initiative} ({rule})"}),
                json!({"kind": "start_agent", "agent": "builder"}),
            ],
        ),
    )
    .await;
    let (initiative, card) = initiative_with_card(&w, "Launch").await;
    move_to(&w, card, w.done).await;
    let started = pump_runs(&w, Limits::default(), 100).await;

    let cards = cards_of(&w, initiative).await;
    assert_eq!(cards.len(), 2, "{cards:?}");
    let (made, title) = &cards[1];
    assert_eq!(title, "Retro of Launch");
    let detail = issue_of(&w, *made).await;
    assert_eq!(detail.issue.column_id, w.todo);
    assert_eq!(
        comments_of(&w, *made).await,
        [format!("TRK-{made} follows Launch (retro)")]
    );
    // The fake agent was started on the new card, not on the finished one.
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].run.issue_number, *made);
    let log = firings(&w).await;
    assert_eq!(
        log.iter().map(|f| f.outcome.as_str()).collect::<Vec<_>>(),
        ["fired"]
    );

    // Handling the log again changes nothing.
    assert!(pump_runs(&w, Limits::default(), 101).await.is_empty());
    assert_eq!(firings(&w).await.len(), 1);
    assert_eq!(cards_of(&w, initiative).await.len(), 2);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_card_the_rule_made_does_not_start_an_endless_chain() {
    let w = world().await;
    agent(&w, "builder", &["TRK"], false).await;
    add_rule(
        &w,
        rule(
            "follow-up",
            COMPLETED,
            json!({}),
            vec![
                create_card(w.todo, "Follow up {initiative}"),
                json!({"kind": "start_agent", "agent": "builder"}),
            ],
        ),
    )
    .await;
    let (initiative, card) = initiative_with_card(&w, "Launch").await;
    move_to(&w, card, w.done).await;
    pump_runs(&w, Limits::default(), 100).await;
    let cards = cards_of(&w, initiative).await;
    assert_eq!(cards.len(), 2);

    // The agent finishes the card the rule made: the initiative completes
    // again, and that completion is the rule's own doing.
    move_to(&w, cards[1].0, w.done).await;
    assert!(pump_runs(&w, Limits::default(), 200).await.is_empty());
    let log = firings(&w).await;
    assert_eq!(
        log.iter().map(|f| f.outcome.as_str()).collect::<Vec<_>>(),
        ["fired", "refused"]
    );
    assert!(log[1].reason.contains("loop"), "{}", log[1].reason);
    assert_eq!(cards_of(&w, initiative).await.len(), 2);
    let completions = all_events(&w.store)
        .await
        .into_iter()
        .filter(|e| e.kind == COMPLETED)
        .count();
    assert_eq!(completions, 2);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_card_made_outside_the_initiative_leaves_it_complete() {
    let w = world().await;
    add_rule(
        &w,
        rule(
            "note",
            COMPLETED,
            json!({}),
            vec![json!({
                "kind": "create_card", "title": "Announce {initiative}",
                "column_id": w.todo, "in_initiative": false
            })],
        ),
    )
    .await;
    let (initiative, card) = initiative_with_card(&w, "Launch").await;
    move_to(&w, card, w.done).await;
    pump(&w, Limits::default(), 100).await;
    assert_eq!(cards_of(&w, initiative).await.len(), 1);
    let made = w
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT initiative_id FROM issue WHERE title = 'Announce Launch'",
                [],
                |r| r.get::<_, Option<i64>>(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(made, None);
    assert_eq!(firings(&w).await.len(), 1);
    checks_green(&w.store).await;
}
