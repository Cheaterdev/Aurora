//! Initiatives turned into top cards: what the card gets, and that doing it
//! again adds nothing.

use crate::auth::Principal;
use crate::automations::{NewRule, Trigger};
use crate::documents::{self, DocumentTarget, NewDocument};
use crate::events::{self, EventFilter};
use crate::ideas::{self, LinkKind, NewIdea, NewRequirement, RequirementKind};
use crate::initiative_content as content;
use crate::initiatives::{self, InitiativeStatus, NewInitiative};
use crate::issues::{self, NewIssue};
use crate::migrations::MIGRATIONS;
use crate::projects::StateType;
use crate::tests_support::projects::{create_issue_type, create_project};
use crate::tests_support::test_actor;
use crate::workflows::{initiative_switch, rule_view};
use crate::{OpenOptions, Store, StoreError, initiative_cards, invariants, replay};

async fn write<T: Send + 'static>(
    store: &Store,
    f: impl FnOnce(&rusqlite::Transaction<'_>, &Principal) -> Result<T, StoreError> + Send + 'static,
) -> T {
    store.write(move |tx| f(tx, &test_actor(tx))).await.unwrap()
}

fn named(name: &str, status: InitiativeStatus) -> NewInitiative {
    NewInitiative {
        name: name.into(),
        description: Some(format!("About {name}.")),
        status: Some(status),
        target_date: None,
    }
}

async fn checks_green(store: &Store) {
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
    let log = store
        .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap();
    let from_log = replay::replay(&log).unwrap();
    let from_tables = store.read(replay::table_snapshot).await.unwrap();
    assert_eq!(replay::diff(&from_log, &from_tables), Vec::<String>::new());
}

#[tokio::test]
async fn an_initiative_becomes_a_top_card_with_its_content_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    write(&store, |tx, actor| {
        create_project(tx, 1, "TRK", "Tracker", None)?;
        create_issue_type(tx, 1, "TRK", "Task")?;
        let big = initiatives::create_initiative(
            tx,
            2,
            actor,
            "TRK",
            named("Big", InitiativeStatus::Planned),
        )?
        .initiative
        .id;
        let base = initiatives::create_initiative(
            tx,
            2,
            actor,
            "TRK",
            named("Base", InitiativeStatus::Canceled),
        )?
        .initiative
        .id;
        content::add_requirement(
            tx,
            3,
            actor,
            "TRK",
            big,
            NewRequirement {
                text: "Keeps everything".into(),
                kind: RequirementKind::Must,
                status: None,
            },
        )?;
        content::add_link(tx, 3, actor, "TRK", big, LinkKind::DependsOn, base)?;
        let document = documents::create_document(
            tx,
            3,
            actor,
            "TRK",
            NewDocument {
                title: "Design".into(),
                body: None,
                parent: None,
            },
        )?
        .document
        .id;
        documents::add_link(
            tx,
            3,
            actor,
            "TRK",
            document,
            DocumentTarget::Initiative(big),
        )?;
        for title in ["part one", "part two"] {
            issues::create_issue(
                tx,
                4,
                actor,
                "TRK",
                NewIssue {
                    title: title.into(),
                    initiative: Some(big),
                    ..NewIssue::default()
                },
            )?;
        }
        let idea = NewIdea {
            title: "Someday".into(),
            body: None,
        };
        ideas::create_idea(tx, 5, actor, "TRK", idea)?;
        Ok(())
    })
    .await;

    assert_eq!(
        write(&store, |tx, _| initiative_cards::convert(tx)).await,
        3
    );
    checks_green(&store).await;

    let card = |title: &'static str| {
        store.read(move |c| {
            let row = c.query_row(
                "SELECT i.number, i.description, c.state_type,
                        (SELECT count(*) FROM issue s WHERE s.parent_id = i.id),
                        (SELECT count(*) FROM document_link d WHERE d.issue_id = i.id),
                        (SELECT count(*) FROM issue_link l
                         WHERE l.to_issue_id = i.id AND l.kind = 'blocks')
                 FROM issue i JOIN \"column\" c ON c.id = i.column_id WHERE i.title = ?1",
                [title],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, StateType>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                },
            )?;
            Ok(row)
        })
    };
    let (_, text, state, subtasks, documents, blockers) = card("Big").await.unwrap();
    assert!(text.starts_with("About Big."));
    assert!(text.contains("- [ ] Keeps everything (must, open)"));
    assert_eq!(state, StateType::Backlog);
    assert_eq!((subtasks, documents, blockers), (2, 1, 1));
    assert_eq!(card("Base").await.unwrap().2, StateType::Canceled);
    assert_eq!(card("Someday").await.unwrap().2, StateType::Idea);

    assert_eq!(
        write(&store, |tx, _| initiative_cards::convert(tx)).await,
        0
    );
    let cards: i64 = write(&store, |tx, _| {
        Ok(tx.query_row("SELECT count(*) FROM issue", [], |r| r.get(0))?)
    })
    .await;
    assert_eq!(cards, 5);
}

