//! Assignment, deferral and the history of the inbox: each write is one
//! transaction with its event and history entry, a repeat changes nothing, and
//! a choice belongs to the item it was made for.

use super::*;
use crate::inbox_triage::{self as triage, Person};
use crate::projects::Rejection;

const DAY: i64 = 86_400_000;

/// Adds `pat`, a person (id 4), and `gone`, a disabled person (id 5).
async fn people(w: &World) {
    w.write(|tx, _, _| {
        tx.execute_batch(
            "INSERT INTO user (id, name, kind, role, disabled) VALUES
                 (4, 'pat', 'human', 'member', 0),
                 (5, 'gone', 'human', 'member', 1);",
        )?;
        Ok(())
    })
    .await;
}

async fn assign(w: &World, at: i64, number: i64, to: Option<i64>) -> Result<bool, StoreError> {
    let owner = w.owner;
    w.store
        .write(move |tx| triage::assign(tx, at, &owner, KEY, SubjectKind::Card, number, to))
        .await
}

async fn defer(
    w: &World,
    at: i64,
    number: i64,
    day: Option<&'static str>,
) -> Result<bool, StoreError> {
    let owner = w.owner;
    w.store
        .write(move |tx| triage::defer(tx, at, &owner, KEY, SubjectKind::Card, number, day))
        .await
}

async fn triaged(w: &World, now: i64) -> Vec<triage::Triaged> {
    w.store
        .read(move |c| triage::triaged(c, now, None, None))
        .await
        .unwrap()
}

async fn events(w: &World, kind: &'static str) -> i64 {
    w.store
        .read(move |c| {
            Ok(
                c.query_row("SELECT COUNT(*) FROM event WHERE kind = ?1", [kind], |r| {
                    r.get(0)
                })?,
            )
        })
        .await
        .unwrap()
}

async fn history(w: &World) -> Vec<(String, i64, Kind, String, String)> {
    w.store
        .read(|c| triage::history(c, 50))
        .await
        .unwrap()
        .into_iter()
        .map(|e| (e.actor, e.number, e.kind, e.action, e.detail))
        .collect()
}

