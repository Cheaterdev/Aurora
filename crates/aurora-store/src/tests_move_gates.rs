//! The gates on moving a card: intake readiness and confirmation by a person.
//! Each gate answers as the move itself is refused, with the same words.

use rusqlite::params;
use serde_json::json;

use crate::auth::{Principal, Role, Scope};
use crate::completion::{self, Refusal, Settled};
use crate::confirmation;
use crate::gates::{self, Decision, Lasting, Lift, Mover, Operation, Owner, Subject};
use crate::intake::{self, SettingsPatch};
use crate::issues::{self, MoveTarget, NewIssue};
use crate::projects::{self, StateType};
use crate::{Store, StoreError};

const READY_TEXT: &str = "Goal: a thing\nDone when: it works";

struct Board {
    store: Store,
    _dir: tempfile::TempDir,
    project_id: i64,
    owner: Principal,
    agent: Principal,
    triage: Principal,
    todo: i64,
    doing: i64,
    done: i64,
    wanted: i64,
    size_label: i64,
}

fn principal(user_id: i64, role: Role) -> Principal {
    Principal {
        user_id,
        role,
        scope: Scope::Write,
    }
}

fn target(column_id: i64, skip_reason: Option<&str>) -> MoveTarget {
    let mut body = json!({ "column_id": column_id });
    if let Some(reason) = skip_reason {
        body["skip_reason"] = json!(reason);
    }
    serde_json::from_value(body).unwrap()
}

/// Project AA with the intake gate on and a triage agent.
async fn board() -> Board {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let board = store
        .write(|tx| {
            let user = |name: &str, kind: &str, role: &str| -> Result<i64, StoreError> {
                tx.execute(
                    "INSERT INTO user (name, kind, role) VALUES (?1, ?2, ?3)",
                    params![name, kind, role],
                )?;
                Ok(tx.last_insert_rowid())
            };
            let owner = principal(user("olive", "human", "owner")?, Role::Owner);
            let agent = principal(user("bot", "agent", "agent")?, Role::Agent);
            let triage = principal(user("sorter", "agent", "agent")?, Role::Agent);
            let project = projects::create_project(tx, 1, &owner, "AA", "A", None)?;
            projects::create_issue_type(tx, 1, &owner, "AA", "Task")?;
            let label = projects::create_label(tx, 1, &owner, "AA", "size-S", "#112233")?;
            let settings = intake::set_settings(
                tx,
                1,
                &owner,
                "AA",
                SettingsPatch {
                    enabled: Some(true),
                    triage_agent_id: Some(Some(triage.user_id)),
                    ..SettingsPatch::default()
                },
            )?;
            let columns = projects::list_columns(tx, "AA")?;
            let of = |state| columns.iter().find(|c| c.state_type == state).unwrap().id;
            Ok((
                project.project.id,
                owner,
                agent,
                triage,
                of(StateType::Unstarted),
                of(StateType::Started),
                of(StateType::Completed),
                settings.wanted_column_id.unwrap(),
                label.id,
            ))
        })
        .await
        .unwrap();
    let (project_id, owner, agent, triage, todo, doing, done, wanted, size_label) = board;
    Board {
        _dir: dir,
        store,
        project_id,
        owner,
        agent,
        triage,
        todo,
        doing,
        done,
        wanted,
        size_label,
    }
}

impl Board {
    /// A card made by the owner; with the gate on it lands in the wanted column.
    async fn create(&self, text: &str) -> (i64, i64) {
        let owner = self.owner;
        let new: NewIssue =
            serde_json::from_value(json!({"title": "card", "description": text})).unwrap();
        let card = self
            .store
            .write(move |tx| issues::create_issue(tx, 2, &owner, "AA", new))
            .await
            .unwrap();
        (card.issue.id, card.issue.number)
    }

    async fn column_of(&self, number: i64) -> i64 {
        self.store
            .read(move |conn| issues::get_issue(conn, "AA", number))
            .await
            .unwrap()
            .issue
            .column_id
    }

    /// What every registered gate says about `mover` moving the card now.
    async fn ask(&self, mover: &Principal, issue_id: i64, number: i64, to: i64) -> Decision {
        let from = self.column_of(number).await;
        let subject = Subject::Move {
            project_id: self.project_id,
            issue_id,
            from_column: Some(from),
            to_column: to,
            mover: Mover::of(mover),
        };
        self.store
            .read(move |conn| gates::evaluate(conn, Operation::MoveCard, subject))
            .await
            .unwrap()
    }

    async fn shift(
        &self,
        actor: &Principal,
        number: i64,
        to: i64,
        skip_reason: Option<&'static str>,
    ) -> Result<(), StoreError> {
        let actor = *actor;
        self.store
            .write(move |tx| {
                issues::move_issue(tx, 4, &actor, "AA", number, target(to, skip_reason))
            })
            .await
            .map(|_| ())
    }

