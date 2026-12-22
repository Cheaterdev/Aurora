//! Artifacts: names, revisions, content addressing, limits, serving rules and events.

use crate::artifacts::{
    self, Content, DEFAULT_MAX_FILE_BYTES, NewArtifact, NewRevision, SettingsChange, hash_of,
};
use crate::auth::{Principal, Role, Scope};
use crate::events::{self, Event, EventFilter};
use crate::projects::Rejection;
use crate::tests_support::issues::{NewIssue, create_issue};
use crate::tests_support::projects::{create_issue_type, create_project};
use crate::{Store, StoreError};

const OWNER: Principal = principal(1, Role::Owner);
const ANN: Principal = principal(2, Role::Member);

const fn principal(user_id: i64, role: Role) -> Principal {
    Principal {
        user_id,
        role,
        scope: Scope::Write,
    }
}

fn rejection(err: StoreError) -> Rejection {
    match err {
        StoreError::Rejected(rejection) => rejection,
        other => panic!("expected a rejection, got {other}"),
    }
}

/// Users 1 Owner and 2 ann; project TRK with issues 1 and 2.
async fn setup() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role, disabled) VALUES
                    (1, 'Owner', 'human', 'owner', 0),
                    (2, 'ann', 'human', 'member', 0);",
            )?;
            create_project(tx, 1, "TRK", "TRK", None)?;
            create_issue_type(tx, 1, "TRK", "Task")?;
            for title in ["one", "two"] {
                create_issue(
                    tx,
                    2,
                    "TRK",
                    NewIssue {
                        title: title.into(),
                        ..NewIssue::default()
                    },
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
    (dir, store)
}

fn file(bytes: &[u8]) -> Content {
    Content::File {
        sha256: hash_of(bytes),
        size: bytes.len() as i64,
    }
}

fn revision(bytes: &[u8], media_type: &str) -> NewRevision {
    NewRevision {
        content: file(bytes),
        media_type: media_type.into(),
        run_id: None,
        source_revision: None,
    }
}

fn new_artifact(name: &str, bytes: &[u8], media_type: &str) -> NewArtifact {
    NewArtifact {
        name: name.into(),
        kind: None,
        revision: revision(bytes, media_type),
    }
}

async fn add(
    s: &Store,
    who: Principal,
    issue: i64,
    new: NewArtifact,
) -> Result<artifacts::Artifact, StoreError> {
    s.write(move |tx| artifacts::add_artifact(tx, 100, &who, "TRK", issue, new))
        .await
}

async fn log(s: &Store, kind: &str) -> Vec<Event> {
    let kind = kind.to_string();
    s.read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == kind)
        .collect()
}

#[tokio::test]
async fn an_artifact_gets_numbered_revisions_that_are_all_kept() {
    let (_dir, s) = setup().await;
    let first = add(&s, ANN, 1, new_artifact("logo.png", b"one", "image/png"))
        .await
        .unwrap();
    assert_eq!(first.kind, "image");
    assert_eq!(first.issue.identifier, "TRK-1");
    assert_eq!(first.revision_count, 1);
    assert_eq!(first.revisions[0].number, 1);
    assert_eq!(first.revisions[0].created_by, Some(2));

    let id = first.id;
    let second = s
        .write(move |tx| {
            artifacts::add_revision(tx, 200, &OWNER, "TRK", id, revision(b"two!", "image/png"))
        })
        .await
        .unwrap();
    assert_eq!(second.revision_count, 2);
    assert_eq!(
        second
            .revisions
            .iter()
            .map(|r| r.number)
            .collect::<Vec<_>>(),
        [1, 2]
    );
    assert_eq!(second.latest.as_ref().unwrap().size, 4);
    assert_eq!(second.revisions[0].sha256, Some(hash_of(b"one")));

    let listed = s
        .read(|c| artifacts::list_artifacts(c, "TRK", 1))
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
    assert!(
        listed[0].revisions.is_empty(),
        "a list has no revision list"
    );
    assert_eq!(listed[0].latest.as_ref().unwrap().number, 2);
    let other = s
        .read(|c| artifacts::list_artifacts(c, "TRK", 2))
        .await
        .unwrap();
    assert!(other.is_empty());
}

