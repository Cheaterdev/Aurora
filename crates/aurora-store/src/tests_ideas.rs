//! Ideas: versions, authors, requirements, the link graph, documents, events
//! committed with their change, request ids and persistence.

use std::path::Path;

use rusqlite::Transaction;
use serde_json::json;

use crate::auth::{Principal, Role, Scope};
use crate::documents::NewDocument;
use crate::events::{self, Event, EventFilter};
use crate::ideas::{
    self, AuthorKind, IdeaDetail, IdeaPatch, LinkKind, NewIdea, NewRequirement, RequirementKind,
    RequirementPatch, RequirementStatus, Stage,
};
use crate::projects::Rejection;
use crate::request_log::{self, Reply, RequestKey, Run};
use crate::tests_support::documents;
use crate::tests_support::projects::create_project;
use crate::tests_support::test_actor;
use crate::{Store, StoreError, replay};

const ROBOT: Principal = Principal {
    user_id: 9,
    role: Role::Agent,
    scope: Scope::Write,
};

async fn open(path: &Path) -> Store {
    Store::open(path).unwrap()
}

async fn write<T: Send + 'static>(
    store: &Store,
    f: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    store.write(f).await
}

/// Projects TRK and OPS, a person (the test actor) and a robot.
async fn seed(store: &Store) {
    write(store, |tx| {
        tx.execute(
            "INSERT INTO user (id, name, kind) VALUES (9, 'robot', 'agent')",
            [],
        )?;
        create_project(tx, 1, "TRK", "Tracker", None)?;
        create_project(tx, 1, "OPS", "Operations", None)?;
        Ok(())
    })
    .await
    .unwrap();
}

fn titled(title: &str) -> NewIdea {
    NewIdea {
        title: title.into(),
        body: None,
    }
}

async fn create(store: &Store, project: &'static str, title: &'static str) -> IdeaDetail {
    write(store, move |tx| {
        ideas::create_idea(tx, 10, &test_actor(tx), project, titled(title))
    })
    .await
    .unwrap()
}

async fn read_idea(store: &Store, number: i64) -> IdeaDetail {
    store
        .read(move |c| ideas::get_idea(c, "TRK", number))
        .await
        .unwrap()
}

async fn log(store: &Store) -> Vec<Event> {
    store
        .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
}

async fn idea_kinds(store: &Store) -> Vec<String> {
    log(store)
        .await
        .into_iter()
        .filter(|e| e.entity_kind == "idea")
        .map(|e| e.kind)
        .collect()
}

async fn link(store: &Store, from: i64, kind: LinkKind, to: i64) -> Result<i64, StoreError> {
    write(store, move |tx| {
        ideas::add_link(tx, 20, &test_actor(tx), "TRK", from, kind, to)
    })
    .await
    .map(|link| link.id)
}

fn is_conflict(result: Result<i64, StoreError>) -> bool {
    matches!(result, Err(StoreError::Rejected(Rejection::Conflict(_))))
}

fn is_invalid(result: Result<i64, StoreError>) -> bool {
    matches!(result, Err(StoreError::Rejected(Rejection::Invalid(_))))
}

async fn request_stage(
    store: &Store,
    actor: Option<Principal>,
    stage: Stage,
    version: Option<i64>,
) -> Result<IdeaDetail, StoreError> {
    write(store, move |tx| {
        let actor = actor.unwrap_or_else(|| test_actor(tx));
        let wanted = ideas::StageMove { stage, version };
        ideas::move_stage(tx, 30, &actor, "TRK", 1, wanted)
    })
    .await
}

fn is_forbidden<T>(result: &Result<T, StoreError>) -> bool {
    matches!(result, Err(StoreError::Rejected(Rejection::Forbidden(_))))
}

fn is_refused<T>(result: &Result<T, StoreError>) -> bool {
    matches!(result, Err(StoreError::Rejected(Rejection::Conflict(_))))
}

