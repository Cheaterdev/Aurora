//! `refuse_move` blocks: who is refused, what they are told, and who may lift
//! them.

use serde_json::{Value, json};

use crate::auth::{Principal, Role, Scope};
use crate::comments::{self, NewComment};
use crate::completion::{self, Refusal, Settled};
use crate::cycles::{self, CycleState, NewCycle};
use crate::issues::{self, MoveTarget, NewIssue};
use crate::projects::{self, Rejection, StateType};
use crate::workflow_engine::{self as engine, NodeStarter, StartNode};
use crate::workflows::{self, Draft, Edit, PauseRequest};
use crate::{Store, StoreError};

struct Board {
    store: Store,
    _dir: tempfile::TempDir,
    owner: Principal,
    member: Principal,
    agent: Principal,
    todo: i64,
    done: i64,
}

fn principal(user_id: i64, role: Role) -> Principal {
    Principal {
        user_id,
        role,
        scope: Scope::Write,
    }
}

fn to(column_id: i64) -> MoveTarget {
    MoveTarget {
        column_id,
        ..MoveTarget::default()
    }
}

/// Refuses urgent cards entering a completed column.
fn rule() -> Value {
    json!({
        "name": "guard",
        "links": [{
            "key": "urgent", "on": "issue.moving",
            "condition": { "all": [
                { "field": "to_state_type", "op": "eq", "value": "completed" },
                { "field": "priority", "op": "eq", "value": "urgent" }
            ] },
            "action": { "kind": "refuse_move", "message": "urgent work is closed in review" }
        }]
    })
}

async fn board() -> Board {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (owner, member, agent, todo, done) = store
        .write(|tx| {
            let user = |name: &str, kind: &str, role: &str| -> Result<i64, StoreError> {
                tx.execute(
                    "INSERT INTO user (name, kind, role) VALUES (?1, ?2, ?3)",
                    [name, kind, role],
                )?;
                Ok(tx.last_insert_rowid())
            };
            let owner = principal(user("olive", "human", "owner")?, Role::Owner);
            let member = principal(user("mel", "human", "member")?, Role::Member);
            let agent = principal(user("bot", "agent", "agent")?, Role::Agent);
            projects::create_project(tx, 1, &owner, "AA", "A", None)?;
            projects::create_issue_type(tx, 1, &owner, "AA", "Task")?;
            let columns = projects::list_columns(tx, "AA")?;
            let of = |state| columns.iter().find(|c| c.state_type == state).unwrap().id;
            Ok((
                owner,
                member,
                agent,
                of(StateType::Unstarted),
                of(StateType::Completed),
            ))
        })
        .await
        .unwrap();
    Board {
        store,
        _dir: dir,
        owner,
        member,
        agent,
        todo,
        done,
    }
}

impl Board {
    async fn enable(&self, definition: Value) {
        let owner = self.owner;
        self.store
            .write(move |tx| {
                let name = definition["name"].as_str().unwrap().to_string();
                workflows::create_workflow(tx, 2, &owner, "AA", Draft { definition })?;
                workflows::set_enabled(tx, 2, &owner, "AA", &name, true)
            })
            .await
            .unwrap();
    }

    async fn create(&self, column: i64, priority: &str) -> Result<i64, StoreError> {
        let owner = self.owner;
        let new: NewIssue = serde_json::from_value(
            json!({"title": "card", "column_id": column, "priority": priority}),
        )
        .unwrap();
        self.store
            .write(move |tx| issues::create_issue(tx, 3, &owner, "AA", new))
            .await
            .map(|c| c.issue.number)
    }

    async fn shift(&self, actor: Principal, number: i64, column: i64) -> Result<(), StoreError> {
        self.store
            .write(move |tx| issues::move_issue(tx, 4, &actor, "AA", number, to(column)))
            .await
            .map(|_| ())
    }

    async fn settle(&self, actor: Principal, number: i64, column: i64) -> Settled {
        self.store
            .write(move |tx| {
                completion::settle_move(tx, 4, &actor, "AA", number, to(column), None, None)
            })
            .await
            .unwrap()
    }