#[tokio::test]
async fn an_open_proposal_and_the_ideas_notes_are_carried_over_with_nothing_started() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let long = "x".repeat(issues::MAX_DESCRIPTION_CHARS);
    write(&store, move |tx, actor| {
        create_project(tx, 1, "TRK", "Tracker", None)?;
        create_issue_type(tx, 1, "TRK", "Task")?;
        for title in ["Waiting", "Busy"] {
            let idea = NewIdea {
                title: title.into(),
                body: None,
            };
            ideas::create_idea(tx, 2, actor, "TRK", idea)?;
        }
        let breakdown = r#"{"tasks":[
            {"key":"a","title":"First","goal":"G","done_when":"D","size":"small"},
            {"key":"b","title":"Second","goal":"G","done_when":"D","size":"large",
             "depends_on":["a"]}]}"#;
        // The idea records are written directly: getting there through planning
        // is covered by the planning tests.
        tx.execute(
            "UPDATE idea_record SET stage = 'breakdown_proposed', title = 'Once ' || id",
            [],
        )?;
        tx.execute(
            "INSERT INTO idea_proposal (idea_id, idea_version, breakdown_json, created,
                                        created_by)
             SELECT id, 1, ?1, 3, ?2 FROM idea_record",
            rusqlite::params![breakdown, actor.user_id],
        )?;
        tx.execute(
            "INSERT INTO idea_discovery (idea_id, idea_version, report_json, created,
                                         created_by)
             SELECT id, 1, ?1, 3, ?2 FROM idea_record",
            rusqlite::params![
                r#"{"existing":"A list","feasibility":"Easy","size":"small"}"#,
                actor.user_id
            ],
        )?;
        tx.execute(
            "INSERT INTO idea_evaluation (idea_id, idea_version, note, outcomes_json,
                                          author_kind, created, created_by)
             SELECT id, 1, 'Worked well', '[]', 'human', 4, ?1 FROM idea_record",
            [actor.user_id],
        )?;
        tx.execute(
            "UPDATE initiative SET description = ?1 || 'the end' WHERE name = 'Waiting'",
            [long],
        )?;
        let busy: i64 = tx.query_row("SELECT id FROM initiative WHERE name = 'Busy'", [], |r| {
            r.get(0)
        })?;
        let work = issues::create_issue(
            tx,
            4,
            actor,
            "TRK",
            NewIssue {
                title: "under way".into(),
                initiative: Some(busy),
                ..NewIssue::default()
            },
        )?;
        let started = tx.query_row(
            "SELECT id FROM \"column\" WHERE state_type = 'started'",
            [],
            |r| r.get(0),
        )?;
        let target = issues::MoveTarget {
            column_id: started,
            ..issues::MoveTarget::default()
        };
        issues::move_issue(tx, 4, actor, "TRK", work.issue.number, target)?;
        Ok(())
    })
    .await;

    // The rows written by hand above are not in the log; the conversion must
    // add nothing to that difference.
    let differences = || async {
        let log = store
            .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
            .await
            .unwrap();
        let tables = store.read(replay::table_snapshot).await.unwrap();
        replay::diff(&replay::replay(&log).unwrap(), &tables)
    };
    let before = differences().await;
    assert_eq!(
        write(&store, |tx, _| initiative_cards::convert(tx)).await,
        2
    );
    assert_eq!(differences().await, before);

    let strings = |sql: &'static str| {
        store.read(move |c| {
            let found = c
                .prepare(sql)?
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(found)
        })
    };
    let states = strings(
        "SELECT i.title || ' ' || c.state_type || ' ' || COALESCE(p.title, '-')
         FROM issue i JOIN \"column\" c ON c.id = i.column_id
         LEFT JOIN issue p ON p.id = i.parent_id ORDER BY i.title",
    )
    .await
    .unwrap();
    assert_eq!(
        states,
        [
            "Busy backlog -",
            "First backlog Waiting",
            "Second backlog Waiting",
            "Waiting proposal -",
            "under way started Busy",
        ]
    );
    let waits = strings(
        "SELECT f.title || '>' || t.title FROM issue_link l
         JOIN issue f ON f.id = l.from_issue_id JOIN issue t ON t.id = l.to_issue_id
         WHERE l.kind = 'blocks'",
    )
    .await
    .unwrap();
    assert_eq!(waits, ["First>Second"]);
    let comments = |title: &'static str| {
        store.read(move |c| {
            let all: String = c.query_row(
                "SELECT group_concat(m.body, '|') FROM comment m
                 JOIN issue i ON i.id = m.issue_id WHERE i.title = ?1",
                [title],
                |r| r.get(0),
            )?;
            Ok(all)
        })
    };
    let waiting = comments("Waiting").await.unwrap();
    for part in ["the end", "The idea's title: Once", "A list", "Worked well"] {
        assert!(waiting.contains(part), "{part}: {waiting}");
    }
    // Work under way cannot be held, so the proposal is only written down.
    let busy = comments("Busy").await.unwrap();
    assert!(busy.contains("Proposed tasks:\n- First"), "{busy}");
    assert_eq!(strings("SELECT status FROM run").await.unwrap().len(), 0);
}