fn rejection(result: Result<bool, StoreError>) -> Rejection {
    match result {
        Err(StoreError::Rejected(rejection)) => rejection,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn an_item_is_given_to_a_person_once_and_taken_back() {
    let w = world(2).await;
    people(&w).await;
    w.make_ready(1).await;

    assert!(assign(&w, 100, 1, Some(4)).await.unwrap());
    // The same choice again, as a retry would make it: nothing more is written.
    assert!(!assign(&w, 110, 1, Some(4)).await.unwrap());
    let items = triaged(&w, 1_000).await;
    assert_eq!(
        items[0].assignee,
        Some(Person {
            id: 4,
            name: "pat".into()
        })
    );
    assert_eq!(items[0].deferred_until, None);
    assert_eq!(events(&w, "inbox.assigned").await, 1);
    assert_eq!(
        history(&w).await,
        vec![(
            "olive".into(),
            1,
            Kind::Confirmation,
            "assigned".into(),
            "pat".into()
        )]
    );

    // Only to an enabled person, only by a person, only while it waits.
    assert!(matches!(
        rejection(assign(&w, 120, 1, Some(3)).await),
        Rejection::Invalid(_)
    ));
    assert!(matches!(
        rejection(assign(&w, 120, 1, Some(5)).await),
        Rejection::Invalid(_)
    ));
    let agent = w.agent;
    let by_agent = w
        .store
        .write(move |tx| triage::assign(tx, 120, &agent, KEY, SubjectKind::Card, 1, Some(4)))
        .await;
    assert!(matches!(rejection(by_agent), Rejection::Forbidden(_)));
    assert!(matches!(
        rejection(assign(&w, 120, 2, Some(4)).await),
        Rejection::Conflict(_)
    ));
    assert_eq!(events(&w, "inbox.assigned").await, 1);
    assert_eq!(history(&w).await.len(), 1);

    assert!(assign(&w, 130, 1, None).await.unwrap());
    assert_eq!(triaged(&w, 1_000).await[0].assignee, None);
    assert_eq!(history(&w).await[0].3, "unassigned");
    assert_eq!(history(&w).await[0].4, "pat");
    assert_eq!(events(&w, "inbox.assigned").await, 2);
}

#[tokio::test]
async fn a_choice_belongs_to_the_item_it_was_made_for() {
    let w = world(1).await;
    people(&w).await;
    w.make_ready(1).await;
    assign(&w, 100, 1, Some(4)).await.unwrap();
    defer(&w, 100, 1, Some("1970-01-05")).await.unwrap();

    // Resolved, then the same card needs a person again: a new item.
    w.write(|tx, owner, _| confirmation::confirm(tx, 200, owner, KEY, 1, None))
        .await;
    assert!(triaged(&w, 1_000).await.is_empty());
    w.move_to(1, w.todo).await;
    w.ask_person(1, 300).await;
    let items = triaged(&w, 1_000).await;
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].ranked.item.kind, Kind::NeedsPerson);
    assert_eq!(items[0].assignee, None);
    assert_eq!(items[0].deferred_until, None);
    assert_eq!(
        w.store
            .read(|c| inbox::count(c, 1_000, None))
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn a_deferred_item_leaves_the_count_until_its_day() {
    let w = world(2).await;
    w.make_ready(1).await;
    w.make_ready(2).await;
    let count = |now: i64| w.store.read(move |c| inbox::count(c, now, None));

    // Today, a past day and a malformed one are refused.
    for day in ["1970-01-01", "nonsense", "1970-02-30"] {
        assert!(matches!(
            rejection(defer(&w, 100, 1, Some(day)).await),
            Rejection::Invalid(_)
        ));
    }
    assert!(defer(&w, 100, 1, Some("1970-01-03")).await.unwrap());
    assert!(!defer(&w, 110, 1, Some("1970-01-03")).await.unwrap());
    assert_eq!(count(1_000).await.unwrap(), 1);
    let items = triaged(&w, 1_000).await;
    let deferred = items.iter().find(|t| t.ranked.item.number == 1).unwrap();
    assert_eq!(deferred.deferred_until, Some(2 * DAY));
    assert_eq!(events(&w, "inbox.deferred").await, 1);

    // On the day it waits again, by itself.
    assert_eq!(count(2 * DAY).await.unwrap(), 2);
    assert_eq!(triaged(&w, 2 * DAY).await[0].deferred_until, None);

    // Brought back early.
    assert!(defer(&w, 120, 1, None).await.unwrap());
    assert!(!defer(&w, 130, 1, None).await.unwrap());
    assert_eq!(count(1_000).await.unwrap(), 2);
    assert_eq!(events(&w, "inbox.deferred").await, 2);
    let entries = history(&w).await;
    assert_eq!(
        entries
            .iter()
            .map(|e| (e.3.as_str(), e.4.as_str()))
            .collect::<Vec<_>>(),
        vec![("undeferred", ""), ("deferred", "1970-01-03")]
    );
}

#[tokio::test]
async fn an_action_and_its_history_entry_are_one_change() {
    let w = world(2).await;
    w.make_ready(1).await;
    w.make_ready(2).await;

    w.write(|tx, owner, _| {
        triage::record(tx, 100, owner, KEY, SubjectKind::Card, 1, "confirmed", "")?;
        confirmation::confirm(tx, 100, owner, KEY, 1, None)
    })
    .await;
    assert!(w.card(1).await.is_empty());
    assert_eq!(
        history(&w).await,
        vec![(
            "olive".into(),
            1,
            Kind::Confirmation,
            "confirmed".into(),
            String::new()
        )]
    );

    // The entry is refused for an item that no longer waits, and the action
    // written before it in the same change goes with it.
    let owner = w.owner;
    let failed = w
        .store
        .write(move |tx| {
            confirmation::confirm(tx, 110, &owner, KEY, 2, None)?;
            triage::record(tx, 110, &owner, KEY, SubjectKind::Card, 1, "confirmed", "")
        })
        .await;
    assert!(matches!(
        failed,
        Err(StoreError::Rejected(Rejection::Conflict(_)))
    ));
    assert_eq!(w.card(2).await, vec![Kind::Confirmation]);
    assert_eq!(history(&w).await.len(), 1);

    // Long details are cut; entries come newest first.
    let long = "x".repeat(1_000);
    w.write(move |tx, owner, _| {
        triage::record(
            tx,
            120,
            owner,
            KEY,
            SubjectKind::Card,
            2,
            "sent_back",
            &long,
        )?;
        Ok(())
    })
    .await;
    let entries = history(&w).await;
    assert_eq!(entries[0].3, "sent_back");
    assert_eq!(entries[0].4.chars().count(), 301);
    assert_eq!(entries[1].3, "confirmed");
}