    async fn turn_intake_off(&self) {
        let owner = self.owner;
        self.store
            .write(move |tx| {
                let patch = SettingsPatch {
                    enabled: Some(false),
                    ..SettingsPatch::default()
                };
                intake::set_settings(tx, 5, &owner, "AA", patch)
            })
            .await
            .unwrap();
    }

    async fn require_confirmation(&self, number: i64) {
        let owner = self.owner;
        self.store
            .write(move |tx| confirmation::set_required(tx, 6, &owner, "AA", number, true))
            .await
            .unwrap();
    }
}

fn only_block(decision: &Decision) -> &gates::Blocked {
    assert_eq!(decision.blocks.len(), 1, "{decision:?}");
    &decision.blocks[0]
}

#[tokio::test]
async fn the_readiness_gate_blocks_with_the_words_of_the_refused_move() {
    let b = board().await;
    let (agent, owner) = (b.agent, b.owner);
    let (id, number) = b.create("nothing yet").await;
    assert_eq!(b.column_of(number).await, b.wanted);

    let decision = b.ask(&agent, id, number, b.todo).await;
    let block = only_block(&decision);
    assert_eq!(block.gate, intake::READINESS_GATE);
    assert_eq!(block.block.owner, Owner::Intake);
    assert_eq!(block.block.lasting, Lasting::Permanent);
    assert_eq!(block.block.lift, Lift::Person);
    assert!(
        block
            .block
            .reason
            .ends_with("Only a person may skip the gate.")
    );
    let refused = b.shift(&agent, number, b.todo, None).await.unwrap_err();
    assert!(refused.to_string().contains(&block.block.reason));

    // A person is told how to skip, and may.
    let decision = b.ask(&owner, id, number, b.todo).await;
    let reason = &only_block(&decision).block.reason;
    assert!(reason.ends_with("A person may skip the gate by giving skip_reason."));
    let refused = b.shift(&owner, number, b.todo, None).await.unwrap_err();
    assert!(refused.to_string().contains(reason.as_str()));
    b.shift(&owner, number, b.todo, Some("urgent"))
        .await
        .unwrap();
    assert_eq!(b.column_of(number).await, b.todo);
}

#[tokio::test]
async fn the_readiness_gate_allows_a_ready_card_and_moves_it_does_not_look_at() {
    let b = board().await;
    let (agent, owner, triage) = (b.agent, b.owner, b.triage);
    let (id, number) = b.create(READY_TEXT).await;
    let size_label = b.size_label;
    b.store
        .write(move |tx| {
            let patch = serde_json::from_value(json!({ "labels": [size_label] })).unwrap();
            issues::update_issue(tx, 3, &triage, "AA", number, patch)?;
            let mark = serde_json::from_value(
                json!({ "links_reviewed": true, "standalone_reason": "alone" }),
            )
            .unwrap();
            intake::mark(tx, 3, &triage, "AA", number, mark)
        })
        .await
        .unwrap();

    // Only the triage agent takes a card out of the wanted column.
    assert!(!b.ask(&agent, id, number, b.todo).await.allowed());
    assert!(b.ask(&triage, id, number, b.todo).await.allowed());
    // A person may park a wanted card without a reason.
    assert!(b.ask(&owner, id, number, b.wanted).await.allowed());

    b.shift(&triage, number, b.todo, None).await.unwrap();
    // Within the working list the gate does not look.
    assert!(b.ask(&agent, id, number, b.doing).await.allowed());

    // With the gate off nothing is held.
    let (other, other_number) = b.create("nothing yet").await;
    assert!(!b.ask(&agent, other, other_number, b.todo).await.allowed());
    b.turn_intake_off().await;
    assert!(b.ask(&agent, other, other_number, b.todo).await.allowed());
}

#[tokio::test]
async fn the_confirmation_gate_stops_only_an_agent_completing_a_card_that_needs_a_person() {
    let b = board().await;
    b.turn_intake_off().await;
    let (agent, owner) = (b.agent, b.owner);
    let (id, number) = b.create("anything").await;
    b.shift(&owner, number, b.todo, None).await.unwrap();
    assert!(b.ask(&agent, id, number, b.done).await.allowed());

    b.require_confirmation(number).await;
    let decision = b.ask(&agent, id, number, b.done).await;
    let block = only_block(&decision);
    assert_eq!(block.gate, confirmation::CONFIRMATION_GATE);
    assert_eq!(block.block.owner, Owner::Completion);
    assert_eq!(block.block.lasting, Lasting::Permanent);
    assert_eq!(block.block.lift, Lift::Person);
    assert_eq!(
        block.block.reason,
        Refusal::Confirmation {
            note: String::new()
        }
        .message()
    );
    // Not a move into a completed column, or a person's move: no say.
    assert!(b.ask(&agent, id, number, b.doing).await.allowed());
    assert!(b.ask(&owner, id, number, b.done).await.allowed());

    // The move itself is refused as before and the card waits for a person.
    let done = b.done;
    let settled = b
        .store
        .write(move |tx| {
            completion::settle_move(
                tx,
                7,
                &agent,
                "AA",
                number,
                target(done, None),
                None,
                Some("look at the page"),
            )
        })
        .await
        .unwrap();
    assert!(matches!(
        settled,
        Settled::Refused(Refusal::Confirmation { .. })
    ));
    assert_eq!(b.column_of(number).await, b.todo);
    assert!(!b.ask(&agent, id, number, b.done).await.allowed());

    // A person confirms; the card is done and the gate has nothing to stop.
    b.store
        .write(move |tx| confirmation::confirm(tx, 8, &owner, "AA", number, None))
        .await
        .unwrap();
    b.shift(&owner, number, b.todo, None).await.unwrap();
    assert!(b.ask(&agent, id, number, b.done).await.allowed());
}

