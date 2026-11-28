use rusqlite::params;
use serde_json::{Value, json};

use crate::auth::{Principal, Role, Scope};
use crate::intake::{self, SettingsPatch};
use crate::issues::{self, IssueDetail, MoveTarget, NewIssue};
use crate::projects::{self, StateType};
use crate::triage::{self, Triage};
use crate::{Store, StoreError};

struct Board {
    _dir: tempfile::TempDir,
    store: Store,
    owner: Principal,
    other: Principal,
    triage: Principal,
    todo: i64,
    wanted: i64,
    size: i64,
}

async fn board() -> Board {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (owner, other, triage, todo, wanted, size) = store
        .write(|tx| {
            let user = |name: &str, kind: &str, role: Role| -> Result<Principal, StoreError> {
                let text = if role == Role::Owner {
                    "owner"
                } else {
                    "agent"
                };
                tx.execute(
                    "INSERT INTO user (name, kind, role) VALUES (?1, ?2, ?3)",
                    params![name, kind, text],
                )?;
                Ok(Principal {
                    user_id: tx.last_insert_rowid(),
                    role,
                    scope: Scope::Write,
                })
            };
            let owner = user("olive", "human", Role::Owner)?;
            let other = user("bot", "agent", Role::Agent)?;
            let triage = user("sorter", "agent", Role::Agent)?;
            projects::create_project(tx, 1, &owner, "AA", "A", None)?;
            projects::create_issue_type(tx, 1, &owner, "AA", "Task")?;
            let size = projects::create_label(tx, 1, &owner, "AA", "size-S", "#112233")?.id;
            let patch = SettingsPatch {
                enabled: Some(true),
                triage_agent_id: Some(Some(triage.user_id)),
                ..SettingsPatch::default()
            };
            let settings = intake::set_settings(tx, 1, &owner, "AA", patch)?;
            let todo = projects::list_columns(tx, "AA")?
                .iter()
                .find(|c| c.state_type == StateType::Unstarted)
                .unwrap()
                .id;
            let wanted = settings.wanted_column_id.unwrap();
            Ok((owner, other, triage, todo, wanted, size))
        })
        .await
        .unwrap();
    Board {
        _dir: dir,
        store,
        owner,
        other,
        triage,
        todo,
        wanted,
        size,
    }
}

impl Board {
    async fn create(&self, title: &str, text: &str) -> i64 {
        let owner = self.owner;
        let new: NewIssue =
            serde_json::from_value(json!({"title": title, "description": text})).unwrap();
        self.store
            .write(move |tx| issues::create_issue(tx, 2, &owner, "AA", new))
            .await
            .unwrap()
            .issue
            .number
    }

    async fn card(&self, number: i64) -> IssueDetail {
        self.store
            .write(move |tx| issues::get_issue(tx, "AA", number))
            .await
            .unwrap()
    }

