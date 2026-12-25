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
    w.state(first, CycleState::Closed).await.unwrap();
    add(second, card).await.unwrap();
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
