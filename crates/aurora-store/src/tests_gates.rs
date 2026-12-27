//! Execution gates: evaluation over the registered gates and the decision
//! event, including that recording is safe to repeat.

use rusqlite::Connection;
use serde_json::json;

use crate::events::{EventFilter, read_events};
use crate::gates::{
    self, Block, DECIDED_EVENT, Decision, Gate, Lasting, Lift, Operation, Owner, Subject, Verdict,
};
use crate::replay;
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::projects;
use crate::{Store, StoreError};

/// A gate with a fixed answer, guarding the operations it lists.
struct Fixed {
    name: &'static str,
    guards: &'static [Operation],
    reason: Option<&'static str>,
}

impl Gate for Fixed {
    fn name(&self) -> &'static str {
        self.name
    }

    fn guards(&self, operation: Operation) -> bool {
        self.guards.contains(&operation)
    }

    fn check(&self, _: &Connection, _: Operation, _: &Subject) -> Result<Verdict, StoreError> {
        Ok(match self.reason {
            None => Verdict::Allow,
            Some(reason) => Verdict::Block(Block {
                reason: reason.to_string(),
                owner: Owner::Workflow,
                lasting: Lasting::Temporary,
                lift: Lift::Person,
            }),
        })
    }
}

const BOTH: &[Operation] = &[Operation::StartRun, Operation::FollowLink];
const OPEN: Fixed = Fixed {
    name: "open",
    guards: BOTH,
    reason: None,
};
const PAUSED: Fixed = Fixed {
    name: "paused",
    guards: BOTH,
    reason: Some("the workflow is paused"),
};
const BUDGET: Fixed = Fixed {
    name: "budget",
    guards: &[Operation::FollowLink],
    reason: Some("budget max_runs_per_day reached (20)"),
};
const BUSY: Fixed = Fixed {
    name: "busy",
    guards: &[Operation::StartRun],
    reason: Some("the machine runs as many runs as it may"),
};

/// A store with project GAT and its card 1, and that card as a subject.
async fn world() -> (tempfile::TempDir, Store, Subject) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let subject = store
        .write(|tx| {
            projects::create_project(tx, 1, "GAT", "Gates", None)?;
            projects::create_issue_type(tx, 1, "GAT", "Task")?;
            let issue = issues::create_issue(
                tx,
                2,
                "GAT",
                NewIssue {
                    title: "card".into(),
                    ..NewIssue::default()
                },
            )?;
            Ok(Subject::Issue {
                project_id: issue.issue.project_id,
                issue_id: issue.issue.id,
            })
        })
        .await
        .unwrap();
    (dir, store, subject)
}