#[tokio::test]
async fn asking_all_gates_about_a_move_reports_every_block_in_order() {
    let b = board().await;
    let agent = b.agent;
    let (id, number) = b.create("nothing yet").await;
    b.require_confirmation(number).await;
    // An agent other than the triage agent takes a wanted card that needs a
    // person straight to a completed column: both gates stop it.
    let decision = b.ask(&agent, id, number, b.done).await;
    let names: Vec<&str> = decision.blocks.iter().map(|b| b.gate).collect();
    assert_eq!(
        names,
        [intake::READINESS_GATE, confirmation::CONFIRMATION_GATE]
    );
    // Other subjects are not about a move.
    let card = Subject::Issue {
        project_id: b.project_id,
        issue_id: id,
    };
    let decision = b
        .store
        .read(move |conn| gates::evaluate(conn, Operation::MoveCard, card))
        .await
        .unwrap();
    assert!(decision.allowed());
}

impl Board {
    async fn blocks(&self, number: i64) -> Vec<crate::why_blocked::ActiveBlock> {
        self.store
            .read(move |conn| crate::why_blocked::for_issue(conn, "AA", number))
            .await
            .unwrap()
            .blocks
    }

    async fn assign(&self, number: i64, user: i64) {
        let owner = self.owner;
        let patch = issues::IssuePatch {
            assignee_id: Some(Some(user)),
            ..issues::IssuePatch::default()
        };
        self.store
            .write(move |tx| issues::update_issue(tx, 9, &owner, "AA", number, patch))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn why_blocked_lists_the_assigned_agents_blocked_moves_and_nothing_for_a_person() {
    use crate::why_blocked::About;

    let b = board().await;
    b.turn_intake_off().await;
    let (agent, owner) = (b.agent, b.owner);
    let (_, number) = b.create("anything").await;

    b.assign(number, agent.user_id).await;
    assert!(
        b.blocks(number).await.is_empty(),
        "nothing needs a person yet"
    );

    b.require_confirmation(number).await;
    let list = b.blocks(number).await;
    assert_eq!(list.len(), 1, "only the completed column: {list:?}");
    let block = &list[0];
    assert_eq!(block.operation, Operation::MoveCard);
    assert_eq!(block.gate, confirmation::CONFIRMATION_GATE);
    assert_eq!(block.block.owner, Owner::Completion);
    assert_eq!(block.block.lasting, Lasting::Permanent);
    assert_eq!(block.block.lift, Lift::Person);
    assert_eq!(
        block.about,
        About::Move {
            column_id: b.done,
            column: "Done".to_string(),
            agent_id: agent.user_id,
            agent: "bot".to_string(),
        }
    );

    // A person's moves are not asked about.
    b.assign(number, owner.user_id).await;
    assert!(b.blocks(number).await.is_empty());
}

#[tokio::test]
async fn a_persons_skip_is_written_on_the_card_as_the_readiness_override() {
    let b = board().await;
    let (agent, owner) = (b.agent, b.owner);
    let (id, number) = b.create("nothing yet").await;
    // An agent cannot skip, so nothing is overridden.
    assert!(
        b.shift(&agent, number, b.todo, Some("trust me"))
            .await
            .is_err()
    );
    b.shift(&owner, number, b.todo, Some("the owner asked for it"))
        .await
        .unwrap();
    assert_eq!(b.column_of(number).await, b.todo);
    let found = b
        .store
        .read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT entity_kind, entity_id, actor_id, payload_json FROM event
                 WHERE kind = 'gate.overridden' ORDER BY id",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .unwrap();
    assert_eq!(found.len(), 1, "{found:?}");
    let (kind, card, actor, payload) = &found[0];
    assert_eq!((kind.as_str(), *card), ("issue", id));
    assert_eq!(*actor, Some(owner.user_id));
    let payload: serde_json::Value = serde_json::from_str(payload).unwrap();
    let skipped: i64 = b
        .store
        .read(|conn| {
            Ok(conn.query_row(
                "SELECT id FROM event WHERE kind = 'issue.readiness_skipped'",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(
        payload,
        json!({
            "operation": "move_card",
            "gate": "intake_readiness",
            "about": {"kind": "issue", "id": id},
            "reason": "the owner asked for it",
            "lift": {"by": "person"},
            "cause_event_id": skipped,
        })
    );
}
