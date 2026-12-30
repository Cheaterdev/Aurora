//! Cycles: states, who may write, one open cycle, the initiative link, the
//! card rule of the schema and the replay.

use crate::auth::{Principal, Role, Scope};
use crate::cycles::{self, Cycle, CyclePatch, CycleState, NewCycle};
use crate::events::{self, EventFilter};
use crate::initiatives::{self, NewInitiative};
use crate::invariants;
use crate::projects::Rejection;
use crate::tests_support::issues::{NewIssue, create_issue};
use crate::tests_support::projects::{create_issue_type, create_project};
use crate::tests_support::test_actor;
use crate::{Store, StoreError};

struct World {
    store: Store,
    owner: Principal,
    _dir: tempfile::TempDir,
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let owner = store
        .write(|tx| {
            let owner = test_actor(tx);
            for key in ["TRK", "OTH"] {
                create_project(tx, 1, key, key, None)?;
                create_issue_type(tx, 1, key, "Task")?;
            }
            Ok(owner)
        })
        .await
        .unwrap();
    World {
        store,
        owner,
        _dir: dir,
    }
}

fn named(name: &str) -> NewCycle {
    NewCycle {
        name: name.into(),
        ..NewCycle::default()
    }
}

fn rejection(err: StoreError) -> Rejection {
    match err {
        StoreError::Rejected(rejection) => rejection,
        other => panic!("expected a rejection, got {other}"),
    }
}

impl World {
    async fn create(
        &self,
        actor: Principal,
        key: &'static str,
        new: NewCycle,
    ) -> Result<Cycle, StoreError> {
        self.store
            .write(move |tx| cycles::create_cycle(tx, 5, &actor, key, new))
            .await
    }

    async fn made(&self, name: &str) -> i64 {
        self.create(self.owner, "TRK", named(name))
            .await
            .unwrap()
            .id
    }

    async fn update(
        &self,
        actor: Principal,
        id: i64,
        patch: CyclePatch,
    ) -> Result<Cycle, StoreError> {
        self.store
            .write(move |tx| cycles::update_cycle(tx, 6, &actor, "TRK", id, patch))
            .await
    }

    async fn state(&self, id: i64, to: CycleState) -> Result<Cycle, StoreError> {
        self.state_as(self.owner, id, to).await
    }

    async fn state_as(
        &self,
        actor: Principal,
        id: i64,
        to: CycleState,
    ) -> Result<Cycle, StoreError> {
        self.store
            .write(move |tx| cycles::set_cycle_state(tx, 7, &actor, "TRK", id, to))
            .await
    }

    async fn kinds(&self) -> Vec<String> {
        self.store
            .read(|c| {
                Ok(
                    events::read_events(c, 0, Some(500), &EventFilter::default())?
                        .into_iter()
                        .filter(|e| e.kind.starts_with("cycle."))
                        .map(|e| e.kind)
                        .collect(),
                )
            })
            .await
            .unwrap()
    }

    async fn invariants_hold(&self) {
        let report = self.store.read(|c| Ok(invariants::check(c))).await.unwrap();
        assert!(report.ok(), "{:#?}", report.failed());
    }
}

#[tokio::test]
async fn states_move_forward_closed_is_final_and_one_cycle_is_open() {
    use CycleState::{Closed, Open, Paused, Planned};
    let w = world().await;
    let first = w.made("First").await;
    let second = w.made("Second").await;

    let err = w.state(first, Paused).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));
    assert_eq!(w.state(first, Open).await.unwrap().state, Open);
    // Asking again writes nothing.
    w.state(first, Open).await.unwrap();

    let err = w.state(second, Open).await.unwrap_err();
    assert!(rejection(err).to_string().contains("already has an open"));
    w.state(first, Paused).await.unwrap();
    w.state(second, Open).await.unwrap();
    let err = w.state(first, Open).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));

    w.state(first, Closed).await.unwrap();
    for to in [Planned, Open, Paused] {
        let err = w.state(first, to).await.unwrap_err();
        assert!(matches!(rejection(err), Rejection::Conflict(_)));
    }
    let patch = CyclePatch {
        name: Some("Renamed".into()),
        ..CyclePatch::default()
    };
    let err = w.update(w.owner, first, patch).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));

    assert_eq!(
        w.kinds().await,
        [
            "cycle.created",
            "cycle.created",
            "cycle.state_changed",
            "cycle.state_changed",
            "cycle.state_changed",
            "cycle.state_changed",
        ]
    );
    w.invariants_hold().await;
}

