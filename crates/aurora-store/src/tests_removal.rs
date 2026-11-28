use rusqlite::params;
use serde_json::{Value, json};

use crate::auth::{Principal, Role, Scope};
use crate::intake::{self, SettingsPatch};
use crate::issues::{self, IssueDetail, IssuePatch, MoveTarget, NewIssue};
use crate::links::{self, LinkKind};
use crate::projects::{self, StateType};
use crate::removal::{self, Request, Step};
use crate::{Store, StoreError};

struct Board {
    _dir: tempfile::TempDir,
    store: Store,
    owner: Principal,
    agent: Principal,
    canceled: i64,
    backlog: i64,
}

/// Cards 1 blocks 2, 2 blocks 3 and 4; card 5 is a subtask of card 2.
async fn board() -> Board {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (owner, agent, canceled, backlog) = store
        .write(|tx| {
            let user = |name: &str, kind: &str, role: Role| -> Result<Principal, StoreError> {
                tx.execute(
                    "INSERT INTO user (name, kind, role) VALUES (?1, ?2, ?3)",
                    params![name, kind, if kind == "agent" { "agent" } else { "owner" }],
                )?;
                Ok(Principal {
                    user_id: tx.last_insert_rowid(),
                    role,
                    scope: Scope::Write,
                })
            };
            let owner = user("olive", "human", Role::Owner)?;
            let agent = user("bot", "agent", Role::Agent)?;
            projects::create_project(tx, 1, &owner, "AA", "A", None)?;
            projects::create_issue_type(tx, 1, &owner, "AA", "Task")?;
            for number in 1..=5 {
                let parent = (number == 5).then_some(2);
                let new: NewIssue = serde_json::from_value(
                    json!({"title": format!("card {number}"), "parent": parent}),
                )?;
                issues::create_issue(tx, 2, &owner, "AA", new)?;
            }
            for (from, to) in [(1, 2), (2, 3), (2, 4)] {
                links::add_link(tx, 3, &owner, "AA", from, to, LinkKind::Blocks)?;
            }
            let patch = SettingsPatch {
                review_removals: Some(true),
                ..SettingsPatch::default()
            };
            intake::set_settings(tx, 3, &owner, "AA", patch)?;
            let columns = projects::list_columns(tx, "AA")?;
            let of = |state| columns.iter().find(|c| c.state_type == state).unwrap().id;
            Ok((
                owner,
                agent,
                of(StateType::Canceled),
                of(StateType::Backlog),
            ))
        })
        .await
        .unwrap();
    Board {
        _dir: dir,
        store,
        owner,
        agent,
        canceled,
        backlog,
    }
}

impl Board {
    async fn card(&self, number: i64) -> IssueDetail {
        self.store
            .write(move |tx| issues::get_issue(tx, "AA", number))
            .await
            .unwrap()
    }

    async fn cancel(&self, actor: Principal, number: i64) -> IssueDetail {
        let column_id = self.canceled;
        self.store
            .write(move |tx| {
                let target: MoveTarget = serde_json::from_value(json!({"column_id": column_id}))?;
                issues::move_issue(tx, 4, &actor, "AA", number, target)
            })
            .await
            .unwrap()
    }

    async fn step(
        &self,
        actor: Principal,
        number: i64,
        step: Value,
    ) -> Result<Request, StoreError> {
        let step: Step = serde_json::from_value(step).unwrap();
        self.store
            .write(move |tx| removal::apply(tx, 5, &actor, "AA", number, step))
            .await
    }