    async fn triage(
        &self,
        actor: Principal,
        number: i64,
        body: Value,
    ) -> Result<IssueDetail, StoreError> {
        let body: Triage = serde_json::from_value(body).unwrap();
        self.store
            .write(move |tx| triage::apply(tx, 3, &actor, "AA", number, body))
            .await
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .write(move |tx| Ok(tx.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }

    async fn state(&self, column: i64) -> StateType {
        self.store
            .write(move |tx| projects::list_columns(tx, "AA"))
            .await
            .unwrap()
            .iter()
            .find(|c| c.id == column)
            .unwrap()
            .state_type
    }
}

#[tokio::test]
async fn a_ready_card_keeps_its_original_and_an_unready_one_stays() {
    let b = board().await;
    let number = b.create("thing", "make it").await;

    // Without a size label and done-when the gate refuses, and nothing stays.
    let events = b.count("SELECT COUNT(*) FROM event").await;
    let body = json!({"outcome": "ready", "reason": "clear", "standalone_reason": "alone"});
    let why = b.triage(b.triage, number, body).await.unwrap_err();
    assert!(why.to_string().contains("done_when"), "{why}");
    assert_eq!(b.count("SELECT COUNT(*) FROM event").await, events);

    // Nor does the gate let the triage agent skip the checks by a plain move.
    let (agent, todo) = (b.triage, b.todo);
    let target: MoveTarget = serde_json::from_value(json!({"column_id": todo})).unwrap();
    let moved = b
        .store
        .write(move |tx| issues::move_issue(tx, 3, &agent, "AA", number, target))
        .await;
    assert!(moved.is_err());

    let body = json!({
        "outcome": "ready", "reason": "clear now", "standalone_reason": "alone",
        "description": "Goal: it\nDone when: it works", "labels": [b.size], "areas": ["docs"],
    });
    let why = b.triage(b.other, number, body.clone()).await.unwrap_err();
    assert!(why.to_string().contains("triage agent"), "{why}");
    let card = b.triage(b.triage, number, body).await.unwrap();
    assert_eq!(card.issue.column_id, b.todo);
    assert_eq!(card.original.unwrap().description, "make it");
    assert_eq!(
        b.count("SELECT COUNT(*) FROM event WHERE kind = 'issue.triaged'")
            .await,
        1
    );
    assert_eq!(
        b.count("SELECT COUNT(*) FROM comment WHERE body LIKE 'Triage: ready. clear now%'")
            .await,
        1
    );
}

#[tokio::test]
async fn questions_go_back_to_the_author() {
    let b = board().await;
    let number = b.create("vague", "hm").await;
    let body = json!({"outcome": "needs_info", "reason": "unclear", "questions": ["Which?"]});
    let card = b.triage(b.triage, number, body).await.unwrap();
    assert_eq!(card.issue.column_id, b.wanted);
    assert_eq!(card.issue.assignee_id, Some(b.owner.user_id));
    assert_eq!(
        card.readiness.unwrap().open_question.as_deref(),
        Some("Which?")
    );
    assert_eq!(
        b.count("SELECT COUNT(*) FROM comment WHERE body LIKE '%- Which?%@olive'")
            .await,
        1
    );
}

#[tokio::test]
async fn a_split_makes_linked_cards() {
    let b = board().await;
    let number = b.create("big", "two things").await;
    let body = json!({"outcome": "split", "reason": "two", "cards": [
        {"title": "one", "description": "Goal: a\nDone when: b", "labels": [b.size]},
        {"title": "two", "description": "later"},
    ]});
    let card = b.triage(b.triage, number, body).await.unwrap();
    assert_eq!(b.state(card.issue.column_id).await, StateType::Canceled);
    let made: Vec<i64> = card.links.related.iter().map(|l| l.number).collect();
    assert_eq!(made.len(), 2);
    for n in made {
        assert_eq!(b.card(n).await.issue.column_id, b.wanted);
    }
    // Each new waiting card announces itself to the triage links.
    assert_eq!(
        b.count(
            "SELECT COUNT(*) FROM event WHERE kind = 'issue.created'
             AND json_extract(payload_json, '$.intake') = 'entered'"
        )
        .await,
        3
    );
}

#[tokio::test]
async fn a_duplicate_is_linked_and_parked_and_rejected_cards_leave() {
    let b = board().await;
    let first = b.create("first", "").await;
    let again = b.create("again", "").await;
    let body = json!({"outcome": "duplicate", "reason": "same", "duplicate_of": first});
    let card = b.triage(b.triage, again, body).await.unwrap();
    assert_eq!(card.links.duplicates[0].number, first);
    assert_eq!(b.state(card.issue.column_id).await, StateType::Canceled);
    assert_eq!(b.card(first).await.links.duplicated_by[0].number, again);

    let body = json!({"outcome": "backlog", "reason": "later"});
    let card = b.triage(b.triage, first, body.clone()).await.unwrap();
    assert_ne!(card.issue.column_id, b.wanted);
    assert_eq!(b.state(card.issue.column_id).await, StateType::Backlog);
    // Only a waiting card can be triaged.
    assert!(b.triage(b.triage, first, body).await.is_err());

    let third = b.create("no", "").await;
    let body = json!({"outcome": "reject", "reason": "not wanted"});
    let card = b.triage(b.owner, third, body).await.unwrap();
    assert_eq!(b.state(card.issue.column_id).await, StateType::Canceled);
}