#[tokio::test]
async fn requirements_keep_the_order_people_give_them() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("test.db")).await;
    seed(&store).await;
    create(&store, "TRK", "Ordered").await;
    let mut ids = Vec::new();
    for text in ["one", "two", "three"] {
        let added = write(&store, move |tx| {
            let new = NewRequirement {
                text: text.into(),
                kind: RequirementKind::Must,
                status: None,
            };
            ideas::add_requirement(tx, 11, &test_actor(tx), "TRK", 1, new)
        })
        .await
        .unwrap();
        ids.push(added.id);
    }
    let shift = async |actor: Option<Principal>, id: i64, up: bool| {
        write(&store, move |tx| {
            let actor = actor.unwrap_or_else(|| test_actor(tx));
            ideas::move_requirement(tx, 12, &actor, "TRK", 1, id, up)
        })
        .await
    };
    let order = async || {
        let idea = read_idea(&store, 1).await;
        let texts: Vec<String> = idea.requirements.into_iter().map(|r| r.text).collect();
        (texts, idea.idea.version)
    };

    shift(None, ids[2], true).await.unwrap();
    assert_eq!(order().await.0, ["one", "three", "two"]);
    shift(None, ids[0], false).await.unwrap();
    let moved = order().await;
    assert_eq!(moved.0, ["three", "one", "two"]);
    // Past either end nothing changes, not even the version.
    shift(None, ids[2], true).await.unwrap();
    shift(None, ids[1], false).await.unwrap();
    assert_eq!(order().await, moved);

    request_stage(&store, None, Stage::Approved, None)
        .await
        .unwrap();
    assert!(is_forbidden(&shift(Some(ROBOT), ids[0], true).await));
    assert_eq!(order().await, moved);
    let kinds = idea_kinds(&store).await;
    let moves = kinds.iter().filter(|k| *k == "idea.requirement_moved");
    assert_eq!(moves.count(), 2);
    replay::replay(&log(&store).await).unwrap();
    store.close().await;
}

#[tokio::test]
async fn stages_follow_the_rules_and_approval_records_the_version() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("test.db")).await;
    seed(&store).await;
    create(&store, "TRK", "Plan").await;

    // An agent shapes the idea, but never approves, drops or confirms.
    for stage in [Stage::Proposed, Stage::Draft, Stage::Proposed] {
        let moved = request_stage(&store, Some(ROBOT), stage, None).await;
        assert_eq!(moved.unwrap().idea.stage, stage);
    }
    for stage in [Stage::Approved, Stage::Dropped, Stage::Done] {
        let refused = request_stage(&store, Some(ROBOT), stage, None).await;
        assert!(is_forbidden(&refused), "{stage:?}");
    }
    for stage in [
        Stage::Planning,
        Stage::NeedsAnswers,
        Stage::BreakdownProposed,
        Stage::InDelivery,
        Stage::Done,
    ] {
        let refused = request_stage(&store, None, stage, None).await;
        assert!(is_refused(&refused), "{stage:?}");
    }
    assert!(is_refused(
        &request_stage(&store, None, Stage::Approved, Some(7)).await
    ));

    let approved = request_stage(&store, None, Stage::Approved, Some(1))
        .await
        .unwrap();
    assert_eq!(approved.idea.stage, Stage::Approved);
    assert_eq!(approved.idea.approved_version, Some(1));
    assert!(is_refused(
        &request_stage(&store, None, Stage::Draft, None).await
    ));

    // After approval an agent cannot edit; a person can, and re-approves.
    let edit = |actor: Option<Principal>| {
        write(&store, move |tx| {
            let actor = actor.unwrap_or_else(|| test_actor(tx));
            let patch = IdeaPatch {
                body: Some("more".into()),
                ..IdeaPatch::default()
            };
            ideas::update_idea(tx, 40, &actor, "TRK", 1, patch)
        })
    };
    assert!(is_forbidden(&edit(Some(ROBOT)).await));
    let edited = edit(None).await.unwrap();
    assert_eq!(
        (edited.idea.version, edited.idea.approved_version),
        (2, Some(1))
    );
    let again = request_stage(&store, None, Stage::Approved, None)
        .await
        .unwrap();
    assert_eq!(again.idea.approved_version, Some(2));
    let events = idea_kinds(&store).await.len();
    request_stage(&store, None, Stage::Approved, None)
        .await
        .unwrap();
    assert_eq!(idea_kinds(&store).await.len(), events);

    // Delivery is reached by planning; only then can it be confirmed done.
    write(&store, |tx| {
        tx.execute("UPDATE idea SET stage = 'in_delivery'", [])?;
        Ok(())
    })
    .await
    .unwrap();
    let done = request_stage(&store, None, Stage::Done, None)
        .await
        .unwrap();
    assert_eq!(done.idea.stage, Stage::Done);
    assert!(is_refused(
        &request_stage(&store, None, Stage::Dropped, None).await
    ));
    let kinds = idea_kinds(&store).await;
    assert_eq!(kinds.last().map(String::as_str), Some("idea.done"));
    store.close().await;
}