    async fn comments(&self, number: i64) -> i64 {
        let id = self.card(number).await.issue.id;
        self.store
            .write(move |tx| {
                Ok(tx.query_row(
                    "SELECT COUNT(*) FROM comment WHERE issue_id = ?1",
                    [id],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap()
    }

    /// The `blocks` links as (blocker, blocked).
    async fn blocks(&self) -> Vec<(i64, i64)> {
        let mut found = Vec::new();
        for number in 1..=5 {
            let card = self.card(number).await;
            found.extend(card.links.blocks.iter().map(|l| (number, l.number)));
        }
        found.sort_unstable();
        found
    }

    async fn events(&self, kind: &'static str) -> i64 {
        self.store
            .write(move |tx| {
                Ok(tx.query_row(
                    "SELECT COUNT(*) FROM event WHERE kind = ?1",
                    [kind],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap()
    }
}

const BEFORE: [(i64, i64); 3] = [(1, 2), (2, 3), (2, 4)];

#[tokio::test]
async fn canceling_and_archiving_only_record_one_request() {
    let b = board().await;
    let before = b.card(2).await;
    let held = b.cancel(b.agent, 2).await;
    assert_eq!(held.issue, before.issue);
    let request = held.removal.unwrap();
    assert_eq!(request.requested_by, b.agent.user_id);

    let owner = b.owner;
    let archived = b
        .store
        .write(move |tx| issues::archive_issue(tx, 5, &owner, "AA", 2))
        .await
        .unwrap();
    assert!(!archived.issue.archived);
    assert_eq!(archived.removal.unwrap().id, request.id);

    let reason = json!({"request": {"reason": "not needed"}});
    for _ in 0..2 {
        let explained = b.step(b.agent, 2, reason.clone()).await.unwrap();
        assert_eq!(explained.reason, "not needed");
    }
    assert_eq!(b.events("issue.removal_requested").await, 1);
    assert_eq!(b.events("issue.removal_explained").await, 1);
    assert_eq!(b.events("issue.moved").await, 0);
    assert_eq!(b.blocks().await, BEFORE);
}

#[tokio::test]
async fn cancel_with_reconnect_changes_what_it_showed_once() {
    let b = board().await;
    b.cancel(b.owner, 2).await;
    let options = json!({"options": [{"kind": "cancel_reconnect"}]});
    assert!(b.step(b.agent, 2, options.clone()).await.is_err());
    let request = b.step(b.owner, 2, options).await.unwrap();
    assert_eq!(
        request.options[0].changes,
        [
            "cancel AA-2",
            "AA-2 no longer blocks AA-3",
            "AA-2 no longer blocks AA-4",
            "AA-1 now blocks AA-3",
            "AA-1 now blocks AA-4",
            "AA-5 stops being a subtask",
        ]
    );
    assert_eq!(b.blocks().await, BEFORE);

    assert!(b.step(b.agent, 2, json!({"choose": 1})).await.is_err());
    assert!(b.step(b.owner, 2, json!({"choose": 9})).await.is_err());
    for _ in 0..2 {
        let done = b.step(b.owner, 2, json!({"choose": 1})).await.unwrap();
        assert_eq!(done.chosen, Some(1));
    }
    assert_eq!(b.card(2).await.issue.column_id, b.canceled);
    assert!(b.card(2).await.removal.is_none());
    assert_eq!(b.card(5).await.issue.parent, None);
    assert_eq!(b.blocks().await, [(1, 2), (1, 3), (1, 4)]);
    assert_eq!(b.events("issue.removal_decided").await, 1);
}

#[tokio::test]
async fn a_restore_brings_the_links_and_subtasks_back() {
    let b = board().await;
    let column = b.card(2).await.issue.column_id;
    b.cancel(b.owner, 2).await;
    let restore = json!({"restore": {}});
    assert!(b.step(b.owner, 2, restore.clone()).await.is_err());
    let options = json!({"options": [{"kind": "cancel_cascade", "with": [3]}]});
    b.step(b.owner, 2, options).await.unwrap();
    b.step(b.owner, 2, json!({"choose": 1})).await.unwrap();
    assert!(b.step(b.agent, 2, restore.clone()).await.is_err());
    for _ in 0..2 {
        let done = b.step(b.owner, 2, restore.clone()).await.unwrap();
        assert!(done.restored.is_some());
    }
    assert_eq!(b.card(2).await.issue.column_id, column);
    assert_eq!(b.card(3).await.issue.column_id, column);
    assert_eq!(b.card(5).await.issue.parent, Some(2));
    assert_eq!(b.blocks().await, BEFORE);
    assert_eq!(b.events("issue.removal_restored").await, 1);
    let report = b
        .store
        .write(|tx| Ok(crate::invariants::check(tx)))
        .await
        .unwrap();
    assert!(report.ok(), "{:?}", report.failed());
}

#[tokio::test]
async fn an_archive_is_carried_out_and_restored() {
    let b = board().await;
    let owner = b.owner;
    b.store
        .write(move |tx| issues::archive_issue(tx, 4, &owner, "AA", 2))
        .await
        .unwrap();
    let options = json!({"options": [{"kind": "cancel_reconnect"}]});
    let request = b.step(b.owner, 2, options).await.unwrap();
    assert_eq!(request.options[0].changes[0], "archive AA-2");
    b.step(b.owner, 2, json!({"choose": 1})).await.unwrap();
    assert!(b.card(2).await.issue.archived);
    assert_eq!(b.blocks().await, [(1, 2), (1, 3), (1, 4)]);
    b.step(b.owner, 2, json!({"restore": {}})).await.unwrap();
    assert!(!b.card(2).await.issue.archived);
    assert_eq!(b.blocks().await, BEFORE);
}

#[tokio::test]
async fn a_merge_hands_over_comments_links_and_subtasks_and_goes_back() {
    let b = board().await;
    let owner = b.owner;
    b.store
        .write(move |tx| {
            let new = serde_json::from_value(json!({"body": "a thought"}))?;
            crate::comments::add_comment(tx, 4, &owner, "AA", 2, new)
        })
        .await
        .unwrap();
    b.cancel(b.owner, 2).await;
    let request = b
        .step(
            b.owner,
            2,
            json!({"options": [{"kind": "merge", "into": 4}]}),
        )
        .await
        .unwrap();
    assert_eq!(request.options[0].plan.comments.len(), 1);
    b.step(b.owner, 2, json!({"choose": 1})).await.unwrap();
    assert_eq!(b.card(2).await.issue.column_id, b.canceled);
    assert_eq!(b.card(5).await.issue.parent, Some(4));
    assert_eq!(b.blocks().await, [(1, 4), (4, 3)]);
    assert_eq!(b.card(2).await.links.duplicates[0].number, 4);
    assert_eq!(b.comments(2).await, 0);
    assert_eq!(b.comments(4).await, 2);

    b.step(b.owner, 2, json!({"restore": {}})).await.unwrap();
    assert_eq!(b.blocks().await, BEFORE);
    assert_eq!(b.card(5).await.issue.parent, Some(2));
    assert!(b.card(2).await.links.duplicates.is_empty());
    assert_eq!(b.comments(2).await, 1);
    let report = b
        .store
        .write(|tx| Ok(crate::invariants::check(tx)))
        .await
        .unwrap();
    assert!(report.ok(), "{:?}", report.failed());
}

#[tokio::test]
async fn a_merge_that_would_close_a_cycle_is_never_offered() {
    let b = board().await;
    b.cancel(b.owner, 2).await;
    // A card cannot be merged into itself.
    let options = json!({"options": [{"kind": "merge", "into": 2}]});
    assert!(b.step(b.owner, 2, options).await.is_err());
    let owner = b.owner;
    b.store
        .write(move |tx| links::add_link(tx, 4, &owner, "AA", 4, 5, LinkKind::Blocks))
        .await
        .unwrap();
    // 2 blocks 4 blocks 5: merging 2 into 5 would make 5 block 4.
    let options = json!({"options": [{"kind": "merge", "into": 5}]});
    let refused = b.step(b.owner, 2, options).await.unwrap_err();
    assert!(refused.to_string().contains("cycle"), "{refused}");
}

#[tokio::test]
async fn a_cascade_removes_the_listed_dependents_only() {
    let b = board().await;
    b.cancel(b.owner, 2).await;
    let stray = json!({"options": [{"kind": "cancel_cascade", "with": [1]}]});
    assert!(b.step(b.owner, 2, stray).await.is_err());
    let options = json!({"options": [{"kind": "cancel_cascade", "with": [3]}]});
    let request = b.step(b.owner, 2, options).await.unwrap();
    assert_eq!(request.options[0].plan.remove, [2, 3]);
    b.step(b.owner, 2, json!({"choose": 1})).await.unwrap();
    assert_eq!(b.card(3).await.issue.column_id, b.canceled);
    assert_ne!(b.card(4).await.issue.column_id, b.canceled);
    assert_eq!(b.blocks().await, [(1, 2), (1, 4), (2, 3)]);
}

#[tokio::test]
async fn park_keep_and_decline_leave_the_links() {
    let b = board().await;
    for (number, option) in [
        (2, json!({"kind": "park"})),
        (3, json!({"kind": "keep", "reason": "needed"})),
    ] {
        b.cancel(b.owner, number).await;
        b.step(b.owner, number, json!({"options": [option]}))
            .await
            .unwrap();
        b.step(b.owner, number, json!({"choose": 1})).await.unwrap();
    }
    assert_eq!(b.card(2).await.issue.column_id, b.backlog);
    assert_eq!(b.card(3).await.removal, None);

    b.cancel(b.owner, 4).await;
    let declined = b
        .step(b.owner, 4, json!({"decline": {"reason": "no"}}))
        .await
        .unwrap();
    assert_eq!(
        (declined.chosen, declined.decision.as_deref()),
        (None, Some("no"))
    );
    assert_ne!(b.card(4).await.issue.column_id, b.canceled);
    assert_eq!(b.blocks().await, BEFORE);
}

#[tokio::test]
async fn a_choice_is_refused_when_the_cards_changed() {
    let b = board().await;
    b.cancel(b.owner, 2).await;
    let options = json!({"options": [{"kind": "cancel_reconnect"}]});
    b.step(b.owner, 2, options).await.unwrap();
    let owner = b.owner;
    b.store
        .write(move |tx| {
            let patch: IssuePatch = serde_json::from_value(json!({"parent": null}))?;
            issues::update_issue(tx, 6, &owner, "AA", 5, patch)
        })
        .await
        .unwrap();
    let refused = b.step(b.owner, 2, json!({"choose": 1})).await.unwrap_err();
    assert!(refused.to_string().contains("changed"), "{refused}");
    assert_eq!(b.blocks().await, BEFORE);
    assert!(b.card(2).await.removal.is_some());
}
