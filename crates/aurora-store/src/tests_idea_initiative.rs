//! An idea changed through its initiative and through the documents' links:
//! the idea's stage, events and rights follow.

use rusqlite::Transaction;

use crate::auth::{Principal, Role, Scope};
use crate::documents::{self, DocumentTarget, NewDocument};
use crate::events::{self, EventFilter};
use crate::ideas::{
    self, IdeaDetail, IdeaPatch, LinkKind, NewIdea, NewRequirement, RequirementKind,
    RequirementPatch, Stage,
};
use crate::initiative_content as content;
use crate::initiatives::{self, InitiativePatch, InitiativeStatus};
use crate::projects::Rejection;
use crate::tests_support::projects::create_project;
use crate::tests_support::test_actor;
use crate::{Store, StoreError, invariants};

const ROBOT: Principal = Principal {
    user_id: 9,
    role: Role::Agent,
    scope: Scope::Write,
};

/// A person who is not an approver.
const WRITER: Principal = Principal {
    user_id: 8,
    role: Role::Member,
    scope: Scope::Write,
};

async fn write<T: Send + 'static>(
    store: &Store,
    f: impl FnOnce(&Transaction<'_>) -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    store.write(f).await
}

/// Ideas 1 and 2 of TRK; returns their initiatives.
async fn seed(store: &Store) -> (i64, i64) {
    write(store, |tx| {
        tx.execute(
            "INSERT INTO user (id, name, kind, role)
             VALUES (8, 'writer', 'human', 'member'), (9, 'robot', 'agent', 'agent')",
            [],
        )?;
        create_project(tx, 1, "TRK", "Tracker", None)?;
        let owner = test_actor(tx);
        for title in ["One", "Two"] {
            let new = NewIdea {
                title: title.into(),
                body: None,
            };
            ideas::create_idea(tx, 2, &owner, "TRK", new)?;
        }
        Ok((ideas::initiative_of(tx, 1)?, ideas::initiative_of(tx, 2)?))
    })
    .await
    .unwrap()
}

async fn idea(store: &Store, number: i64) -> IdeaDetail {
    store
        .read(move |c| ideas::get_idea(c, "TRK", number))
        .await
        .unwrap()
}

async fn kinds(store: &Store) -> Vec<String> {
    store
        .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.entity_kind == "idea")
        .map(|e| e.kind)
        .collect()
}

/// Applies the patch as `actor`, or as the owner.
async fn patch(
    store: &Store,
    actor: Option<Principal>,
    id: i64,
    patch: InitiativePatch,
) -> Result<(), StoreError> {
    write(store, move |tx| {
        let actor = actor.unwrap_or_else(|| test_actor(tx));
        initiatives::update_initiative(tx, 20, &actor, "TRK", id, patch).map(drop)
    })
    .await
}

fn to(status: InitiativeStatus) -> InitiativePatch {
    InitiativePatch {
        status: Some(status),
        ..InitiativePatch::default()
    }
}

fn text(body: &str) -> InitiativePatch {
    InitiativePatch {
        description: Some(Some(body.into())),
        ..InitiativePatch::default()
    }
}

fn forbidden<T>(result: Result<T, StoreError>) -> bool {
    matches!(result, Err(StoreError::Rejected(Rejection::Forbidden(_))))
}

fn conflict<T>(result: Result<T, StoreError>) -> bool {
    matches!(result, Err(StoreError::Rejected(Rejection::Conflict(_))))
}

