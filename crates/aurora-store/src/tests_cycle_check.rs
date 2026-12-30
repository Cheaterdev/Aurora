//! The rules a cycle meets before it opens, the refusal, and what happens to an
//! open cycle that stops meeting them.

use crate::agents::{self, NewAgent};
use crate::auth::Principal;
use crate::cycle_check::{self, Check, ProblemKind};
use crate::cycles::{self, CycleState, NewCycle};
use crate::issues::IssuePatch;
use crate::projects::{self, Rejection, StateType};
use crate::runs::{self, Limits, NewRun, RunReason, RunStatus};
use crate::tests_support::issues::{NewIssue, create_issue, update_issue};
use crate::tests_support::projects::{create_issue_type, create_project};
use crate::tests_support::test_actor;
use crate::{Store, StoreError, links};

struct World {
    store: Store,
    owner: Principal,
    cycle: i64,
    _dir: tempfile::TempDir,
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (owner, cycle) = store
        .write(|tx| {
            let owner = test_actor(tx);
            create_project(tx, 1, "TRK", "TRK", None)?;
            create_issue_type(tx, 1, "TRK", "Task")?;
            let new = NewCycle {
                name: "First".into(),
                ..NewCycle::default()
            };
            Ok((owner, cycles::create_cycle(tx, 1, &owner, "TRK", new)?.id))
        })
        .await
        .unwrap();
    World {
        store,
        owner,
        cycle,
        _dir: dir,
    }
}

impl World {
    /// A backlog card with a description and an assignee.
    async fn card(&self) -> i64 {
        let owner = self.owner;
        self.store
            .write(move |tx| {
                let new = NewIssue {
                    title: "card".into(),
                    description: Some("do it".into()),
                    assignee_id: Some(owner.user_id),
                    ..NewIssue::default()
                };
                Ok(create_issue(tx, 2, "TRK", new)?.issue.number)
            })
            .await
            .unwrap()
    }