#[tokio::test]
async fn only_the_owner_or_an_approver_approves_and_drops() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("test.db")).await;
    seed(&store).await;
    create(&store, "TRK", "Plan").await;
    write(&store, |tx| {
        tx.execute(
            "INSERT INTO user (id, name, kind, role) VALUES (8, 'mia', 'human', 'member')",
            [],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    let member = Principal {
        user_id: 8,
        role: Role::Member,
        scope: Scope::Write,
    };
    let grant = |actor: Option<Principal>, user: i64, allowed: bool| {
        write(&store, move |tx| {
            let actor = actor.unwrap_or_else(|| test_actor(tx));
            ideas::set_approver(tx, 50, &actor, "TRK", user, allowed)
        })
    };

    assert!(is_forbidden(
        &request_stage(&store, Some(member), Stage::Approved, None).await
    ));
    assert!(is_forbidden(&grant(Some(member), 8, true).await));
    assert!(matches!(
        grant(None, 9, true).await,
        Err(StoreError::Rejected(Rejection::Invalid(_)))
    ));
    assert_eq!(grant(None, 8, true).await.unwrap().len(), 1);
    assert!(grant(None, 8, false).await.unwrap().is_empty());
    assert!(is_forbidden(
        &request_stage(&store, Some(member), Stage::Dropped, None).await
    ));
    grant(None, 8, true).await.unwrap();
    let dropped = request_stage(&store, Some(member), Stage::Dropped, None).await;
    assert_eq!(dropped.unwrap().idea.stage, Stage::Dropped);
    replay::replay(&log(&store).await).unwrap();
    let index = store.read(crate::search::search_check).await.unwrap();
    assert!(index.is_consistent());
    store.close().await;
}

#[tokio::test]
async fn every_edit_raises_the_version_and_no_change_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("test.db")).await;
    seed(&store).await;

    let first = create(&store, "TRK", "  Offline mode ").await.idea;
    assert_eq!((first.number, first.version), (1, 1));
    assert_eq!(first.title, "Offline mode");
    assert_eq!(first.stage, Stage::Draft);
    assert_eq!(first.approved_version, None);
    assert_eq!(first.author_kind, AuthorKind::Person);
    assert_eq!(create(&store, "TRK", "Second").await.idea.number, 2);
    assert_eq!(create(&store, "OPS", "Other").await.idea.number, 1);

    let edit = || IdeaPatch {
        body: Some("works on a train".into()),
        ..IdeaPatch::default()
    };
    for _ in 0..2 {
        let edited = write(&store, move |tx| {
            ideas::update_idea(tx, 11, &ROBOT, "TRK", 1, edit())
        })
        .await
        .unwrap();
        assert_eq!(edited.idea.version, 2);
        assert_eq!(edited.idea.author_kind, AuthorKind::Person);
    }

    let requirement = write(&store, |tx| {
        let new = NewRequirement {
            text: "keeps changes".into(),
            kind: RequirementKind::Must,
            status: None,
        };
        ideas::add_requirement(tx, 12, &ROBOT, "TRK", 1, new)
    })
    .await
    .unwrap();
    assert_eq!(requirement.status, RequirementStatus::Open);
    assert_eq!(requirement.author_kind, AuthorKind::Assistant);
    assert_eq!(read_idea(&store, 1).await.idea.version, 3);

    let id = requirement.id;
    for _ in 0..2 {
        write(&store, move |tx| {
            let patch = RequirementPatch {
                status: Some(RequirementStatus::Answered),
                ..RequirementPatch::default()
            };
            ideas::update_requirement(tx, 13, &ROBOT, "TRK", 1, id, patch)
        })
        .await
        .unwrap();
    }
    assert_eq!(read_idea(&store, 1).await.idea.version, 4);

    // A requirement belongs to its idea only.
    let elsewhere = write(&store, move |tx| {
        ideas::remove_requirement(tx, 14, &ROBOT, "TRK", 2, id)
    })
    .await;
    assert!(matches!(
        elsewhere,
        Err(StoreError::Rejected(Rejection::NotFound(_)))
    ));
    write(&store, move |tx| {
        ideas::remove_requirement(tx, 14, &ROBOT, "TRK", 1, id)
    })
    .await
    .unwrap();
    let last = read_idea(&store, 1).await;
    assert_eq!(last.idea.version, 5);
    assert!(last.requirements.is_empty());

    assert_eq!(
        idea_kinds(&store).await,
        [
            "idea.created",
            "idea.created",
            "idea.created",
            "idea.updated",
            "idea.requirement_added",
            "idea.requirement_updated",
            "idea.requirement_removed",
        ]
    );
    let events = log(&store).await;
    let updated = events.iter().find(|e| e.kind == "idea.updated").unwrap();
    assert_eq!(updated.actor, Some(9));
    assert_eq!(
        updated.payload,
        json!({
            "number": 1,
            "version": 2,
            "changes": { "body": { "from": "", "to": "works on a train" } },
        })
    );
    store.close().await;
}