async fn deliver(store: &Store) {
    write(store, |tx| {
        tx.execute(
            "UPDATE idea_record SET stage = 'in_delivery' WHERE number = 1",
            [],
        )?;
        Ok(())
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn status_moves_the_stage_for_approvers_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("a.db")).unwrap();
    let (one, two) = seed(&store).await;

    for who in [ROBOT, WRITER] {
        for status in [InitiativeStatus::Planned, InitiativeStatus::Canceled] {
            assert!(forbidden(patch(&store, Some(who), one, to(status)).await));
        }
        let approve = write(&store, move |tx| {
            content::approve_initiative(tx, 20, &who, "TRK", one, None)
        });
        assert!(forbidden(approve.await));
    }
    assert_eq!(idea(&store, 1).await.idea.stage, Stage::Draft);
    for status in [InitiativeStatus::Active, InitiativeStatus::Paused] {
        assert!(conflict(patch(&store, None, one, to(status)).await));
    }
    assert!(conflict(
        patch(&store, None, one, to(InitiativeStatus::Completed)).await
    ));

    write(&store, move |tx| {
        content::approve_initiative(tx, 20, &test_actor(tx), "TRK", one, Some(1))
    })
    .await
    .unwrap();
    let approved = idea(&store, 1).await.idea;
    assert_eq!(approved.stage, Stage::Approved);
    assert_eq!(approved.approved_version, Some(1));
    assert!(kinds(&store).await.contains(&"idea.approved".to_string()));
    assert!(conflict(
        patch(&store, None, one, to(InitiativeStatus::Proposed)).await
    ));

    // An edit of an approved idea can be approved again from either side.
    patch(&store, None, one, text("More")).await.unwrap();
    write(&store, move |tx| {
        content::approve_initiative(tx, 21, &test_actor(tx), "TRK", one, None)
    })
    .await
    .unwrap();
    assert_eq!(idea(&store, 1).await.idea.approved_version, Some(2));

    // Done needs the offer, from this side too.
    deliver(&store).await;
    assert!(forbidden(
        patch(&store, Some(ROBOT), one, to(InitiativeStatus::Completed)).await
    ));
    assert!(conflict(
        patch(&store, None, one, to(InitiativeStatus::Completed)).await
    ));

    patch(&store, None, two, to(InitiativeStatus::Canceled))
        .await
        .unwrap();
    assert_eq!(idea(&store, 2).await.idea.stage, Stage::Dropped);
    assert!(kinds(&store).await.contains(&"idea.dropped".to_string()));
    for status in [InitiativeStatus::Proposed, InitiativeStatus::Planned] {
        assert!(conflict(patch(&store, None, two, to(status)).await));
    }
    let delete = write(&store, move |tx| {
        initiatives::delete_initiative(tx, 22, &test_actor(tx), "TRK", two)
    });
    assert!(conflict(delete.await));

    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
}

#[tokio::test]
async fn edits_follow_the_ideas_rules() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("a.db")).unwrap();
    let (one, two) = seed(&store).await;

    // A draft is open to an agent, and both sides show the change.
    let renamed = InitiativePatch {
        name: Some("Renamed".into()),
        ..text("By the robot")
    };
    patch(&store, Some(ROBOT), one, renamed).await.unwrap();
    let now = idea(&store, 1).await.idea;
    assert_eq!((now.title.as_str(), now.version), ("Renamed", 2));
    assert_eq!(now.body, "By the robot");
    assert!(kinds(&store).await.contains(&"idea.updated".to_string()));
    let taken = InitiativePatch {
        name: Some("Two".into()),
        ..InitiativePatch::default()
    };
    assert!(conflict(patch(&store, None, one, taken).await));

    // A dropped idea that was never approved is closed to agents.
    patch(&store, None, two, to(InitiativeStatus::Canceled))
        .await
        .unwrap();
    assert!(forbidden(
        patch(&store, Some(ROBOT), two, text("Again")).await
    ));
    let added = write(&store, move |tx| {
        let new = NewRequirement {
            text: "Sneaked in".into(),
            kind: RequirementKind::Must,
            status: None,
        };
        content::add_requirement(tx, 21, &ROBOT, "TRK", two, new)
    });
    assert!(forbidden(added.await));
    let linked = write(&store, move |tx| {
        content::add_link(tx, 21, &ROBOT, "TRK", one, LinkKind::Refines, two)
    });
    assert!(forbidden(linked.await));
}