    async fn count(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |conn| Ok(conn.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }
}

fn message(err: StoreError) -> String {
    match err {
        StoreError::Rejected(Rejection::Conflict(why) | Rejection::Forbidden(why)) => why,
        other => panic!("not a refusal: {other}"),
    }
}

#[tokio::test]
async fn a_rule_refuses_moves_and_creation_for_people_and_agents() {
    let board = board().await;
    let urgent = board.create(board.todo, "urgent").await.unwrap();
    let other = board.create(board.todo, "low").await.unwrap();
    board.enable(rule()).await;

    let why =
        "move refused: workflow \"guard\" (block \"urgent\"): urgent work is closed in review";
    for actor in [board.owner, board.member, board.agent] {
        let err = board.shift(actor, urgent, board.done).await.unwrap_err();
        assert_eq!(message(err), why);
    }
    let err = board.create(board.done, "urgent").await.unwrap_err();
    assert_eq!(message(err), why);
    board.shift(board.owner, other, board.done).await.unwrap();

    // A person's refusal is recorded; an agent's also leaves a comment.
    for (actor, comments) in [(board.owner, 0), (board.agent, 1)] {
        let Settled::Refused(refusal @ Refusal::Workflow(_)) =
            board.settle(actor, urgent, board.done).await
        else {
            panic!("moved");
        };
        assert_eq!(refusal.message(), why);
        assert_eq!(refusal.to_json()["rule"], "workflow");
        assert_eq!(board.count("SELECT COUNT(*) FROM comment").await, comments);
    }
    assert_eq!(
        board
            .count("SELECT COUNT(*) FROM event WHERE kind = 'issue.move_refused'")
            .await,
        2
    );
}

#[tokio::test]
async fn an_unreadable_rule_refuses_and_a_pause_does_not_lift() {
    let board = board().await;
    let card = board.create(board.todo, "low").await.unwrap();
    board.enable(rule()).await;
    board
        .store
        .write(|tx| {
            tx.execute(
                "UPDATE workflow_link SET body_json = json_set(body_json, '$.condition', 7)",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let why = message(
        board
            .shift(board.owner, card, board.done)
            .await
            .unwrap_err(),
    );
    assert!(why.contains("cannot be decided"), "{why}");

    let owner = board.owner;
    board
        .store
        .write(move |tx| {
            let request = PauseRequest {
                reason: "later".into(),
                stop_runs: false,
            };
            workflows::pause(tx, 5, &owner, "AA", "guard", request)
        })
        .await
        .unwrap();
    board
        .shift(board.owner, card, board.done)
        .await
        .unwrap_err();

    board
        .store
        .write(move |tx| {
            workflows::resume(tx, 6, &owner, "AA", "guard")?;
            workflows::set_enabled(tx, 6, &owner, "AA", "guard", false)
        })
        .await
        .unwrap();
    board.shift(board.owner, card, board.done).await.unwrap();
    assert_eq!(
        board
            .count(
                "SELECT COUNT(*) FROM event WHERE kind = 'workflow.disabled'
                 AND json_extract(payload_json, '$.removed_move_rules[0]') = 'urgent'"
            )
            .await,
        1
    );
}

#[tokio::test]
async fn only_the_owner_puts_a_rule_in_force_or_lifts_it() {
    let board = board().await;
    let member = board.member;
    let owner = board.owner;
    let made = board
        .store
        .write(move |tx| {
            workflows::create_workflow(tx, 2, &member, "AA", Draft { definition: rule() })
        })
        .await;
    assert!(message(made.unwrap_err()).contains("\"urgent\" (urgent work is closed in review)"));
    board.enable(rule()).await;

    let lifted = board
        .store
        .write(move |tx| workflows::set_enabled(tx, 3, &member, "AA", "guard", false))
        .await;
    assert!(message(lifted.unwrap_err()).contains("only the owner"));
    let paused = board
        .store
        .write(move |tx| {
            let request = PauseRequest {
                reason: "no".into(),
                stop_runs: false,
            };
            workflows::pause(tx, 3, &member, "AA", "guard", request)
        })
        .await;
    assert!(message(paused.unwrap_err()).contains("only the owner"));
    let edited = board
        .store
        .write(move |tx| {
            let edit = Edit {
                version: 1,
                definition: json!({"name": "guard", "links": [{
                    "key": "note", "on": "issue.moved",
                    "condition": {"field": "title", "op": "eq", "value": "x"},
                    "action": {"kind": "comment", "text": "hi"}
                }]}),
            };
            workflows::update_workflow(tx, 3, &member, "AA", "guard", edit)
        })
        .await;
    assert!(message(edited.unwrap_err()).contains("only the owner"));
    let deleted = board
        .store
        .write(move |tx| workflows::delete_workflow(tx, 3, &member, "AA", "guard"))
        .await;
    assert!(message(deleted.unwrap_err()).contains("only the owner"));
    board
        .store
        .write(move |tx| workflows::delete_workflow(tx, 4, &owner, "AA", "guard"))
        .await
        .unwrap();
}

#[tokio::test]
async fn a_definition_that_could_not_be_decided_is_not_saved() {
    let board = board().await;
    let owner = board.owner;
    for (field, value) in [
        (
            "condition",
            json!({"field": "run_outcome", "op": "eq", "value": "success"}),
        ),
        ("on", json!("issue.moved")),
        ("settle_seconds", json!(5)),
    ] {
        let mut definition = rule();
        definition["links"][0][field] = value;
        let made = board
            .store
            .write(move |tx| workflows::create_workflow(tx, 2, &owner, "AA", Draft { definition }))
            .await;
        assert!(made.is_err(), "{field}");
    }
}

/// The rule here only moves, so the engine never asks for a run.
struct NoAgents;

impl NodeStarter for NoAgents {
    fn start_node(
        &self,
        _tx: &rusqlite::Transaction<'_>,
        _now: i64,
        _request: &StartNode<'_>,
    ) -> Result<crate::runs::Created, StoreError> {
        Err(crate::projects::conflict("no agents here"))
    }
}

#[tokio::test]
async fn a_move_a_workflow_link_makes_is_refused() {
    let board = board().await;
    let card = board.create(board.todo, "urgent").await.unwrap();
    board.enable(rule()).await;
    board
        .store
        .write(|tx| engine::register_consumer(tx, 3))
        .await
        .unwrap();
    board
        .enable(json!({"name": "mover", "links": [{
            "key": "close", "on": "comment.created", "settle_seconds": 0,
            "action": {"kind": "move", "column_id": board.done}
        }]}))
        .await;
    let owner = board.owner;
    board
        .store
        .write(move |tx| {
            let comment = NewComment {
                body: "close it".into(),
                parent: None,
            };
            comments::add_comment(tx, 4, &owner, "AA", card, comment)
        })
        .await
        .unwrap();
    for _ in 0..20 {
        let step = board
            .store
            .write(|tx| engine::step(tx, 5, &NoAgents))
            .await
            .unwrap();
        if !step.more {
            break;
        }
    }
    assert_eq!(
        board
            .count(
                "SELECT COUNT(*) FROM workflow_firing WHERE state = 'refused'
                 AND reason LIKE 'move refused: workflow \"guard\"%'"
            )
            .await,
        1
    );
    assert_eq!(
        board
            .count("SELECT COUNT(*) FROM event WHERE kind = 'issue.moved'")
            .await,
        0
    );
}

#[tokio::test]
async fn a_rule_can_refuse_by_whether_the_card_is_in_the_open_cycle() {
    let board = board().await;
    let inside = board.create(board.todo, "low").await.unwrap();
    let outside = board.create(board.todo, "low").await.unwrap();
    let owner = board.owner;
    board
        .store
        .write(move |tx| {
            let new = NewCycle {
                name: "First".into(),
                ..NewCycle::default()
            };
            let cycle = cycles::create_cycle(tx, 2, &owner, "AA", new)?;
            // What a card needs for its cycle to open.
            tx.execute(
                "UPDATE issue SET description = 'do it', assignee_id = ?1",
                [owner.user_id],
            )?;
            cycles::set_card_cycle(tx, 2, &owner, "AA", inside, Some(cycle.id))?;
            cycles::set_cycle_state(tx, 2, &owner, "AA", cycle.id, CycleState::Open)
        })
        .await
        .unwrap();
    let mut definition = rule();
    definition["links"][0]["condition"] =
        json!({ "field": "in_open_cycle", "op": "eq", "value": true });
    board.enable(definition).await;

    let err = board
        .shift(board.owner, inside, board.done)
        .await
        .unwrap_err();
    assert!(message(err).contains("urgent work is closed in review"));
    board.shift(board.owner, outside, board.done).await.unwrap();
}
