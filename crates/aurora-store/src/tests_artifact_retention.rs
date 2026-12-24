//! Retention: which revisions lose their file, which never do, shared files,
//! a stop between marking and deleting, and repeats.

use std::path::PathBuf;

use crate::Store;
use crate::artifact_retention::{self, Reason, RetentionChange};
use crate::artifacts::{self, Artifact, Content, NewArtifact, NewRevision};
use crate::auth::{Principal, Role, Scope};
use crate::projects::get_project;
use crate::tests_support::issues::{NewIssue, create_issue};
use crate::tests_support::projects::{create_issue_type, create_project};

const OWNER: Principal = Principal {
    user_id: 1,
    role: Role::Owner,
    scope: Scope::Write,
};
const ANN: Principal = Principal {
    user_id: 2,
    role: Role::Member,
    scope: Scope::Write,
};

/// TRK-1 is completed, TRK-2 is open.
struct Fixture {
    store: Store,
    dir: tempfile::TempDir,
}

impl Fixture {
    async fn new() -> Fixture {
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
                for title in ["done", "open"] {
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
                tx.execute(
                    "UPDATE issue SET column_id = (SELECT id FROM \"column\"
                         WHERE project_id = issue.project_id AND state_type = 'completed')
                     WHERE number = 1",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        Fixture { dir, store }
    }

    fn folder(&self) -> PathBuf {
        self.dir.path().join("artifacts")
    }

    fn has_file(&self, bytes: &[u8]) -> bool {
        artifacts::file_path(&self.folder(), &artifacts::hash_of(bytes))
            .unwrap()
            .is_file()
    }

    fn revision(&self, bytes: &[u8]) -> NewRevision {
        artifacts::put_file(&self.folder(), bytes).unwrap();
        NewRevision {
            content: Content::File {
                sha256: artifacts::hash_of(bytes),
                size: bytes.len() as i64,
            },
            media_type: "text/plain".into(),
            run_id: None,
            source_revision: None,
        }
    }

    /// A new artifact with one revision per entry of `contents`.
    async fn artifact(&self, issue: i64, name: &str, contents: &[&[u8]]) -> i64 {
        let new = NewArtifact {
            name: name.into(),
            kind: None,
            revision: self.revision(contents[0]),
        };
        let id = self
            .store
            .write(move |tx| artifacts::add_artifact(tx, 10, &OWNER, "TRK", issue, new))
            .await
            .unwrap()
            .id;
        for bytes in &contents[1..] {
            self.add(id, bytes).await.unwrap();
        }
        id
    }

    async fn add(&self, id: i64, bytes: &[u8]) -> Result<Artifact, crate::StoreError> {
        let new = self.revision(bytes);
        self.store
            .write(move |tx| artifacts::add_revision(tx, 20, &OWNER, "TRK", id, new))
            .await
    }

    async fn limit(&self, bytes: i64, revisions: i64) {
        let change = RetentionChange {
            max_total_bytes: Some(bytes),
            max_revisions: Some(revisions),
        };
        self.store
            .write(move |tx| artifact_retention::change(tx, 30, &OWNER, "TRK", &change))
            .await
            .unwrap();
    }

    async fn free(&self) -> Vec<(i64, i64)> {
        self.store
            .write(|tx| artifact_retention::free_now(tx, 40, &OWNER, "TRK"))
            .await
            .unwrap()
            .into_iter()
            .map(|d| (d.artifact_id, d.revision))
            .collect()
    }

    /// The numbers of the revisions that still have their file.
    async fn with_file(&self, id: i64) -> Vec<i64> {
        self.store
            .read(move |c| artifacts::get_artifact(c, "TRK", id))
            .await
            .unwrap()
            .revisions
            .iter()
            .filter(|r| r.has_file())
            .map(|r| r.number)
            .collect()
    }

    async fn approve(&self, id: i64, number: i64) {
        self.store
            .write(move |tx| {
                tx.execute(
                    "UPDATE artifact_revision SET review_state = 'approved'
                     WHERE artifact_id = ?1 AND number = ?2",
                    [id, number],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn completed_cards_go_first_and_protected_revisions_never() {
    let f = Fixture::new().await;
    // The open card's revisions are the older ones.
    let open = f.artifact(2, "open", &[b"o111", b"o222"]).await;
    let done = f.artifact(1, "done", &[b"d111", b"d222", b"d333"]).await;
    f.approve(done, 1).await;

    f.limit(16, 0).await;
    let status = f
        .store
        .read(|c| artifact_retention::status(c, "TRK"))
        .await
        .unwrap();
    assert_eq!((status.used_bytes, status.would_free_bytes), (20, 4));
    assert_eq!(status.would_remove[0].reason, Reason::OverSize);
    assert_eq!(
        f.with_file(done).await,
        [1, 2, 3],
        "a dry run removes nothing"
    );

    assert_eq!(f.free().await, [(done, 2)]);
    assert_eq!(f.with_file(open).await, [1, 2]);

    // Nothing left but protected ones and the open card's old revision.
    f.limit(1, 0).await;
    assert_eq!(f.free().await, [(open, 1)]);
    assert_eq!(f.with_file(done).await, [1, 3], "approved and latest stay");
    assert_eq!(f.with_file(open).await, [2]);
    assert_eq!(f.free().await, [], "repeat safe");

    let kept = f
        .store
        .read(move |c| artifacts::get_revision(c, "TRK", done, 2))
        .await
        .unwrap()
        .1;
    assert_eq!(kept.sha256, Some(artifacts::hash_of(b"d222")));
    assert_eq!((kept.size, kept.file_removed), (4, Some(40)));
}

#[tokio::test]
async fn the_revision_count_keeps_the_newest() {
    let f = Fixture::new().await;
    let a = f.artifact(2, "a", &[b"a1", b"a2", b"a3", b"a4"]).await;
    f.approve(a, 1).await;
    f.limit(0, 2).await;
    assert_eq!(f.free().await, [(a, 2), (a, 3)]);
    assert_eq!(f.with_file(a).await, [1, 4]);
}

#[tokio::test]
async fn an_upload_makes_room_and_is_refused_when_it_cannot() {
    let f = Fixture::new().await;
    let a = f.artifact(1, "a", &[b"a111"]).await;
    f.limit(8, 0).await;
    f.add(a, b"a222").await.unwrap();
    f.add(a, b"a333").await.unwrap();
    assert_eq!(f.with_file(a).await, [2, 3]);

    f.approve(a, 3).await;
    assert!(f.add(a, b"a-far-too-long").await.is_err());
    assert_eq!(f.with_file(a).await, [2, 3], "a refusal removes nothing");
}

#[tokio::test]
async fn a_shared_file_stays_until_nothing_names_it() {
    let f = Fixture::new().await;
    let a = f.artifact(1, "a", &[b"same", b"new-a"]).await;
    let b = f.artifact(2, "b", &[b"same"]).await;
    f.limit(0, 1).await;
    assert_eq!(f.free().await, [(a, 1)]);
    assert_eq!(f.store.sweep_artifact_files().await.unwrap(), 0);
    assert!(f.has_file(b"same"));

    f.add(b, b"new-b").await.unwrap();
    assert_eq!(f.free().await, [], "the upload already removed it");
    assert_eq!(f.store.sweep_artifact_files().await.unwrap(), 1);
    assert!(!f.has_file(b"same"));
    assert!(f.has_file(b"new-a") && f.has_file(b"new-b"));
}

#[tokio::test]
async fn a_stop_after_marking_is_finished_by_the_next_sweep() {
    let f = Fixture::new().await;
    let a = f.artifact(1, "a", &[b"old", b"new"]).await;
    f.limit(0, 1).await;
    assert_eq!(f.free().await, [(a, 1)]);
    let Fixture { dir, store } = f;
    drop(store);

    let store = Store::open(dir.path().join("test.db")).unwrap();
    let f = Fixture { dir, store };
    assert!(f.has_file(b"old"), "marked, not yet deleted");
    assert_eq!(f.store.sweep_artifact_files().await.unwrap(), 1);
    assert_eq!(f.store.sweep_artifact_files().await.unwrap(), 0);
    assert!(!f.has_file(b"old") && f.has_file(b"new"));
}

#[tokio::test]
async fn only_an_owner_changes_limits_or_frees_space() {
    let f = Fixture::new().await;
    let refused = f
        .store
        .write(|tx| artifact_retention::change(tx, 1, &ANN, "TRK", &RetentionChange::default()))
        .await;
    assert!(refused.is_err());
    let refused = f
        .store
        .write(|tx| artifact_retention::free_now(tx, 1, &ANN, "TRK"))
        .await;
    assert!(refused.is_err());
    let id = f
        .store
        .read(|c| Ok(get_project(c, "TRK")?.id))
        .await
        .unwrap();
    let own = f
        .store
        .read(move |c| artifact_retention::project_retention(c, id))
        .await
        .unwrap();
    assert_eq!(own, Default::default());
}