#[tokio::test]
async fn cycles_are_refused_only_in_the_kinds_that_forbid_them() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("test.db")).await;
    seed(&store).await;
    for title in ["a", "b", "c"] {
        create(&store, "TRK", title).await;
    }

    for kind in [LinkKind::DependsOn, LinkKind::PartOf] {
        link(&store, 1, kind, 2).await.unwrap();
        link(&store, 2, kind, 3).await.unwrap();
        assert!(is_conflict(link(&store, 3, kind, 1).await), "{kind:?}");
        assert!(is_conflict(link(&store, 2, kind, 1).await), "{kind:?}");
        assert!(is_conflict(link(&store, 1, kind, 2).await), "{kind:?}");
        // A second path to the same idea is no cycle.
        link(&store, 1, kind, 3).await.unwrap();
    }
    link(&store, 1, LinkKind::Refines, 2).await.unwrap();
    link(&store, 2, LinkKind::Refines, 1).await.unwrap();
    // No direction, so the reverse is the same link.
    link(&store, 2, LinkKind::ConflictsWith, 1).await.unwrap();
    assert!(is_conflict(
        link(&store, 1, LinkKind::ConflictsWith, 2).await
    ));
    link(&store, 2, LinkKind::ConflictsWith, 3).await.unwrap();
    link(&store, 3, LinkKind::ConflictsWith, 1).await.unwrap();

    assert!(is_invalid(link(&store, 1, LinkKind::Refines, 1).await));
    assert!(is_invalid(link(&store, 1, LinkKind::Refines, 99).await));

    let links = store.read(|c| ideas::list_links(c, "TRK")).await.unwrap();
    assert_eq!(links.len(), 11);
    assert_eq!(idea_kinds(&store).await.len(), 3 + 11);
    // Links are not edits of the text.
    assert_eq!(read_idea(&store, 1).await.idea.version, 1);

    let doomed = links[0].id;
    let foreign = write(&store, move |tx| {
        ideas::remove_link(tx, 30, &test_actor(tx), "TRK", 3, doomed)
    })
    .await;
    assert!(foreign.is_err());
    write(&store, move |tx| {
        ideas::remove_link(tx, 30, &test_actor(tx), "TRK", 2, doomed)
    })
    .await
    .unwrap();
    assert_eq!(
        idea_kinds(&store).await.last().map(String::as_str),
        Some("idea.link_removed")
    );
    store.close().await;
}