#[tokio::test]
async fn names_are_unique_per_card_and_checked() {
    let (_dir, s) = setup().await;
    add(&s, ANN, 1, new_artifact("a.txt", b"x", "text/plain"))
        .await
        .unwrap();
    let again = add(&s, ANN, 1, new_artifact("a.txt", b"y", "text/plain"))
        .await
        .unwrap_err();
    assert!(matches!(rejection(again), Rejection::Conflict(_)));
    // The same name on another card is fine.
    add(&s, ANN, 2, new_artifact("a.txt", b"y", "text/plain"))
        .await
        .unwrap();
    for bad in ["", "   ", "a\nb", &"x".repeat(201)] {
        let err = add(&s, ANN, 1, new_artifact(bad, b"z", "text/plain"))
            .await
            .unwrap_err();
        assert!(matches!(rejection(err), Rejection::Invalid(_)), "{bad:?}");
    }
    let missing = add(&s, ANN, 99, new_artifact("n", b"z", "text/plain"))
        .await
        .unwrap_err();
    assert!(matches!(rejection(missing), Rejection::NotFound(_)));
}

#[tokio::test]
async fn media_types_come_from_the_allow_list() {
    let (_dir, s) = setup().await;
    let upper = add(
        &s,
        ANN,
        1,
        new_artifact("p", b"x", "IMAGE/PNG; charset=binary"),
    )
    .await
    .unwrap();
    assert_eq!(upper.latest.unwrap().media_type, "image/png");
    for bad in ["application/x-evil", "text/html-ish", "", "image/*"] {
        let err = add(&s, ANN, 1, new_artifact("q", b"x", bad))
            .await
            .unwrap_err();
        assert!(matches!(rejection(err), Rejection::Invalid(_)), "{bad:?}");
    }
    let unknown_kind = add(
        &s,
        ANN,
        1,
        NewArtifact {
            kind: Some("movie".into()),
            ..new_artifact("r", b"x", "image/png")
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(rejection(unknown_kind), Rejection::Invalid(_)));
}

#[test]
fn only_plain_images_and_text_are_served_inline() {
    for inline in ["image/png", "image/jpeg", "text/plain", "text/csv"] {
        assert!(artifacts::serving(inline, "n").inline, "{inline}");
    }
    for attachment in [
        "image/svg+xml",
        "text/html",
        "text/xml",
        "application/xml",
        "application/pdf",
        "application/json",
        "application/octet-stream",
        "application/x-unknown",
    ] {
        assert!(!artifacts::serving(attachment, "n").inline, "{attachment}");
    }
    // A type that is not on the list is never stated as itself.
    assert_eq!(
        artifacts::serving("application/x-unknown", "n").content_type,
        "application/octet-stream"
    );
    assert_eq!(
        artifacts::serving("image/png", "n").content_type,
        "image/png"
    );
    // The file name cannot break out of the header.
    assert_eq!(
        artifacts::serving("image/png", "a\"b\r\nX: y/../z.png").file_name,
        "a_b__X_ y_.._z.png"
    );
    assert_eq!(artifacts::serving("image/png", "\"\"").file_name, "__");
    assert_eq!(artifacts::serving("image/png", "   ").file_name, "artifact");
}

#[tokio::test]
async fn files_are_stored_once_under_their_hash_and_written_whole() {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("artifacts");
    let first = artifacts::put_file(&folder, b"same bytes").unwrap();
    let second = artifacts::put_file(&folder, b"same bytes").unwrap();
    assert_eq!(first, second);
    assert_eq!(first, hash_of(b"same bytes"));
    let path = artifacts::file_path(&folder, &first).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"same bytes");
    assert_eq!(path.parent().unwrap().file_name().unwrap(), &first[..2]);
    let mut stored = 0;
    for shard in std::fs::read_dir(&folder).unwrap() {
        for entry in std::fs::read_dir(shard.unwrap().path()).unwrap() {
            assert_eq!(entry.unwrap().file_name().to_string_lossy(), first);
            stored += 1;
        }
    }
    assert_eq!(stored, 1, "equal files are stored once, no temporary left");
    assert!(artifacts::file_path(&folder, "../../etc/passwd").is_err());
    assert!(artifacts::file_path(&folder, &first.to_uppercase()).is_err());
}