/// Every change that sends a delivered idea back to planning on the idea's side
/// does so from the initiative's.
#[tokio::test]
async fn edits_of_a_delivered_idea_reopen_planning() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("a.db")).unwrap();
    let (one, _) = seed(&store).await;

    deliver(&store).await;
    patch(&store, None, one, text("Changed")).await.unwrap();
    assert_eq!(idea(&store, 1).await.idea.stage, Stage::Planning);

    deliver(&store).await;
    let requirement = write(&store, move |tx| {
        let new = NewRequirement {
            text: "Must do".into(),
            kind: RequirementKind::Must,
            status: None,
        };
        content::add_requirement(tx, 21, &test_actor(tx), "TRK", one, new)
    })
    .await
    .unwrap()
    .id;
    assert_eq!(idea(&store, 1).await.idea.stage, Stage::Planning);

    deliver(&store).await;
    write(&store, move |tx| {
        let patch = RequirementPatch {
            text: Some("Must do more".into()),
            ..RequirementPatch::default()
        };
        content::update_requirement(tx, 22, &test_actor(tx), "TRK", one, requirement, patch)
    })
    .await
    .unwrap();
    assert_eq!(idea(&store, 1).await.idea.stage, Stage::Planning);

    deliver(&store).await;
    write(&store, move |tx| {
        content::remove_requirement(tx, 23, &test_actor(tx), "TRK", one, requirement)
    })
    .await
    .unwrap();
    assert_eq!(idea(&store, 1).await.idea.stage, Stage::Planning);
    let seen = kinds(&store).await;
    for kind in [
        "idea.requirement_added",
        "idea.requirement_updated",
        "idea.requirement_removed",
        "idea.replanning_opened",
    ] {
        assert!(seen.contains(&kind.to_string()), "{kind}");
    }
}

#[tokio::test]
async fn links_and_documents_show_on_the_idea() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("a.db")).unwrap();
    let (one, two) = seed(&store).await;

    let link = write(&store, move |tx| {
        content::add_link(
            tx,
            20,
            &test_actor(tx),
            "TRK",
            two,
            LinkKind::DependsOn,
            one,
        )
    })
    .await
    .unwrap();
    assert_eq!((link.from, link.to), (two, one));
    let page = write(&store, move |tx| {
        let owner = test_actor(tx);
        let new = NewDocument {
            title: "Notes".into(),
            ..Default::default()
        };
        let page = documents::create_document(tx, 20, &owner, "TRK", new)?
            .document
            .id;
        let target = DocumentTarget::Initiative(one);
        documents::add_link(tx, 20, &owner, "TRK", page, target)?;
        Ok(page)
    })
    .await
    .unwrap();
    let now = idea(&store, 1).await;
    assert_eq!((now.links.len(), now.documents.len()), (1, 1));

    // Once approved, neither side lets an agent touch them.
    patch(&store, None, one, to(InitiativeStatus::Planned))
        .await
        .unwrap();
    let detach = write(&store, move |tx| {
        let target = DocumentTarget::Initiative(one);
        documents::remove_link_to(tx, 21, &ROBOT, "TRK", page, target)
    });
    assert!(forbidden(detach.await));
    let unlink = write(&store, move |tx| {
        content::remove_link(tx, 21, &ROBOT, "TRK", two, link.id)
    });
    assert!(forbidden(unlink.await));

    write(&store, move |tx| {
        let owner = test_actor(tx);
        let target = DocumentTarget::Initiative(one);
        documents::remove_link_to(tx, 22, &owner, "TRK", page, target)?;
        content::remove_link(tx, 22, &owner, "TRK", two, link.id)?;
        // And from the idea's side the initiative follows.
        let patch = IdeaPatch {
            title: Some("From the idea".into()),
            body: None,
        };
        ideas::update_idea(tx, 23, &owner, "TRK", 1, patch)?;
        let held = initiatives::get_initiative(tx, 23, "TRK", one, None, None)?;
        assert_eq!(held.view.initiative.name, "From the idea");
        assert!(held.links.is_empty() && held.documents.is_empty());
        Ok(())
    })
    .await
    .unwrap();
    let seen = kinds(&store).await;
    for kind in [
        "idea.link_added",
        "idea.link_removed",
        "idea.document_added",
        "idea.document_removed",
    ] {
        assert!(seen.contains(&kind.to_string()), "{kind}");
    }
}