#[tokio::test]
async fn only_an_owner_writes() {
    let w = world().await;
    let id = w.made("First").await;
    for role in [Role::Member, Role::Agent] {
        let actor = Principal {
            role,
            scope: Scope::Write,
            ..w.owner
        };
        let refused = [
            w.create(actor, "TRK", named("Theirs")).await.unwrap_err(),
            w.update(actor, id, CyclePatch::default())
                .await
                .unwrap_err(),
            w.state_as(actor, id, CycleState::Open).await.unwrap_err(),
        ];
        for err in refused {
            assert!(matches!(rejection(err), Rejection::Forbidden(_)));
        }
    }
    assert_eq!(w.kinds().await, ["cycle.created"]);
}

#[tokio::test]
async fn fields_order_and_the_initiative_link() {
    let w = world().await;
    let actor = w.owner;
    let (initiative, elsewhere) = w
        .store
        .write(move |tx| {
            let new = |name: &str| NewInitiative {
                name: name.into(),
                ..NewInitiative::default()
            };
            let here = initiatives::create_initiative(tx, 2, &actor, "TRK", new("Here"))?;
            let there = initiatives::create_initiative(tx, 2, &actor, "OTH", new("There"))?;
            Ok((here.initiative.id, there.initiative.id))
        })
        .await
        .unwrap();

    let foreign = NewCycle {
        initiative_id: Some(elsewhere),
        ..named("Foreign")
    };
    let err = w.create(actor, "TRK", foreign).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::NotFound(_)));
    let err = w.create(actor, "TRK", named("  ")).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Invalid(_)));

    let first = w.made("First").await;
    let linked = NewCycle {
        initiative_id: Some(initiative),
        objective: Some("Ship it".into()),
        criteria: Some("Tests pass".into()),
        ..named("Second")
    };
    let second = w.create(actor, "TRK", linked).await.unwrap();
    assert_eq!(second.position, 2);
    let err = w.create(actor, "TRK", named("First")).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));

    let patch = CyclePatch {
        position: Some(0),
        objective: Some(None),
        ..CyclePatch::default()
    };
    let moved = w.update(actor, second.id, patch).await.unwrap();
    assert_eq!((moved.position, moved.objective.as_str()), (0, ""));
    let order: Vec<i64> = w
        .store
        .read(|c| cycles::list_cycles(c, "TRK", None))
        .await
        .unwrap()
        .iter()
        .map(|c| c.id)
        .collect();
    assert_eq!(order, [second.id, first]);

    w.state(second.id, CycleState::Closed).await.unwrap();
    w.store
        .write(move |tx| initiatives::delete_initiative(tx, 9, &actor, "TRK", initiative))
        .await
        .unwrap();
    let id = second.id;
    let after = w
        .store
        .read(move |c| cycles::get_cycle(c, "TRK", id))
        .await
        .unwrap();
    assert_eq!(after.initiative_id, None);
    w.invariants_hold().await;
}

#[tokio::test]
async fn the_schema_keeps_a_card_in_one_cycle_that_is_not_closed() {
    let w = world().await;
    let first = w.made("First").await;
    let second = w.made("Second").await;
    let (card, foreign) = w
        .store
        .write(|tx| {
            let card = |title: &str| NewIssue {
                title: title.into(),
                ..NewIssue::default()
            };
            create_issue(tx, 3, "TRK", card("here"))?;
            create_issue(tx, 3, "OTH", card("there"))?;
            let id = |title: &str| {
                tx.query_row("SELECT id FROM issue WHERE title = ?1", [title], |row| {
                    row.get::<_, i64>(0)
                })
            };
            Ok((id("here")?, id("there")?))
        })
        .await
        .unwrap();
    let add = async |cycle: i64, issue: i64| {
        w.store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO cycle_card (cycle_id, issue_id, added) VALUES (?1, ?2, 4)",
                    [cycle, issue],
                )?;
                Ok(())
            })
            .await
    };

    add(first, card).await.unwrap();
    assert!(add(second, card).await.is_err());
    assert!(add(second, foreign).await.is_err());
    // Closing carries the card on: the closed cycle keeps it, and the second
    // has it already.
    w.state(first, CycleState::Closed).await.unwrap();
    assert!(add(second, card).await.is_err());
    let held: i64 = w
        .store
        .read(move |c| {
            Ok(c.query_row(
                "SELECT COUNT(*) FROM cycle_card WHERE issue_id = ?1",
                [card],
                |row| row.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(held, 2);
}

#[tokio::test]
async fn the_owner_moves_a_card_between_cycles_and_closed_ones_keep_it() {
    let w = world().await;
    let first = w.made("First").await;
    let second = w.made("Second").await;
    let owner = w.owner;
    let number = w
        .store
        .write(move |tx| {
            let card = NewIssue {
                title: "here".into(),
                ..NewIssue::default()
            };
            Ok(create_issue(tx, 3, "TRK", card)?.issue.number)
        })
        .await
        .unwrap();
    let set = async |actor: Principal, cycle: Option<i64>| {
        w.store
            .write(move |tx| cycles::set_card_cycle(tx, 7, &actor, "TRK", number, cycle))
            .await
            .map(|card| card.issue.cycle_id)
    };
    let events = async || {
        w.store
            .read(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM event WHERE kind = 'issue.updated'",
                    [],
                    |row| row.get::<_, i64>(0),
                )?)
            })
            .await
            .unwrap()
    };

    let member = Principal {
        role: Role::Member,
        ..owner
    };
    let err = set(member, Some(first)).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Forbidden(_)));

    assert_eq!(set(owner, Some(first)).await.unwrap(), Some(first));
    assert_eq!(set(owner, Some(first)).await.unwrap(), Some(first));
    assert_eq!(events().await, 1);
    assert_eq!(set(owner, Some(second)).await.unwrap(), Some(second));
    assert_eq!(set(owner, None).await.unwrap(), None);
    assert!(set(owner, Some(second + 100)).await.is_err());

    set(owner, Some(first)).await.unwrap();
    w.state(first, CycleState::Closed).await.unwrap();
    let err = set(owner, Some(first)).await.unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));
    // Nothing to take it out of: the closed cycle keeps the card.
    assert_eq!(set(owner, None).await.unwrap(), None);
    assert_eq!(set(owner, Some(second)).await.unwrap(), Some(second));
    let closed = w
        .store
        .read(|c| {
            let id = c.query_row("SELECT id FROM issue WHERE title = 'here'", [], |row| {
                row.get(0)
            })?;
            cycles::closed_cycles_of(c, id)
        })
        .await
        .unwrap();
    assert_eq!(closed, [first]);
    w.invariants_hold().await;
}