    async fn sql(&self, sql: &'static str, number: i64) {
        self.store
            .write(move |tx| {
                tx.execute(sql, [number])?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn column(&self, number: i64, state: StateType) {
        self.store
            .write(move |tx| {
                let column = projects::list_columns(tx, "TRK")?
                    .into_iter()
                    .find(|c| c.state_type == state)
                    .map(|c| c.id);
                tx.execute(
                    "UPDATE issue SET column_id = ?1 WHERE number = ?2",
                    [column, Some(number)],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn join(&self, number: i64, cycle: i64) -> Result<(), StoreError> {
        let owner = self.owner;
        self.store
            .write(move |tx| {
                cycles::set_card_cycle(tx, 3, &owner, "TRK", number, Some(cycle)).map(|_| ())
            })
            .await
    }

    async fn link(&self, from: i64, to: i64, kind: links::LinkKind) {
        let owner = self.owner;
        self.store
            .write(move |tx| links::add_link(tx, 4, &owner, "TRK", from, to, kind).map(|_| ()))
            .await
            .unwrap();
    }

    async fn check(&self) -> Check {
        let cycle = self.cycle;
        self.store
            .read(move |c| cycle_check::check(c, "TRK", cycle))
            .await
            .unwrap()
    }

    async fn open(&self) -> Result<CycleState, StoreError> {
        let (owner, cycle) = (self.owner, self.cycle);
        self.store
            .write(move |tx| cycles::set_cycle_state(tx, 5, &owner, "TRK", cycle, CycleState::Open))
            .await
            .map(|c| c.state)
    }

    async fn state(&self) -> CycleState {
        let cycle = self.cycle;
        self.store
            .read(move |c| cycles::get_cycle(c, "TRK", cycle))
            .await
            .unwrap()
            .state
    }
}

fn kinds(check: &Check) -> Vec<(ProblemKind, &str)> {
    check
        .problems
        .iter()
        .map(|p| (p.kind, p.card.as_str()))
        .collect()
}

#[tokio::test]
async fn a_cycle_with_problems_shows_all_of_them_and_opens_once_fixed() {
    use links::LinkKind::Blocks;
    let w = world().await;
    let vague = w.card().await;
    let (a, b) = (w.card().await, w.card().await);
    let needed = w.card().await;
    for number in [vague, a, b] {
        w.join(number, w.cycle).await.unwrap();
    }
    w.sql(
        "UPDATE issue SET description = ' \n' WHERE number = ?1",
        vague,
    )
    .await;
    w.link(a, b, Blocks).await;
    // The API refuses a circle, so it is written as old data would hold it.
    w.sql(
        "INSERT INTO issue_link (from_issue_id, to_issue_id, kind, created)
         SELECT to_issue_id, from_issue_id, 'blocks', 4 FROM issue_link WHERE ?1 > 0",
        a,
    )
    .await;
    w.link(needed, vague, Blocks).await;

    let found = w.check().await;
    assert!(!found.ready);
    assert_eq!(
        kinds(&found),
        [
            (ProblemKind::NoDescription, "TRK-1"),
            (ProblemKind::LinkedOutside, "TRK-1"),
            (ProblemKind::BlockCircle, "TRK-2"),
        ]
    );
    assert_eq!(found.proposals.len(), 1);
    let proposal = &found.proposals[0];
    assert_eq!(
        (proposal.identifier.as_str(), proposal.column.as_str()),
        ("TRK-4", "Backlog")
    );
    assert_eq!(proposal.reasons, ["TRK-4 is its blocker for TRK-1"]);

    let err = w.open().await.unwrap_err();
    let StoreError::Rejected(Rejection::CycleNotReady(refused)) = err else {
        panic!("expected the refusal, got {err}");
    };
    assert_eq!(*refused, found);
    assert_eq!(w.state().await, CycleState::Planned);

    w.sql(
        "UPDATE issue SET description = 'x' WHERE number = ?1",
        vague,
    )
    .await;
    w.sql(
        "DELETE FROM issue_link WHERE from_issue_id =
             (SELECT id FROM issue WHERE number = ?1 + 1)",
        a,
    )
    .await;
    w.join(needed, w.cycle).await.unwrap();
    assert_eq!(w.check().await.problems, []);
    assert_eq!(w.open().await.unwrap(), CycleState::Open);
}

#[tokio::test]
async fn which_connections_are_sound() {
    use links::LinkKind::{Blocks, Duplicates, Relates};
    let w = world().await;
    let card = w.card().await;
    let dependent = w.card().await;
    let done = w.card().await;
    let canceled = w.card().await;
    let archived = w.card().await;
    let related = w.card().await;
    let duplicate = w.card().await;
    let parent = w.card().await;
    w.join(card, w.cycle).await.unwrap();
    w.link(card, dependent, Blocks).await;
    w.link(done, card, Blocks).await;
    w.link(card, canceled, Blocks).await;
    w.link(card, archived, Relates).await;
    w.link(related, card, Relates).await;
    w.link(duplicate, card, Duplicates).await;
    w.column(done, StateType::Completed).await;
    w.column(canceled, StateType::Canceled).await;
    w.column(duplicate, StateType::Canceled).await;
    w.sql("UPDATE issue SET archived = 1 WHERE number = ?1", archived)
        .await;
    w.sql(
        "UPDATE issue SET parent_id = (SELECT id FROM issue WHERE number = ?1)
         WHERE number = 1",
        parent,
    )
    .await;

    // Another cycle holds one of them: adding it would move it.
    let owner = w.owner;
    let other = w
        .store
        .write(move |tx| {
            let new = NewCycle {
                name: "Later".into(),
                ..NewCycle::default()
            };
            Ok(cycles::create_cycle(tx, 2, &owner, "TRK", new)?.id)
        })
        .await
        .unwrap();
    w.join(related, other).await.unwrap();

    let found = w.check().await;
    let others: Vec<(ProblemKind, &str)> = found
        .problems
        .iter()
        .map(|p| (p.kind, p.other.as_deref().unwrap_or_default()))
        .collect();
    assert_eq!(
        others,
        [
            (ProblemKind::LinkToCanceled, "TRK-4"),
            (ProblemKind::LinkToArchived, "TRK-5"),
            (ProblemKind::LinkedOutside, "TRK-6"),
        ]
    );
    let held: Vec<(i64, Option<&str>)> = found
        .proposals
        .iter()
        .map(|p| (p.number, p.cycle.as_ref().map(|c| c.name.as_str())))
        .collect();
    // The card above need not join: a branch can be in a cycle alone.
    assert_eq!(held, [(related, Some("Later"))]);
}

#[tokio::test]
async fn an_open_cycle_holds_a_card_that_breaks_a_rule() {
    let w = world().await;
    let card = w.card().await;
    let outside = w.card().await;
    let vague = w.card().await;
    w.sql(
        "UPDATE issue SET assignee_id = NULL WHERE number = ?1",
        vague,
    )
    .await;
    w.join(card, w.cycle).await.unwrap();
    w.open().await.unwrap();

    let err = w.join(vague, w.cycle).await.unwrap_err();
    assert!(err.to_string().contains("TRK-3 has no team"), "{err}");

    // The link is taken; the card of the cycle is not started.
    w.link(card, outside, links::LinkKind::Relates).await;
    let owner = w.owner;
    let agent = w
        .store
        .write(move |tx| {
            let new = NewAgent {
                name: Some("builder".into()),
                command: "x".into(),
                projects: vec!["TRK".into()],
                ..NewAgent::default()
            };
            Ok(agents::create_agent(tx, 6, &owner, new)?.id)
        })
        .await
        .unwrap();
    let limits = || Limits {
        max_runs: 10,
        max_queued_per_agent: 1,
        max_queue_wait_ms: 100,
    };
    let run = w
        .store
        .write(move |tx| {
            let new = NewRun {
                agent_id: agent,
                project: "TRK".into(),
                number: card,
                reason: RunReason::Assigned,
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
            Ok(runs::create_run(tx, 10, None, new)?.run)
        })
        .await
        .unwrap();
    assert_eq!(run.status, RunStatus::Queued);
    let pass = async |at: i64| {
        let done = w
            .store
            .write(move |tx| runs::schedule(tx, at, "boot-2", None, &limits(), true))
            .await
            .unwrap();
        (done.promoted.len(), done.canceled.len())
    };
    // Held past the queue-wait limit.
    assert_eq!(pass(1000).await, (0, 0));
    let queued = w
        .store
        .read(|c| runs::queue_view(c, None, None))
        .await
        .unwrap()
        .queued;
    assert_eq!(queued[0].waiting_on, "cycle");
    assert!(queued[0].reason.contains("TRK-2"), "{}", queued[0].reason);

    w.join(outside, w.cycle).await.unwrap();
    assert_eq!(pass(1001).await, (1, 0));
}

#[tokio::test]
async fn a_card_of_the_open_cycle_cannot_be_emptied_or_linked_to_a_gone_card() {
    let w = world().await;
    let (card, gone) = (w.card().await, w.card().await);
    w.column(gone, StateType::Canceled).await;
    w.join(card, w.cycle).await.unwrap();
    let edit = async |patch: IssuePatch| {
        w.store
            .write(move |tx| update_issue(tx, 5, "TRK", card, patch).map(|_| ()))
            .await
    };
    let emptied = || IssuePatch {
        description: Some(Some(" \n".into())),
        assignee_id: Some(None),
        ..IssuePatch::default()
    };
    // A cycle that only plans holds nothing yet.
    edit(emptied()).await.unwrap();
    let owner = w.owner;
    edit(IssuePatch {
        description: Some(Some("do it".into())),
        assignee_id: Some(Some(owner.user_id)),
        ..IssuePatch::default()
    })
    .await
    .unwrap();
    w.open().await.unwrap();

    let err = edit(emptied()).await.unwrap_err().to_string();
    assert!(err.contains("TRK-1 is in the open cycle"), "{err}");
    assert!(err.contains("write what to do"), "{err}");
    assert!(err.contains("give it an assignee"), "{err}");
    let err = w
        .store
        .write(move |tx| {
            links::add_link(tx, 6, &owner, "TRK", gone, card, links::LinkKind::Blocks).map(|_| ())
        })
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("TRK-2, which is canceled"), "{err}");
    assert_eq!(w.check().await.problems, []);

    // A card broken before stays editable.
    w.sql("UPDATE issue SET description = '' WHERE number = ?1", card)
        .await;
    edit(IssuePatch {
        title: Some("renamed".into()),
        description: Some(None),
        ..IssuePatch::default()
    })
    .await
    .unwrap();
}