async fn decisions(store: &Store) -> Vec<crate::events::Event> {
    store
        .read(|conn| read_events(conn, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == DECIDED_EVENT)
        .collect()
}

/// Evaluates `gates` and records the decision in one write.
async fn decide(
    store: &Store,
    gates: &'static [&'static dyn Gate],
    operation: Operation,
    subject: Subject,
    cause: Option<i64>,
) -> (Decision, bool) {
    store
        .write(move |tx| {
            let decision = gates::evaluate_with(gates, tx, operation, subject)?;
            let written = gates::record(tx, 10, None, &decision, cause)?;
            Ok((decision, written))
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn the_registry_holds_the_moved_rules_and_a_card_without_areas_is_allowed() {
    let (_dir, store, subject) = world().await;
    let names: Vec<&str> = gates::REGISTRY.iter().map(|g| g.name()).collect();
    assert_eq!(
        names,
        [
            "areas",
            "blockers",
            "cycle",
            "coordinator",
            "workflow_pause",
            "workflow_limits",
            "creation_caps",
            "intake_readiness",
            "confirmation",
            "workflow_move_rule",
            "integration_setting",
            "review_approval",
            "validation_required",
            "path_limit",
            "idea_state"
        ]
    );
    for operation in [Operation::StartRun, Operation::FollowLink] {
        let decision = store
            .read(move |conn| gates::evaluate(conn, operation, subject))
            .await
            .unwrap();
        assert!(decision.allowed());
        assert_eq!(decision.reason(), None);
    }
}

#[tokio::test]
async fn every_gate_that_guards_the_operation_is_asked_and_all_blocks_are_kept() {
    let (_dir, store, subject) = world().await;
    let gates: &[&dyn Gate] = &[&OPEN, &PAUSED, &BUSY, &BUDGET];
    let decision = store
        .read(move |conn| gates::evaluate_with(gates, conn, Operation::FollowLink, subject))
        .await
        .unwrap();
    assert!(!decision.allowed());
    let names: Vec<_> = decision.blocks.iter().map(|b| b.gate).collect();
    assert_eq!(names, ["paused", "budget"], "busy guards only run starts");
    assert_eq!(decision.blocks[1].block.reason, BUDGET.reason.unwrap());
    assert_eq!(decision.blocks[1].block.owner, Owner::Workflow);

    let decision = store
        .read(move |conn| gates::evaluate_with(&[&OPEN], conn, Operation::StartRun, subject))
        .await
        .unwrap();
    assert!(decision.allowed());
}

#[tokio::test]
async fn a_block_is_written_once_however_often_it_is_decided_again() {
    let (_dir, store, subject) = world().await;
    let start = Operation::StartRun;

    // An allow with no earlier block says nothing new.
    let (_, written) = decide(&store, &[&OPEN], start, subject, None).await;
    assert!(!written);
    assert!(decisions(&store).await.is_empty());

    let (_, written) = decide(&store, &[&BUSY], start, subject, Some(7)).await;
    assert!(written);
    // The same event delivered again, and a re-evaluation later: no new event.
    for cause in [Some(7), Some(7), Some(9), None] {
        let (_, written) = decide(&store, &[&BUSY], start, subject, cause).await;
        assert!(!written);
    }
    let found = decisions(&store).await;
    assert_eq!(found.len(), 1);
    let event = &found[0];
    assert_eq!(event.entity_kind, "issue");
    assert_eq!(event.project.as_deref(), Some("GAT"));
    assert_eq!(
        event.payload,
        json!({
            "operation": "start_run",
            "outcome": "blocked",
            "blocks": [{
                "gate": "busy",
                "reason": "the machine runs as many runs as it may",
                "owner": "workflow",
                "lasting": "temporary",
                "lift": { "by": "person" },
            }],
            "cause_event_id": 7,
        })
    );

    // Another reason is a new decision; lifting it is one more, once.
    assert!(decide(&store, &[&PAUSED], start, subject, None).await.1);
    assert!(decide(&store, &[&OPEN], start, subject, None).await.1);
    assert!(!decide(&store, &[&OPEN], start, subject, None).await.1);
    let outcomes: Vec<_> = decisions(&store)
        .await
        .iter()
        .map(|e| {
            e.payload["outcome"]
                .as_str()
                .unwrap_or_default()
                .to_string()
        })
        .collect();
    assert_eq!(outcomes, ["blocked", "blocked", "allowed"]);
}

#[tokio::test]
async fn each_operation_on_a_subject_keeps_its_own_last_decision() {
    let (_dir, store, subject) = world().await;
    assert!(
        decide(&store, &[&PAUSED], Operation::StartRun, subject, None)
            .await
            .1
    );
    assert!(
        decide(&store, &[&PAUSED], Operation::FollowLink, subject, None)
            .await
            .1
    );
    assert!(
        !decide(&store, &[&PAUSED], Operation::FollowLink, subject, None)
            .await
            .1
    );
    let other = Subject::Run {
        project_id: subject.project_id(),
        run_id: 1,
    };
    assert!(
        decide(&store, &[&PAUSED], Operation::StartRun, other, None)
            .await
            .1
    );
    assert_eq!(decisions(&store).await.len(), 3);
}

#[tokio::test]
async fn a_decision_rolls_back_with_the_change_it_belongs_to() {
    let (_dir, store, subject) = world().await;
    let failed = store
        .write(move |tx| {
            let decision = gates::evaluate_with(&[&PAUSED], tx, Operation::FollowLink, subject)?;
            assert!(gates::record(tx, 10, None, &decision, None)?);
            Err::<(), _>(crate::projects::conflict("the change failed"))
        })
        .await;
    assert!(failed.is_err());
    assert!(decisions(&store).await.is_empty());
    // Nothing was recorded, so the block is still new.
    assert!(
        decide(&store, &[&PAUSED], Operation::FollowLink, subject, None)
            .await
            .1
    );
}

#[tokio::test]
async fn the_replay_accepts_decision_events() {
    let (_dir, store, subject) = world().await;
    decide(&store, &[&PAUSED], Operation::StartRun, subject, None).await;
    decide(&store, &[&OPEN], Operation::StartRun, subject, None).await;
    let log = store
        .read(|conn| read_events(conn, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap();
    let replayed = replay::replay(&log).unwrap();
    let from_tables = store.read(replay::table_snapshot).await.unwrap();
    assert_eq!(replay::diff(&replayed, &from_tables), Vec::<String>::new());
}

#[tokio::test]
async fn who_may_lift_follows_the_block_and_an_agent_needs_the_named_right() {
    use crate::agents::{NewAgent, create_agent};
    use crate::auth::{Principal, Role, Scope};

    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let person = |role| Principal {
        user_id: 1,
        role,
        scope: Scope::Write,
    };
    let agent = |user_id| Principal {
        user_id,
        role: Role::Agent,
        scope: Scope::Write,
    };
    store
        .write(move |tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                     (1, 'owner', 'human', 'owner'),
                     (3, 'keeper', 'agent', 'agent'),
                     (4, 'plain', 'agent', 'agent');",
            )?;
            projects::create_project(tx, 1, "GAT", "Gates", None)?;
            for (user_id, right) in [(3, true), (4, false)] {
                create_agent(
                    tx,
                    2,
                    &person(Role::Owner),
                    NewAgent {
                        user_id: Some(user_id),
                        command: "agent".into(),
                        projects: vec!["GAT".into()],
                        manage_workflows: Some(right),
                        ..Default::default()
                    },
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();

    let right = Lift::PersonOrAgentWith("manage_workflows".into());
    let unknown = Lift::PersonOrAgentWith("manage_everything".into());
    let cases = [
        (person(Role::Owner), Lift::Nobody, false),
        (person(Role::Member), Lift::Nobody, false),
        (person(Role::Owner), Lift::Person, true),
        (person(Role::Member), Lift::Person, true),
        (agent(3), Lift::Person, false),
        (person(Role::Member), right.clone(), true),
        (agent(3), right.clone(), true),
        (agent(4), right.clone(), false),
        (agent(3), unknown.clone(), false),
        (person(Role::Member), unknown, true),
    ];
    for (actor, lift, want) in cases {
        let may = store
            .read({
                let lift = lift.clone();
                move |c| gates::may_lift(c, &actor, &lift)
            })
            .await
            .unwrap();
        assert_eq!(may, want, "{actor:?} lifting {lift:?}");
    }
}

#[tokio::test]
async fn an_override_by_someone_who_may_not_lift_writes_nothing() {
    use crate::auth::{Principal, Role, Scope};

    let (_dir, store, subject) = world().await;
    let agent = Principal {
        user_id: 2,
        role: Role::Agent,
        scope: Scope::Write,
    };
    let err = store
        .write(move |tx| {
            gates::record_override(
                tx,
                10,
                &agent,
                &gates::Override {
                    operation: Operation::MoveCard,
                    subject,
                    gate: "busy",
                    lift: Lift::Person,
                    reason: "because",
                    cause: None,
                },
            )
        })
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "only a person may lift the busy gate");
    let written = store
        .read(|c| read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == gates::OVERRIDDEN_EVENT)
        .count();
    assert_eq!(written, 0);
}

#[test]
fn gate_events_are_offered_to_extensions_with_issues_read() {
    for kind in [DECIDED_EVENT, gates::OVERRIDDEN_EVENT] {
        assert_eq!(
            crate::extensions::kind_permission(kind),
            Some("issues.read")
        );
    }
}