#[tokio::test]
async fn an_external_reference_is_kept_and_never_fetched() {
    let (_dir, s) = setup().await;
    let made = add(
        &s,
        ANN,
        1,
        NewArtifact {
            name: "build".into(),
            kind: None,
            revision: NewRevision {
                content: Content::External {
                    reference: " https://example.test/builds/42 ".into(),
                },
                media_type: "application/zip".into(),
                run_id: None,
                source_revision: Some("abc1234".into()),
            },
        },
    )
    .await
    .unwrap();
    assert_eq!(made.kind, "link");
    let r = made.latest.unwrap();
    assert_eq!(r.storage, "external");
    assert_eq!(
        r.reference.as_deref(),
        Some("https://example.test/builds/42")
    );
    assert_eq!((r.sha256, r.size), (None, 0));
    assert_eq!(r.source_revision.as_deref(), Some("abc1234"));
}

#[tokio::test]
async fn a_run_must_belong_to_the_card() {
    let (_dir, s) = setup().await;
    let mut new = new_artifact("x", b"x", "text/plain");
    new.revision.run_id = Some(77);
    let err = add(&s, ANN, 1, new).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Invalid(_)));
}

#[tokio::test]
async fn limits_default_to_25_mib_and_1_gib_and_can_be_changed_by_the_owner() {
    let (_dir, s) = setup().await;
    let db = s.path().to_path_buf();
    let limits = s.read(artifacts::limits).await.unwrap();
    assert_eq!(limits.max_file_bytes, 25 * 1024 * 1024);
    assert_eq!(limits.max_project_bytes, 1024 * 1024 * 1024);
    assert_eq!(limits.max_file_bytes, DEFAULT_MAX_FILE_BYTES);

    let refusal = s
        .read(|c| crate::artifact_retention::check_room(c, "TRK", 25 * 1024 * 1024 + 1, None))
        .await
        .unwrap();
    assert!(refusal.unwrap().contains("at most"));
    assert!(
        s.read(|c| crate::artifact_retention::check_room(c, "TRK", 25 * 1024 * 1024, None))
            .await
            .unwrap()
            .is_none()
    );

    let change = SettingsChange {
        max_file_bytes: Some(10),
        max_project_bytes: Some(15),
        dir: None,
        enabled: None,
    };
    let (d1, c1) = (db.clone(), change.clone());
    let denied = s
        .write(move |tx| artifacts::change_settings(tx, 5, &ANN, &d1, &c1))
        .await
        .unwrap_err();
    assert!(matches!(rejection(denied), Rejection::Forbidden(_)));
    let d2 = db.clone();
    let now = s
        .write(move |tx| artifacts::change_settings(tx, 5, &OWNER, &d2, &change))
        .await
        .unwrap();
    assert_eq!((now.max_file_bytes, now.max_project_bytes), (10, 15));
    assert!(now.default_dir);

    // The second file does not fit the project any more, in the transaction too.
    add(&s, ANN, 1, new_artifact("a", &[1; 8], "text/plain"))
        .await
        .unwrap();
    let err = add(&s, ANN, 2, new_artifact("b", &[2; 8], "text/plain"))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));
    let too_big = s
        .read(|c| crate::artifact_retention::check_room(c, "TRK", 11, None))
        .await
        .unwrap();
    assert!(too_big.is_some());
    assert_eq!(s.read(|c| artifacts::project_usage(c, 1)).await.unwrap(), 8);

    // 0 goes back to the default.
    let d3 = db;
    let reset = s
        .write(move |tx| {
            artifacts::change_settings(
                tx,
                6,
                &OWNER,
                &d3,
                &SettingsChange {
                    max_file_bytes: Some(0),
                    ..SettingsChange::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(reset.max_file_bytes, DEFAULT_MAX_FILE_BYTES);
}

#[tokio::test]
async fn the_folder_setting_must_be_an_absolute_path() {
    let (dir, s) = setup().await;
    let db = s.path().to_path_buf();
    let default = s.read({
        let db = db.clone();
        move |c| artifacts::folder(c, &db)
    });
    assert_eq!(default.await.unwrap(), dir.path().join("artifacts"));
    let d = db.clone();
    let err = s
        .write(move |tx| {
            artifacts::change_settings(
                tx,
                5,
                &OWNER,
                &d,
                &SettingsChange {
                    dir: Some("relative/path".into()),
                    ..SettingsChange::default()
                },
            )
        })
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Invalid(_)));
    let wanted = dir.path().join("elsewhere");
    let text = wanted.to_string_lossy().into_owned();
    let d = db.clone();
    s.write(move |tx| {
        artifacts::change_settings(
            tx,
            6,
            &OWNER,
            &d,
            &SettingsChange {
                dir: Some(text),
                ..SettingsChange::default()
            },
        )
    })
    .await
    .unwrap();
    let d = db;
    assert_eq!(
        s.read(move |c| artifacts::folder(c, &d)).await.unwrap(),
        wanted
    );
}

#[tokio::test]
async fn creating_and_adding_a_revision_emit_events_without_content() {
    let (_dir, s) = setup().await;
    let made = add(&s, ANN, 1, new_artifact("logo.png", b"one", "image/png"))
        .await
        .unwrap();
    let id = made.id;
    s.write(move |tx| {
        artifacts::add_revision(tx, 200, &OWNER, "TRK", id, revision(b"two", "image/png"))
    })
    .await
    .unwrap();
    let created = log(&s, "artifact.created").await;
    assert_eq!(created.len(), 1);
    assert_eq!(created[0].entity_kind, "issue");
    assert_eq!(created[0].payload["name"], "logo.png");
    assert_eq!(created[0].actor, Some(2));
    let added = log(&s, "artifact.revision_added").await;
    assert_eq!(added.len(), 2, "the first revision has its event too");
    assert_eq!(added[0].payload["revision"], 1);
    assert_eq!(added[1].payload["revision"], 2);
    assert_eq!(added[1].payload["sha256"], hash_of(b"two"));
    assert_eq!(added[1].actor, Some(1));
    // The integrity check replays the log, so it must know these kinds.
    let all = s
        .read(|c| events::read_events(c, 0, None, &EventFilter::default()))
        .await
        .unwrap();
    crate::replay::replay(&all).unwrap();
}

#[tokio::test]
async fn a_revision_is_found_by_artifact_and_number_inside_the_project() {
    let (_dir, s) = setup().await;
    let made = add(&s, ANN, 1, new_artifact("n.txt", b"x", "text/plain"))
        .await
        .unwrap();
    let id = made.id;
    let (name, r) = s
        .read(move |c| artifacts::get_revision(c, "TRK", id, 1))
        .await
        .unwrap();
    assert_eq!((name.as_str(), r.number), ("n.txt", 1));
    let missing = s
        .read(move |c| artifacts::get_revision(c, "TRK", id, 2))
        .await
        .unwrap_err();
    assert!(matches!(rejection(missing), Rejection::NotFound(_)));
    s.write(|tx| {
        create_project(tx, 3, "OTH", "OTH", None)?;
        Ok(())
    })
    .await
    .unwrap();
    let elsewhere = s
        .read(move |c| artifacts::get_artifact(c, "OTH", id))
        .await
        .unwrap_err();
    assert!(matches!(rejection(elsewhere), Rejection::NotFound(_)));
}