mod hold {
    use serde_json::json;

    use super::{World, world};
    use crate::agents::{self, NewAgent};
    use crate::areas;
    use crate::cycles::{self, CycleState};
    use crate::events::{self, EventFilter};
    use crate::runs::{self, Limits, NewRun, RunReason, RunStatus};
    use crate::tests_support::issues::{NewIssue, create_issue};
    use crate::{Store, why_blocked};

    fn limits() -> Limits {
        Limits {
            max_runs: 10,
            max_queued_per_agent: 1,
            max_queue_wait_ms: 100,
        }
    }

    /// Cards TRK-1 to TRK-3 and an agent that may run them all at once.
    async fn setup(w: &World) -> i64 {
        let actor = w.owner;
        w.store
            .write(move |tx| {
                for n in 0..3 {
                    let card = NewIssue {
                        title: format!("card {n}"),
                        description: Some("do it".into()),
                        assignee_id: Some(actor.user_id),
                        ..NewIssue::default()
                    };
                    create_issue(tx, 2, "TRK", card)?;
                }
                let new = NewAgent {
                    name: Some("builder".into()),
                    command: "x".into(),
                    projects: vec!["TRK".into()],
                    max_concurrent: Some(10),
                    ..NewAgent::default()
                };
                Ok(agents::create_agent(tx, 3, &actor, new)?.id)
            })
            .await
            .unwrap()
    }

    async fn start(
        store: &Store,
        agent: i64,
        number: i64,
        reason: RunReason,
        at: i64,
    ) -> runs::Run {
        store
            .write(move |tx| {
                let new = NewRun {
                    agent_id: agent,
                    project: "TRK".into(),
                    number,
                    reason,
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
                    limits: Some(limits()),
                };
                Ok(runs::create_run(tx, at, None, new)?.run)
            })
            .await
            .unwrap()
    }

    /// How many runs a scheduler pass started, and how many it canceled.
    async fn pass(store: &Store, at: i64) -> (usize, usize) {
        let done = store
            .write(move |tx| runs::schedule(tx, at, "boot-2", None, &limits(), true))
            .await
            .unwrap();
        (done.promoted.len(), done.canceled.len())
    }

    async fn require(w: &World, on: bool) -> bool {
        let actor = w.owner;
        w.store
            .write(move |tx| cycles::set_required(tx, 4, &actor, "TRK", on))
            .await
            .unwrap()
    }

    async fn assign(w: &World, number: i64, cycle: Option<i64>) {
        let actor = w.owner;
        w.store
            .write(move |tx| cycles::set_card_cycle(tx, 5, &actor, "TRK", number, cycle))
            .await
            .unwrap();
    }

    async fn waiting(store: &Store) -> Vec<(&'static str, String)> {
        store
            .read(|c| runs::queue_view(c, None, None))
            .await
            .unwrap()
            .queued
            .into_iter()
            .map(|e| (e.waiting_on, e.reason))
            .collect()
    }

    fn held(why: &str) -> (&'static str, String) {
        (
            "cycle",
            format!("{why}; only cards of the open cycle start"),
        )
    }