#[tokio::test]
async fn documents_of_the_same_project_can_be_attached() {
    let dir = tempfile::tempdir().unwrap();
    let store = open(&dir.path().join("test.db")).await;
    seed(&store).await;
    create(&store, "TRK", "a").await;
    let (own, foreign) = write(&store, |tx| {
        let mut ids = Vec::new();
        for project in ["TRK", "OPS"] {
            let new = NewDocument {
                title: "Notes".into(),
                ..NewDocument::default()
            };
            ids.push(documents::create_document(tx, 2, project, new)?.document.id);
        }
        Ok((ids[0], ids[1]))
    })
    .await
    .unwrap();

    let attach = |document: i64| {
        write(&store, move |tx| {
            ideas::add_document(tx, 20, &test_actor(tx), "TRK", 1, document)
        })
    };
    assert!(attach(foreign).await.is_err());
    let attached = attach(own).await.unwrap();
    assert_eq!(attached.documents.len(), 1);
    assert_eq!(attached.documents[0].id, own);
    assert!(attach(own).await.is_err());

    let link_id = attached.documents[0].link_id;
    write(&store, move |tx| {
        ideas::remove_document(tx, 21, &test_actor(tx), "TRK", 1, link_id)
    })
    .await
    .unwrap();
    assert!(read_idea(&store, 1).await.documents.is_empty());
    assert_eq!(
        idea_kinds(&store).await,
        [
            "idea.created",
            "idea.document_added",
            "idea.document_removed"
        ]
    );
    store.close().await;
}

#[tokio::test]
async fn change_and_event_commit_together_once_per_request_id_and_persist() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = open(&path).await;
    seed(&store).await;
    let events_before = log(&store).await.len();

    let failed: Result<(), StoreError> = write(&store, |tx| {
        ideas::create_idea(tx, 10, &test_actor(tx), "TRK", titled("lost"))?;
        Err(StoreError::Random)
    })
    .await;
    assert!(failed.is_err());
    assert_eq!(log(&store).await.len(), events_before);
    let none = store.read(|c| ideas::list_ideas(c, "TRK")).await.unwrap();
    assert!(none.is_empty());

    for attempt in 0..2 {
        let run = write(&store, |tx| {
            let actor = test_actor(tx);
            let key = RequestKey::new(actor.user_id, "create-idea-1", &[b"kept"])?;
            request_log::run(tx, Some(&key), 10, request_log::DEFAULT_RETENTION, || {
                let made = ideas::create_idea(tx, 10, &actor, "TRK", titled("kept"))?;
                Ok(Reply::new(201, serde_json::to_string(&made)?))
            })
        })
        .await
        .unwrap();
        assert_eq!(matches!(run, Run::Replayed(_)), attempt == 1);
    }
    assert_eq!(idea_kinds(&store).await, ["idea.created"]);
    store.close().await;

    let reopened = open(&path).await;
    assert_eq!(read_idea(&reopened, 1).await.idea.title, "kept");
    // The log with idea events is still one the replay accepts.
    replay::replay(&log(&reopened).await).unwrap();
    reopened.close().await;
}
