//! Initiatives turned into top cards: what the card gets, and that doing it
//! again adds nothing.

use crate::auth::Principal;
use crate::documents::{self, DocumentTarget, NewDocument};
use crate::events::{self, EventFilter};
use crate::ideas::{self, LinkKind, NewIdea, NewRequirement, RequirementKind};
use crate::initiative_content as content;
use crate::initiatives::{self, InitiativeStatus, NewInitiative};
use crate::issues::{self, NewIssue};
use crate::projects::StateType;
use crate::tests_support::projects::{create_issue_type, create_project};
use crate::tests_support::test_actor;
use crate::{Store, StoreError, initiative_cards, invariants, replay};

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