    #[tokio::test]
    async fn it_is_off_by_default_and_only_the_owner_turns_it_on() {
        let w = world().await;
        let agent = setup(&w).await;
        let run = start(&w.store, agent, 1, RunReason::Assigned, 10).await;
        assert_eq!(run.status, RunStatus::Starting);

        let member = crate::auth::Principal {
            role: crate::auth::Role::Member,
            ..w.owner
        };
        let refused = w
            .store
            .write(move |tx| cycles::set_required(tx, 11, &member, "TRK", true))
            .await;
        assert!(refused.is_err());
        assert!(require(&w, true).await);
        assert!(!require(&w, true).await);
    }

    #[tokio::test]
    async fn a_run_outside_the_open_cycle_waits_and_the_reason_is_shown() {
        let w = world().await;
        let agent = setup(&w).await;
        require(&w, true).await;
        let cycle = w.made("First").await;
        assign(&w, 1, Some(cycle)).await;

        // Held runs do not fill the queue, and a mention is held too.
        let first = start(&w.store, agent, 1, RunReason::Mentioned, 10).await;
        let second = start(&w.store, agent, 2, RunReason::Assigned, 10).await;
        assert_eq!(first.status, RunStatus::Queued);
        assert_eq!(second.status, RunStatus::Queued);
        assert_eq!(
            waiting(&w.store).await,
            [
                held("the card's cycle \"First\" is planned"),
                held("the card is in no cycle")
            ]
        );
        let why = w
            .store
            .read(|c| why_blocked::for_issue(c, "TRK", 1))
            .await
            .unwrap();
        assert_eq!(why.blocks.len(), 1);
        assert_eq!(why.blocks[0].gate, cycles::CYCLE_HOLD_GATE);

        // "Run anyway" does not lift it.
        let (actor, id) = (w.owner, first.id);
        let released = w
            .store
            .write(move |tx| areas::override_hold(tx, 11, &actor, id))
            .await;
        assert!(released.is_err());
        // Nor does the queue-wait limit run out while it is held.
        assert_eq!(pass(&w.store, 1000).await, (0, 0));

        w.state(cycle, CycleState::Open).await.unwrap();
        assert_eq!(pass(&w.store, 1001).await, (1, 0));
        assert_eq!(waiting(&w.store).await, [held("the card is in no cycle")]);
        require(&w, false).await;
        assert_eq!(pass(&w.store, 1002).await, (1, 0));
    }

    #[tokio::test]
    async fn pausing_leaves_running_runs_alone_and_the_hold_survives_a_restart() {
        let w = world().await;
        let agent = setup(&w).await;
        require(&w, true).await;
        let cycle = w.made("First").await;
        assign(&w, 1, Some(cycle)).await;
        assign(&w, 2, Some(cycle)).await;
        w.state(cycle, CycleState::Open).await.unwrap();
        let running = start(&w.store, agent, 1, RunReason::Assigned, 10).await;
        assert_eq!(running.status, RunStatus::Starting);

        w.state(cycle, CycleState::Paused).await.unwrap();
        let next = start(&w.store, agent, 2, RunReason::Assigned, 11).await;
        assert_eq!(next.status, RunStatus::Queued);
        assert_eq!(pass(&w.store, 12).await, (0, 0));
        let id = running.id;
        let still = w.store.read(move |c| runs::get_run(c, id)).await.unwrap();
        assert_eq!(still.run.status, RunStatus::Starting);

        let World { store, owner, _dir } = w;
        drop(store);
        let store = Store::open(_dir.path().join("test.db")).unwrap();
        let w = World { store, owner, _dir };
        assert_eq!(pass(&w.store, 500).await, (0, 0));
        assert_eq!(
            waiting(&w.store).await,
            [held("the card's cycle \"First\" is paused")]
        );
        w.state(cycle, CycleState::Open).await.unwrap();
        assert_eq!(pass(&w.store, 501).await, (1, 0));

        w.state(cycle, CycleState::Closed).await.unwrap();
        let last = start(&w.store, agent, 3, RunReason::Assigned, 502).await;
        assert_eq!(last.status, RunStatus::Queued);
        w.invariants_hold().await;
    }

    #[tokio::test]
    async fn a_condition_can_ask_whether_the_card_is_in_the_open_cycle() {
        let w = world().await;
        setup(&w).await;
        let cycle = w.made("First").await;
        assign(&w, 1, Some(cycle)).await;
        let holds = async |value: bool| {
            w.store
                .read(move |c| {
                    let created = events::read_events(c, 0, None, &EventFilter::default())?
                        .into_iter()
                        .find(|e| e.kind == "issue.created")
                        .unwrap();
                    let condition = json!({"field": "in_open_cycle", "op": "eq", "value": value});
                    crate::automations::condition_holds(c, &condition, &created)
                })
                .await
                .unwrap()
        };
        assert!(holds(false).await);
        w.state(cycle, CycleState::Open).await.unwrap();
        assert!(holds(true).await);
    }
}
