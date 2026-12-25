//! The migration that turns every idea into its initiative: ideas in every
//! stage, with requirements, links, documents, cards and an initiative one of
//! them already has, written into the schema before it.

use std::path::Path;

use crate::ideas::{self, LinkKind, NewRequirement, RequirementKind, Stage};
use crate::initiative_content;
use crate::initiatives::{self, InitiativePatch, InitiativeStatus, NewInitiative};
use crate::issues::{self, NewIssue};
use crate::tests_support::projects::create_project;
use crate::tests_support::test_actor;
use crate::{Store, documents, invariants};

pub(crate) const BEFORE: usize = 103;

/// Reading a card asks for its cycle, which an old schema cannot say: stand-ins
/// with no cycle, to drop again before the upgrade.
pub(crate) const NO_CYCLES: &str = "CREATE VIEW cycle AS SELECT 0 AS id, '' AS state;
     CREATE VIEW cycle_card AS SELECT 0 AS cycle_id, 0 AS issue_id";
pub(crate) const DROP_NO_CYCLES: &str = "DROP VIEW cycle_card; DROP VIEW cycle";

const STAGES: [(Stage, &str); 9] = [
    (Stage::Draft, "proposed"),
    (Stage::Proposed, "proposed"),
    (Stage::Approved, "planned"),
    (Stage::Planning, "planned"),
    (Stage::NeedsAnswers, "planned"),
    (Stage::BreakdownProposed, "planned"),
    (Stage::InDelivery, "active"),
    (Stage::Done, "completed"),
    (Stage::Dropped, "canceled"),
];

/// Ideas 1-9, one per stage, and 10 and 11 with a title that is taken. Idea 7
/// has an initiative whose requirement and link hold the ids of the ideas' own.
pub(crate) async fn old_database(path: &Path) {
    let store = Store::open_at_version(path, BEFORE).unwrap();
    store
        .write(|tx| {
            let actor = test_actor(tx);
            let me = actor.user_id;
            // The writes below ask which initiatives are ideas, which this
            // schema cannot say yet: none are.
            tx.execute_batch("CREATE VIEW idea_record AS SELECT 0 AS id, 0 AS initiative_id")?;
            tx.execute_batch(NO_CYCLES)?;
            create_project(tx, 1, "TRK", "Tracker", None)?;
            let named = |name: &str| NewInitiative {
                name: name.into(),
                description: Some("Old words".into()),
                ..NewInitiative::default()
            };
            let had = initiatives::create_initiative(tx, 1, &actor, "TRK", named("Had one"))?
                .initiative
                .id;
            let plain = initiatives::create_initiative(tx, 1, &actor, "TRK", named("Same"))?
                .initiative
                .id;
            let question = NewRequirement {
                text: "Already there".into(),
                kind: RequirementKind::Question,
                status: None,
            };
            initiative_content::add_requirement(tx, 2, &actor, "TRK", had, question)?;
            let kind = ideas::LinkKind::Refines;
            initiative_content::add_link(tx, 2, &actor, "TRK", had, kind, plain)?;
            let page = documents::NewDocument {
                title: "Notes".into(),
                ..Default::default()
            };
            let page = documents::create_document(tx, 3, &actor, "TRK", page)?
                .document
                .id;
            let kind = crate::projects::create_issue_type(tx, 3, &actor, "TRK", "Task")?.id;
            let card = NewIssue {
                title: "Card".into(),
                type_id: Some(kind),
                ..NewIssue::default()
            };
            let card = issues::create_issue(tx, 3, &actor, "TRK", card)?.issue.id;

            let titles = STAGES.iter().map(|(stage, _)| (stage.as_str(), *stage));
            let titles = titles.chain([("Same", Stage::Draft), ("same", Stage::Draft)]);
            for (number, (title, stage)) in (1..).zip(titles) {
                let approved = !matches!(stage, Stage::Draft | Stage::Proposed | Stage::Dropped);
                tx.execute(
                    "INSERT INTO idea (id, project_id, number, title, body, stage, version,
                         approved_version, author_id, author_kind, created, updated)
                     VALUES (?1, 1, ?1, ?2, 'Text of ' || ?2, ?3, 4, ?4, ?5, 'person', 10, 20)",
                    rusqlite::params![number, title, stage, approved.then_some(3), me],
                )?;
            }
            // Ids 1 and 2, shown the other way round.
            tx.execute(
                "INSERT INTO idea_requirement (id, idea_id, text, kind, author_id, author_kind,
                     created, updated, position)
                 VALUES (1, 7, 'Second', 'must', ?1, 'person', 11, 11, 2),
                        (2, 7, 'First', 'should', ?1, 'person', 11, 11, 1)",
                [me],
            )?;
            tx.execute(
                "INSERT INTO idea_link (id, kind, from_idea, to_idea, created, created_by)
                 VALUES (1, 'depends_on', 7, 3, 12, ?1), (2, 'conflicts_with', 2, 7, 12, ?1)",
                [me],
            )?;
            tx.execute(
                "INSERT INTO idea_document (idea_id, document_id, created, created_by)
                 VALUES (7, ?1, 13, ?2), (9, ?1, 13, ?2)",
                [page, me],
            )?;
            tx.execute(
                "INSERT INTO idea_proposal (id, idea_id, idea_version, breakdown_json, created,
                     created_by, accepted, accepted_by, initiative_id)
                 VALUES (1, 7, 4, '{}', 14, ?1, 14, ?1, ?2)",
                [me, had],
            )?;
            tx.execute(
                "INSERT INTO idea_card (issue_id, idea_id, proposal_id, idea_version, task_key)
                 VALUES (?1, 7, 1, 4, 'a')",
                [card],
            )?;
            tx.execute(
                "INSERT INTO idea_card_requirement (issue_id, requirement_id) VALUES (?1, 1)",
                [card],
            )?;
            // Idea 4 waits for its planner, on its planning card.
            let planning = NewIssue {
                title: "Plan idea 4".into(),
                type_id: Some(kind),
                ..NewIssue::default()
            };
            let planning = issues::create_issue(tx, 3, &actor, "TRK", planning)?
                .issue
                .id;
            tx.execute(
                "INSERT INTO idea_planner_card (idea_id, issue_id, created) VALUES (4, ?1, 15)",
                [planning],
            )?;
            tx.execute_batch("DROP VIEW idea_record")?;
            tx.execute_batch(DROP_NO_CYCLES)?;
            Ok(())
        })
        .await
        .unwrap();
    store.close().await;
}

