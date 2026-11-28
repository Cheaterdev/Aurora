//! The plan of a workflow and its version.

use super::*;
use crate::documents::{self, DocumentPatch, NewDocument};
use crate::issues::IssuePatch;
use crate::workflow_plan::Plan;

async fn current(store: &Store) -> workflows::Workflow {
    store
        .read(|c| workflows::get_workflow(c, &owner(), "TRK", "build"))
        .await
        .unwrap()
}

async fn plan(store: &Store) -> Plan {
    current(store).await.plan.unwrap()
}

/// The new version, which must differ from `before`.
async fn changed(store: &Store, before: &str) -> String {
    let now = plan(store).await.version;
    assert_ne!(now, before);
    now
}

async fn patch_card(store: &Store, number: i64, patch: IssuePatch) {
    store
        .write(move |tx| {
            issues::update_issue(tx, 10, "TRK", number, patch)?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn sql(store: &Store, statement: &'static str) {
    store
        .write(move |tx| {
            tx.execute(statement, [])?;
            Ok(())
        })
        .await
        .unwrap();
}

/// Gives the workflow a plan: a new label and a new document; card 1 is in it.
pub(super) async fn name_a_plan(store: &Store) -> (i64, i64) {
    let (label, document) = store
        .write(|tx| {
            tx.execute(
                "INSERT INTO label (project_id, name, color)
                 SELECT id, 'plan', '#000000' FROM project",
                [],
            )?;
            let label = tx.last_insert_rowid();
            let new = NewDocument {
                title: "Plan".into(),
                body: Some("first".into()),
                parent: None,
            };
            let document = documents::create_document(tx, 5, &owner(), "TRK", new)?
                .document
                .id;
            let now = workflows::get_workflow(tx, &owner(), "TRK", "build")?;
            let mut definition = serde_json::to_value(&now.definition)?;
            definition["plan_label"] = json!(label);
            definition["plan_document"] = json!(document);
            let edit = workflows::Edit {
                version: now.version,
                definition,
            };
            workflows::update_workflow(tx, 7, &owner(), "TRK", "build", edit)?;
            Ok((label, document))
        })
        .await
        .unwrap();
    let patch = IssuePatch {
        labels: Some(vec![label]),
        ..Default::default()
    };
    patch_card(store, 1, patch).await;
    (label, document)
}

#[tokio::test]
async fn the_plan_version_follows_what_the_plan_is_made_of() {
    let (_dir, store) = world(0).await;
    assert_eq!(current(&store).await.plan, None);
    let (label, document) = name_a_plan(&store).await;
    let first = plan(&store).await;
    assert_eq!(first.cards, ["TRK-1"]);
    assert_eq!(plan(&store).await, first);

    // A card outside the plan is no part of it.
    sql(
        &store,
        "INSERT INTO issue (project_id, number, type_id, column_id, title, position,
                            created, updated)
         SELECT project_id, 2, type_id, column_id, 'blocker', 2, 1, 1 FROM issue",
    )
    .await;
    assert_eq!(plan(&store).await, first);

    patch_card(
        &store,
        1,
        IssuePatch {
            title: Some("two".into()),
            ..Default::default()
        },
    )
    .await;
    let version = changed(&store, &first.version).await;

    // A blocking link from outside, then the blocker closing.
    sql(
        &store,
        "INSERT INTO issue_link (from_issue_id, to_issue_id, kind, created)
         SELECT MAX(id), MIN(id), 'blocks', 1 FROM issue",
    )
    .await;
    let version = changed(&store, &version).await;
    sql(
        &store,
        "UPDATE issue SET column_id =
             (SELECT id FROM \"column\" WHERE state_type = 'completed' LIMIT 1)
         WHERE number = 2",
    )
    .await;
    let version = changed(&store, &version).await;

    store
        .write(move |tx| {
            let patch = DocumentPatch {
                body: Some("second".into()),
                ..Default::default()
            };
            documents::update_document(tx, 20, &owner(), "TRK", document, patch)?;
            Ok(())
        })
        .await
        .unwrap();
    let version = changed(&store, &version).await;

    // A card joins and leaves.
    let join = IssuePatch {
        labels: Some(vec![label]),
        ..Default::default()
    };
    patch_card(&store, 2, join).await;
    assert_eq!(plan(&store).await.cards, ["TRK-1", "TRK-2"]);
    changed(&store, &version).await;
    let leave = IssuePatch {
        labels: Some(Vec::new()),
        ..Default::default()
    };
    patch_card(&store, 2, leave).await;
    // The same plan again has the same version.
    assert_eq!(plan(&store).await.version, version);
}

async fn accept(
    store: &Store,
    actor: Principal,
    version: &str,
) -> Result<workflows::Workflow, StoreError> {
    let request = workflows::AcceptPlan {
        version: version.into(),
    };
    store
        .write(move |tx| workflows::accept_plan(tx, 30, &actor, "TRK", "build", request))
        .await
}

#[tokio::test]
async fn a_person_accepts_the_plan_version_they_read() {
    let (_dir, store) = world(0).await;
    assert!(accept(&store, owner(), "none").await.is_err());
    name_a_plan(&store).await;
    let first = plan(&store).await;
    assert_eq!(first.validated, None);

    let mut agent = owner();
    agent.role = Role::Agent;
    assert!(accept(&store, agent, &first.version).await.is_err());
    assert!(accept(&store, owner(), "stale").await.is_err());
    assert_eq!(plan(&store).await.validated, None);

    accept(&store, owner(), &first.version).await.unwrap();
    accept(&store, owner(), &first.version).await.unwrap();
    let accepted = plan(&store).await.validated.unwrap();
    assert_eq!(accepted.version, first.version);
    assert_eq!(accepted.at, 30);
    let events: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM event WHERE kind = 'workflow.plan_accepted'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(events, 1);

    // A change leaves the old acceptance in place, behind the new version.
    let patch = IssuePatch {
        title: Some("two".into()),
        ..Default::default()
    };
    patch_card(&store, 1, patch).await;
    let now = plan(&store).await;
    assert_ne!(now.version, first.version);
    assert_eq!(now.validated, Some(accepted));
}

#[tokio::test]
async fn a_plan_label_must_be_known_and_come_with_a_document() {
    let (_dir, store) = world(0).await;
    let mut definition = serde_json::to_value(&current(&store).await.definition).unwrap();
    definition["plan_label"] = json!(999);
    let report = store
        .read(move |c| workflows::check_draft(c, &owner(), "TRK", Draft { definition }))
        .await
        .unwrap();
    let paths: Vec<&str> = report.problems.iter().map(|p| p.path.as_str()).collect();
    assert_eq!(paths, ["plan_label", "plan_label"]);
}
