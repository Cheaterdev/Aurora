use rusqlite::params;
use serde_json::{Value, json};

use crate::agents::{self, NewAgent};
use crate::auth::{Principal, Role, Scope};
use crate::intake::{self, SettingsPatch};
use crate::issues::{self, IssueDetail, IssuePatch, MoveTarget, NewIssue};
use crate::links::{self, LinkKind};
use crate::projects::{self, StateType};
use crate::removal::{self, Request, Step};
use crate::runs::{self, NewRun, Outcome, RunReason, RunStatus};
use crate::{Store, StoreError};

struct Board {
    store: Store,
    _dir: tempfile::TempDir,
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
async fn a_review_recommends_one_valid_option_and_the_facts_name_the_links() {
    let b = board().await;
    b.cancel(b.owner, 2).await;
    let review = |options: Value, recommended: i64| json!({"review": {"options": options, "recommended": recommended, "why": "fits"}});
    let keep = json!({"kind": "keep", "reason": "wanted"});
    let simple = json!([{"kind": "cancel_reconnect"}, keep]);
    // No run of a reviewing node: the agent may not.
    assert!(b.step(b.agent, 2, review(simple.clone(), 1)).await.is_err());
    assert!(b.step(b.owner, 2, review(simple.clone(), 3)).await.is_err());
    for invalid in [
        json!({"kind": "cancel_cascade", "with": []}),
        json!({"kind": "cancel_cascade", "with": [1]}),
        json!({"kind": "merge", "into": 2}),
        // The card is in the backlog column already.
        json!({"kind": "park"}),
    ] {
        let options = json!([keep, invalid]);
        assert!(b.step(b.owner, 2, review(options, 1)).await.is_err());
    }
    let done = b.step(b.owner, 2, review(simple, 2)).await.unwrap();
    let marked: Vec<_> = done.options.iter().map(|o| o.recommended.clone()).collect();
    assert_eq!(marked, [None, Some("fits".to_string())]);

    let id = b.card(2).await.issue.id;
    let facts = b
        .store
        .write(move |tx| {
            let project = projects::get_project(tx, "AA")?;
            removal::facts(tx, &project, id, None)
        })
        .await
        .unwrap();
    for part in [
        "cancel this card, asked by olive",
        "Blocks:\n- AA-3 \"card 3\"",
        "Blocked by:\n- AA-1 \"card 1\"",
        "Subtasks:\n- AA-5 \"card 5\"",
        "Runs in flight:\n- none",
        "Plan version: no plan is named",
    ] {
        assert!(facts.contains(part), "{part} in {facts}");
    }
}

impl Board {
    async fn comment_bodies(&self, number: i64) -> Vec<String> {
        let id = self.card(number).await.issue.id;
        self.store
            .write(move |tx| {
                let mut stmt =
                    tx.prepare("SELECT body FROM comment WHERE issue_id = ?1 ORDER BY id")?;
                let rows = stmt.query_map([id], |row| row.get(0))?;
                Ok(rows.collect::<Result<Vec<String>, _>>()?)
            })
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a_review_warns_and_comments_once_and_its_merge_can_be_chosen() {
    let b = board().await;
    let owner = b.owner;
    b.store
        .write(move |tx| {
            let new: NewIssue = serde_json::from_value(json!({"title": "card 6"}))?;
            issues::create_issue(tx, 3, &owner, "AA", new)?;
            links::add_link(tx, 3, &owner, "AA", 3, 6, LinkKind::Blocks)
        })
        .await
        .unwrap();
    let run = queue_run(&b, 2).await;
    b.cancel(b.owner, 2).await;
    let options = json!([
        {"kind": "cancel_reconnect"},
        {"kind": "cancel_cascade", "with": [3], "runs": "stop"},
        {"kind": "merge", "into": 4, "runs": "stop"},
    ]);
    let review = json!({"review": {"options": options, "recommended": 3, "why": "same work"}});
    let done = b.step(b.owner, 2, review.clone()).await.unwrap();
    assert_eq!(
        done.options[0].warnings,
        [
            "drops work AA-3 needs: AA-2 blocks it".to_string(),
            "drops work AA-4 needs: AA-2 blocks it".to_string(),
            format!("run {run} is in flight on AA-2: the choice waits for it"),
        ]
    );
    assert_eq!(
        done.options[1].warnings,
        [
            "drops work AA-4 needs: AA-2 blocks it".to_string(),
            "drops work AA-6 needs: AA-3 blocks it".to_string(),
            format!("run {run} is in flight on AA-2: the choice stops it"),
        ]
    );
    assert_eq!(
        done.options[2].warnings,
        [format!(
            "run {run} is in flight on AA-2: the choice stops it"
        )]
    );
    b.step(b.owner, 2, review).await.unwrap();
    let said = b.comment_bodies(2).await;
    assert_eq!(said.len(), 1, "{said:?}");
    for part in [
        "1. remove only this card",
        "2. remove AA-2, AA-3 together",
        "3. merge this card into AA-4 (recommended: same work)",
        "Warning: drops work AA-3 needs",
        "Not possible: merging into AA-6 would make a cycle",
    ] {
        assert!(said[0].contains(part), "{part} in {}", said[0]);
    }
    // The review's comment moves with the merge.
    b.step(b.owner, 2, json!({"choose": 3})).await.unwrap();
    assert_eq!(b.comments(2).await, 0);
    assert_eq!(b.comments(4).await, 2);
    b.healthy().await;
}

#[tokio::test]
async fn a_dependent_without_a_path_and_a_parent_are_warned_about() {
    let b = board().await;
    for (number, expected) in [
        (
            1,
            vec![
                "drops work AA-2 needs: AA-1 blocks it",
                "leaves AA-2 without a path to its goal: no card leads to it any more",
            ],
        ),
        (5, vec!["drops work AA-2 needs: AA-5 is its subtask"]),
        (4, vec![]),
    ] {
        b.cancel(b.owner, number).await;
        let options = json!([{"kind": "cancel_reconnect"}]);
        let review = json!({"review": {"options": options, "recommended": 1, "why": "fits"}});
        let done = b.step(b.owner, number, review).await.unwrap();
        assert_eq!(done.options[0].warnings, expected, "card {number}");
    }
}

#[tokio::test]
async fn a_request_that_cannot_be_assessed_goes_back_with_the_reason() {
    let b = board().await;
    queue_run(&b, 3).await;
    b.cancel(b.owner, 2).await;
    let back = |reason: &str| json!({"cannot_assess": {"reason": reason}});
    assert!(b.step(b.agent, 2, back("unclear")).await.is_err());
    assert!(b.step(b.owner, 2, back("ask @runner")).await.is_err());
    for _ in 0..2 {
        let open = b.step(b.owner, 2, back("unclear")).await.unwrap();
        assert_eq!((open.decided, open.options.len()), (None, 0));
    }
    let said = b.comment_bodies(2).await;
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("could not be assessed: unclear"));
    assert_eq!(b.events("issue.removal_unassessed").await, 1);
    let owner = b.owner.user_id;
    let told = b
        .store
        .write(move |tx| crate::notifications::list(tx, owner))
        .await
        .unwrap();
    assert!(
        told.iter().any(|n| n.issue == "AA-2"),
        "the owner hears of it"
    );
    let options = json!({"options": [{"kind": "keep", "reason": "wanted"}]});
    b.step(b.owner, 2, options).await.unwrap();
    assert!(b.step(b.owner, 2, back("later")).await.is_err());
    b.healthy().await;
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
            "wait until the removed cards have no run in flight",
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
    assert_eq!(request.options[0].changes[1], "archive AA-2");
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

/// Queues a run of a new agent on a card and returns its id.
async fn queue_run(b: &Board, number: i64) -> i64 {
    let owner = b.owner;
    b.store
        .write(move |tx| {
            let new = NewAgent {
                name: Some("runner".into()),
                command: "x".into(),
                projects: vec!["AA".into()],
                ..NewAgent::default()
            };
            let agent = agents::create_agent(tx, 4, &owner, new)?;
            let run = NewRun {
                agent_id: agent.id,
                project: "AA".into(),
                number,
                // A mention: the one run that also starts on a card with subtasks.
                reason: RunReason::Mentioned,
                trigger_event_id: None,
                message: Some("hello".into()),
                template_source: Some("inline".into()),
                template_id: None,
                edited: true,
                boot_id: "boot-1".into(),
                failed: None,
                worktree_root: None,
                base_branch: None,
                comment_id: None,
                limits: None,
            };
            runs::create_run(tx, 4, Some(owner.user_id), run)?;
            Ok(tx.query_row("SELECT MAX(id) FROM run", [], |row| row.get(0))?)
        })
        .await
        .unwrap()
}

impl Board {
    async fn sweep(&self, now: i64) -> (usize, usize) {
        self.store
            .write(move |tx| removal::sweep(tx, now))
            .await
            .unwrap()
    }

    async fn healthy(&self) {
        let report = self
            .store
            .write(|tx| Ok(crate::invariants::check(tx)))
            .await
            .unwrap();
        assert!(report.ok(), "{:?}", report.failed());
    }
}

#[tokio::test]
async fn a_stop_option_cancels_the_runs_with_the_removal() {
    let b = board().await;
    let run = queue_run(&b, 2).await;
    b.cancel(b.owner, 2).await;
    let options = json!({"options": [{"kind": "cancel_reconnect", "runs": "stop"}]});
    let request = b.step(b.owner, 2, options).await.unwrap();
    assert_eq!(
        request.options[0].changes[0],
        "stop the runs in flight on the removed cards"
    );
    let done = b.step(b.owner, 2, json!({"choose": 1})).await.unwrap();
    assert_eq!(done.stopped_runs, [run]);
    assert!(done.decided.is_some());
    assert_eq!(b.card(2).await.issue.column_id, b.canceled);
    let again = b.step(b.owner, 2, json!({"choose": 1})).await.unwrap();
    assert!(again.stopped_runs.is_empty());
    b.healthy().await;
}

#[tokio::test]
async fn a_wait_option_is_carried_out_after_the_runs_end() {
    let b = board().await;
    let run = queue_run(&b, 2).await;
    b.cancel(b.owner, 2).await;
    let options = json!({"options": [{"kind": "cancel_reconnect"}]});
    b.step(b.owner, 2, options).await.unwrap();
    for _ in 0..2 {
        let waiting = b.step(b.owner, 2, json!({"choose": 1})).await.unwrap();
        assert_eq!((waiting.chosen, waiting.decided), (Some(1), None));
    }
    assert!(b.step(b.owner, 2, json!({"restore": {}})).await.is_err());
    assert_eq!(b.sweep(10).await, (0, 0));
    assert_eq!(b.blocks().await, BEFORE);

    // The card is somewhere else by the time its run ends.
    let (owner, column_id) = (b.owner, b.backlog);
    b.store
        .write(move |tx| {
            let target: MoveTarget = serde_json::from_value(json!({"column_id": column_id}))?;
            issues::move_issue(tx, 10, &owner, "AA", 2, target)?;
            runs::finish_run(tx, 11, None, run, Outcome::new(RunStatus::Canceled))
        })
        .await
        .unwrap();
    assert_eq!(b.sweep(12).await, (1, 0));
    assert_eq!(b.sweep(13).await, (0, 0));
    assert_eq!(b.card(2).await.issue.column_id, b.canceled);
    assert_eq!(b.blocks().await, [(1, 2), (1, 3), (1, 4)]);
    assert_eq!(b.events("issue.removal_waiting").await, 1);
    assert_eq!(b.events("issue.removal_decided").await, 1);
    b.step(b.owner, 2, json!({"restore": {}})).await.unwrap();
    assert_eq!(b.card(2).await.issue.column_id, b.backlog);
    assert_eq!(b.blocks().await, BEFORE);
    b.healthy().await;
}

#[tokio::test]
async fn a_waiting_choice_ends_when_the_cards_changed() {
    let b = board().await;
    let run = queue_run(&b, 2).await;
    b.cancel(b.owner, 2).await;
    let options = json!({"options": [{"kind": "cancel_reconnect"}]});
    b.step(b.owner, 2, options).await.unwrap();
    b.step(b.owner, 2, json!({"choose": 1})).await.unwrap();
    let owner = b.owner;
    b.store
        .write(move |tx| {
            let patch: IssuePatch = serde_json::from_value(json!({"parent": null}))?;
            issues::update_issue(tx, 6, &owner, "AA", 5, patch)?;
            runs::finish_run(tx, 11, None, run, Outcome::new(RunStatus::Canceled))
        })
        .await
        .unwrap();
    assert_eq!(b.sweep(12).await, (0, 0));
    let open = b.card(2).await.removal.unwrap();
    assert_eq!((open.chosen, open.decided), (None, None));
    assert_eq!(b.blocks().await, BEFORE);
    assert_eq!(b.events("issue.removal_wait_ended").await, 1);
    b.healthy().await;
}

#[tokio::test]
async fn an_unanswered_request_reminds_and_never_executes() {
    const DAY: i64 = removal::REMIND_AFTER_MS;
    let b = board().await;
    b.cancel(b.owner, 2).await;
    let options = json!({"options": [{"kind": "cancel_reconnect", "runs": "stop"}]});
    b.step(b.owner, 2, options).await.unwrap();
    assert_eq!(b.sweep(3 + DAY).await, (0, 0));
    assert_eq!(b.sweep(4 + DAY).await, (0, 1));
    assert_eq!(b.sweep(4 + DAY).await, (0, 0));
    assert_eq!(b.sweep(4 + 400 * DAY).await, (0, 1));
    assert!(b.card(2).await.removal.is_some());
    assert_ne!(b.card(2).await.issue.column_id, b.canceled);
    assert_eq!(b.blocks().await, BEFORE);
    assert_eq!(b.events("issue.removal_reminder").await, 2);
    let owner = b.owner.user_id;
    let told = b
        .store
        .write(move |tx| crate::notifications::list(tx, owner))
        .await
        .unwrap();
    assert_eq!(told.len(), 2);
    assert_eq!(told[0].issue, "AA-2");
    b.healthy().await;
}

#[tokio::test]
async fn only_the_creator_withdraws_an_untouched_wanted_card() {
    let b = board().await;
    let owner = b.owner;
    b.store
        .write(move |tx| {
            let patch = SettingsPatch {
                enabled: Some(true),
                ..SettingsPatch::default()
            };
            intake::set_settings(tx, 3, &owner, "AA", patch)?;
            for number in 6..=8 {
                let new: NewIssue =
                    serde_json::from_value(json!({"title": format!("card {number}")}))?;
                issues::create_issue(tx, 3, &owner, "AA", new)?;
            }
            let note = serde_json::from_value(json!({"body": "history"}))?;
            crate::comments::add_comment(tx, 3, &owner, "AA", 8, note)
        })
        .await
        .unwrap();

    let withdrawn = b.cancel(b.owner, 6).await;
    assert_eq!(withdrawn.issue.column_id, b.canceled);
    assert!(withdrawn.removal.is_none());
    b.cancel(b.owner, 6).await;
    assert_eq!(b.events("issue.removal_withdrawn").await, 1);

    // Somebody else asks; the request is then part of the card's history.
    assert!(b.cancel(b.agent, 7).await.removal.is_some());
    assert!(b.cancel(b.owner, 7).await.removal.is_some());
    // A comment is history, and a link keeps a card in the plan.
    assert!(b.cancel(b.owner, 8).await.removal.is_some());
    assert!(b.cancel(b.owner, 1).await.removal.is_some());
    assert_eq!(b.events("issue.removal_withdrawn").await, 1);
    b.healthy().await;
}

#[tokio::test]
async fn the_triage_agent_offers_but_never_decides() {
    let b = board().await;
    let (owner, agent) = (b.owner, b.agent.user_id);
    b.store
        .write(move |tx| {
            let patch = SettingsPatch {
                triage_agent_id: Some(Some(agent)),
                ..SettingsPatch::default()
            };
            intake::set_settings(tx, 3, &owner, "AA", patch)
        })
        .await
        .unwrap();
    b.cancel(b.agent, 2).await;
    let options = json!({"options": [{"kind": "park"}]});
    b.step(b.agent, 2, options).await.unwrap();
    for step in [
        json!({"choose": 1}),
        json!({"decline": {"reason": "no"}}),
        json!({"restore": {}}),
    ] {
        let refused = b.step(b.agent, 2, step).await.unwrap_err();
        assert!(refused.to_string().contains("person"), "{refused}");
    }
    assert!(b.card(2).await.removal.is_some());
    assert_eq!(b.events("issue.removal_decided").await, 0);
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