#[tokio::test]
async fn ideas_in_every_stage_become_initiatives_without_loss() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    old_database(&path).await;
    let store = Store::open(&path).unwrap();

    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
    let index = store.read(crate::search::search_check).await.unwrap();
    assert!(index.is_consistent());

    let all = store.read(|c| ideas::list_ideas(c, "TRK")).await.unwrap();
    assert_eq!(all.len(), 11);
    let mut shown = Vec::new();
    for idea in &all {
        let id = idea.id;
        let (status, name): (String, String) = store
            .read(move |c| {
                Ok(c.query_row(
                    "SELECT n.stage, n.name FROM idea_record r
                     JOIN initiative n ON n.id = r.initiative_id WHERE r.id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(
            (idea.version, idea.created, idea.updated >= 20),
            (4, 10, true)
        );
        shown.push((idea.stage, status, name, idea.title.clone()));
    }
    for ((stage, status), found) in STAGES.iter().zip(&shown) {
        assert_eq!((found.0, found.1.as_str()), (*stage, *status));
    }
    assert_eq!(
        (shown[6].2.as_str(), shown[6].3.as_str()),
        ("Had one", "in_delivery")
    );
    assert_eq!(
        (shown[9].2.as_str(), shown[9].3.as_str()),
        ("Same (idea 10)", "Same")
    );
    assert_eq!(
        (shown[10].2.as_str(), shown[10].3.as_str()),
        ("same (idea 11)", "same")
    );

    let merged = store.read(|c| ideas::get_idea(c, "TRK", 7)).await.unwrap();
    assert_eq!(merged.idea.body, "Text of in_delivery\n\nOld words");
    assert_eq!(merged.idea.approved_version, Some(3));
    let requirements: Vec<_> = merged
        .requirements
        .iter()
        .map(|r| (r.id == 1 || r.id == 2, r.text.as_str()))
        .collect();
    assert_eq!(
        requirements,
        [(false, "Already there"), (true, "First"), (true, "Second")]
    );
    let links: Vec<_> = merged
        .links
        .iter()
        .map(|l| (l.id, l.kind, l.from, l.to))
        .collect();
    assert_eq!(
        links,
        [
            (1, LinkKind::DependsOn, 7, 3),
            (2, LinkKind::ConflictsWith, 2, 7)
        ]
    );
    assert_eq!(merged.documents.len(), 1);
    let cards = store
        .read(|c| crate::idea_delivery::cards(c, "TRK", 7))
        .await
        .unwrap();
    assert_eq!(cards[0].requirements, [1]);
    // A planning run that waited at the upgrade still finds its idea.
    let (waiting, context, brief) = store
        .read(|c| {
            let card: i64 =
                c.query_row("SELECT issue_id FROM idea_planner_card", [], |r| r.get(0))?;
            Ok((
                crate::idea_planner::waiting(c, card)?,
                crate::idea_planner::context_name(c, card)?,
                crate::idea_planner::brief(c, card)?,
            ))
        })
        .await
        .unwrap();
    assert!(waiting);
    assert_eq!(context, "idea-TRK-4");
    assert!(brief.contains("Text of planning"), "{brief}");
    store.close().await;
}

#[tokio::test]
async fn a_status_a_person_set_survives() {
    for status in [
        InitiativeStatus::Paused,
        InitiativeStatus::Completed,
        InitiativeStatus::Canceled,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        old_database(&path).await;
        let store = Store::open_at_version(&path, BEFORE).unwrap();
        let id = store
            .write(move |tx| {
                let id: i64 = tx.query_row(
                    "SELECT id FROM initiative WHERE name = 'Had one'",
                    [],
                    |r| r.get(0),
                )?;
                tx.execute_batch("CREATE VIEW idea_record AS SELECT 0 AS id, 0 AS initiative_id")?;
                let patch = InitiativePatch {
                    status: Some(status),
                    ..InitiativePatch::default()
                };
                initiatives::update_initiative(tx, 16, &test_actor(tx), "TRK", id, patch)?;
                tx.execute_batch("DROP VIEW idea_record")?;
                Ok(id)
            })
            .await
            .unwrap();
        store.close().await;

        let store = Store::open(&path).unwrap();
        let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
        assert!(report.ok(), "{status:?}: {:#?}", report.failed());
        let (found, reported, completions): (String, bool, i64) = store
            .read(move |c| {
                Ok(c.query_row(
                    "SELECT stage, completion_reported,
                            (SELECT COUNT(*) FROM event WHERE kind = 'initiative.completed')
                     FROM initiative WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )?)
            })
            .await
            .unwrap();
        let completed = status == InitiativeStatus::Completed;
        assert_eq!(
            (found.as_str(), reported, completions),
            (status.as_str(), completed, i64::from(completed))
        );
        let idea = store.read(|c| ideas::get_idea(c, "TRK", 7)).await.unwrap();
        assert_eq!(idea.idea.stage, Stage::InDelivery);
        assert_eq!(idea.idea.body, "Text of in_delivery\n\nOld words");
        store.close().await;
    }
}

#[tokio::test]
async fn a_failed_conversion_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    old_database(&path).await;
    // Fails near the end, after initiatives, requirements and links are moved.
    let conn = rusqlite::Connection::open(&path).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER stop BEFORE INSERT ON event WHEN NEW.kind = 'document.link_added'
         BEGIN SELECT RAISE(ABORT, 'stop here'); END;",
    )
    .unwrap();
    let state = |conn: &rusqlite::Connection| -> Vec<i64> {
        [
            "SELECT MAX(version) FROM schema_version",
            "SELECT COUNT(*) FROM sqlite_master",
            "SELECT COUNT(*) FROM event",
            "SELECT COUNT(*) FROM initiative",
            "SELECT COUNT(*) FROM initiative_requirement WHERE id = 1",
            "SELECT COUNT(*) FROM idea WHERE body LIKE 'Text of%'",
            "SELECT COUNT(*) FROM idea_requirement",
            "SELECT COUNT(*) FROM idea_link",
        ]
        .iter()
        .map(|sql| conn.query_row(sql, [], |r| r.get(0)).unwrap())
        .collect()
    };
    let before = state(&conn);
    drop(conn);

    let error = Store::open(&path).err().unwrap();
    assert!(error.to_string().contains("stop here"), "{error}");
    let conn = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(state(&conn), before);
}