#[tokio::test]
async fn the_upgrade_switches_off_what_waited_for_a_finished_initiative() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    write(&store, |tx, actor| {
        create_project(tx, 1, "TRK", "Tracker", None)?;
        create_issue_type(tx, 1, "TRK", "Task")?;
        initiatives::create_initiative(
            tx,
            2,
            actor,
            "TRK",
            named("Big", InitiativeStatus::Planned),
        )?;
        let say = serde_json::json!({"kind": "comment", "text": "Hello"});
        for (name, event, action) in [
            ("After the initiative", "issue.moved", say.clone()),
            ("On a new card", "issue.created", say),
        ] {
            let rule = NewRule {
                name: name.into(),
                trigger: Trigger {
                    event: event.into(),
                },
                condition: None,
                actions: vec![action],
                enabled: None,
            };
            rule_view::create_rule(tx, 3, actor, "TRK", rule)?;
        }
        // As a release that still had the trigger stored it.
        tx.execute(
            "UPDATE workflow_link SET trigger_kind = 'initiative.completed'
             WHERE workflow_id = (SELECT id FROM workflow WHERE name = 'After the initiative')",
            [],
        )?;
        Ok(())
    })
    .await;

    let workflows = || {
        store.read(|c| {
            let found = c
                .prepare(
                    "SELECT w.name, w.enabled, w.off_reason <> '', l.body_json
                     FROM workflow w JOIN workflow_link l ON l.workflow_id = w.id
                     ORDER BY w.name",
                )?
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, bool>(1)?,
                        r.get::<_, bool>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(found)
        })
    };
    let before = workflows().await.unwrap();
    write(&store, |tx, _| initiative_switch::run(tx)).await;
    let after = workflows().await.unwrap();
    checks_green(&store).await;

    let states: Vec<_> = after.iter().map(|w| (w.0.as_str(), w.1, w.2)).collect();
    assert_eq!(
        states,
        [
            ("After the initiative", false, true),
            ("On a new card", true, false),
        ]
    );
    // What they would do is kept for a person to redo.
    for (old, new) in before.iter().zip(&after) {
        assert_eq!(old.3, new.3);
    }

    write(&store, |tx, _| initiative_switch::run(tx)).await;
    assert_eq!(workflows().await.unwrap(), after);
    let counts: (i64, i64) = write(&store, |tx, _| {
        Ok(tx.query_row(
            "SELECT (SELECT count(*) FROM issue), (SELECT count(*) FROM run)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?)
    })
    .await;
    assert_eq!(counts, (1, 0));
}

#[tokio::test]
async fn opening_an_older_database_turns_its_initiatives_and_ideas_into_cards() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let before = MIGRATIONS.iter().position(|m| m.version == 139).unwrap();
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..before]).unwrap();
    write(&old, |tx, actor| {
        create_project(tx, 1, "TRK", "Tracker", None)?;
        create_issue_type(tx, 1, "TRK", "Task")?;
        let big = named("Big", InitiativeStatus::Planned);
        let big = initiatives::create_initiative(tx, 2, actor, "TRK", big)?;
        let work = NewIssue {
            title: "work".into(),
            initiative: Some(big.initiative.id),
            ..NewIssue::default()
        };
        issues::create_issue(tx, 3, actor, "TRK", work)?;
        let idea = NewIdea {
            title: "Waiting".into(),
            body: None,
        };
        ideas::create_idea(tx, 4, actor, "TRK", idea)?;
        tx.execute("UPDATE idea_record SET stage = 'breakdown_proposed'", [])?;
        tx.execute(
            "INSERT INTO idea_proposal (idea_id, idea_version, breakdown_json, created,
                                        created_by)
             SELECT id, 1, ?1, 5, ?2 FROM idea_record",
            rusqlite::params![
                r#"{"tasks":[{"key":"a","title":"First","goal":"G","done_when":"D",
                              "size":"small"}]}"#,
                actor.user_id
            ],
        )?;
        let rule = NewRule {
            name: "After the initiative".into(),
            trigger: Trigger {
                event: "issue.moved".into(),
            },
            condition: None,
            actions: vec![serde_json::json!({"kind": "comment", "text": "Hello"})],
            enabled: None,
        };
        rule_view::create_rule(tx, 6, actor, "TRK", rule)?;
        // As a release that still had the trigger stored it.
        tx.execute(
            "UPDATE workflow_link SET trigger_kind = 'initiative.completed'",
            [],
        )?;
        Ok(())
    })
    .await;
    old.close().await;

    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    assert!(store.open_report().backup.is_some(), "no backup taken");
    let found: (Vec<String>, i64, i64, i64) = store
        .read(|c| {
            let cards = c
                .prepare(
                    "SELECT i.title || ' < ' || COALESCE(p.title, '-')
                     FROM issue i LEFT JOIN issue p ON p.id = i.parent_id ORDER BY i.title",
                )?
                .query_map([], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            let counts = c.query_row(
                "SELECT (SELECT COUNT(*) FROM initiative),
                        (SELECT COUNT(*) FROM workflow WHERE enabled = 1),
                        (SELECT COUNT(*) FROM run)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            Ok((cards, counts.0, counts.1, counts.2))
        })
        .await
        .unwrap();
    assert_eq!(
        found.0,
        ["Big < -", "First < Waiting", "Waiting < -", "work < Big",]
    );
    assert_eq!(
        (found.1, found.2, found.3),
        (2, 0, 0),
        "old rows kept, rule off"
    );
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
}
