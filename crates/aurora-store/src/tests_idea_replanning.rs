//! A change after the breakdown, a dropped idea with open cards, and a removal
//! that would uncover a requirement.

use rusqlite::Transaction;

use crate::auth::{Principal, Role};
use crate::idea_delivery;
use crate::idea_planning::{self, Breakdown, CardChange, CardRemoval, Coverage, Size, Task};
use crate::idea_replanning::{self, Change, OpenChoice, OpenTasks};
use crate::ideas::{self, IdeaDetail, NewIdea, NewRequirement, RequirementKind, Stage, StageMove};
use crate::intake::{self, SettingsPatch};
use crate::issues;
use crate::projects::{self, Rejection, StateType};
use crate::removal::{self, Choice, Runs, Step};
use crate::tests_support::projects::create_project;
use crate::tests_support::test_actor;
use crate::{Store, StoreError};

async fn write<T: Send + 'static>(
    store: &Store,
    f: impl FnOnce(&Transaction<'_>, &Principal) -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    store.write(move |tx| f(tx, &test_actor(tx))).await
}

fn task(key: &str) -> Task {
    Task {
        key: key.into(),
        title: format!("Task {key}"),
        goal: "A goal".into(),
        done_when: "It works".into(),
        size: Size::Small,
        team: "test actor".into(),
        depends_on: Vec::new(),
    }
}

fn covers(requirement_id: i64, tasks: &[&str]) -> Coverage {
    Coverage {
        requirement_id,
        tasks: tasks.iter().map(|k| k.to_string()).collect(),
    }
}

/// An idea in delivery whose two must requirements are covered by TRK-1 and
/// TRK-2. Returns the requirement ids.
async fn deliver(store: &Store) -> [i64; 2] {
    write(store, |tx, actor| {
        create_project(tx, 1, "TRK", "Tracker", None)?;
        projects::create_issue_type(tx, 1, actor, "TRK", "Task")?;
        tx.execute(
            "UPDATE user SET role = 'owner' WHERE id = ?1",
            [actor.user_id],
        )?;
        let new = NewIdea {
            title: "Export".into(),
            body: None,
        };
        ideas::create_idea(tx, 10, actor, "TRK", new)?;
        let mut ids = [0; 2];
        for (id, text) in ids.iter_mut().zip(["Exports cards", "Exports comments"]) {
            let new = NewRequirement {
                text: text.into(),
                kind: RequirementKind::Must,
                status: None,
            };
            *id = ideas::add_requirement(tx, 11, actor, "TRK", 1, new)?.id;
        }
        let approved = StageMove {
            stage: Stage::Approved,
            version: None,
        };
        ideas::move_stage(tx, 12, actor, "TRK", 1, approved)?;
        let breakdown = Breakdown {
            tasks: vec![task("cards"), task("comments")],
            coverage: vec![covers(ids[0], &["cards"]), covers(ids[1], &["comments"])],
            ..Breakdown::default()
        };
        let proposal = idea_planning::propose(tx, 13, actor, "TRK", 1, 3, breakdown)?;
        idea_delivery::accept(tx, 14, actor, "TRK", 1, proposal.id)?;
        Ok(ids)
    })
    .await
    .unwrap()
}

async fn idea(store: &Store) -> IdeaDetail {
    store.read(|c| ideas::get_idea(c, "TRK", 1)).await.unwrap()
}

async fn card(store: &Store, number: i64) -> issues::IssueDetail {
    store
        .read(move |c| issues::get_issue(c, "TRK", number))
        .await
        .unwrap()
}

#[tokio::test]
async fn a_changed_requirement_reopens_planning_with_a_difference_to_accept() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let [cards, comments] = deliver(&store).await;
    assert!(idea(&store).await.tracing.difference.is_none());

    let added = write(&store, move |tx, actor| {
        let patch = ideas::RequirementPatch {
            text: Some("Exports cards as CSV".into()),
            kind: None,
            status: None,
        };
        ideas::update_requirement(tx, 20, actor, "TRK", 1, cards, patch)?;
        ideas::remove_requirement(tx, 21, actor, "TRK", 1, comments)?;
        let new = NewRequirement {
            text: "Exports labels".into(),
            kind: RequirementKind::Must,
            status: None,
        };
        Ok(ideas::add_requirement(tx, 22, actor, "TRK", 1, new)?.id)
    })
    .await
    .unwrap();

    let reopened = idea(&store).await;
    assert_eq!(reopened.idea.stage, Stage::Planning);
    let difference = reopened.tracing.difference.unwrap();
    assert_eq!((difference.from_version, difference.to_version), (3, 6));
    let changes: Vec<_> = difference
        .requirements
        .iter()
        .map(|c| (c.requirement_id, c.change, c.was_text.as_deref()))
        .collect();
    assert_eq!(
        changes,
        [
            (cards, Change::Changed, Some("Exports cards")),
            (comments, Change::Removed, None),
            (added, Change::Added, None),
        ]
    );
    let affected: Vec<_> = difference
        .affected
        .iter()
        .map(|t| (t.number, t.requirements.clone()))
        .collect();
    assert_eq!(affected, [(1, vec![cards]), (2, vec![comments])]);

    let proposal = write(&store, move |tx, actor| {
        let breakdown = Breakdown {
            tasks: vec![task("labels")],
            coverage: vec![covers(added, &["labels"])],
            changes: vec![CardChange {
                card: 1,
                title: Some("Write the CSV file".into()),
                goal: "Cards as CSV".into(),
                done_when: "A CSV file opens".into(),
                depends_on: Vec::new(),
            }],
            removals: vec![CardRemoval {
                card: 2,
                reason: "Comments are no longer exported".into(),
            }],
        };
        idea_planning::propose(tx, 23, actor, "TRK", 1, 6, breakdown)
    })
    .await
    .unwrap();
    assert!(proposal.problems.is_empty(), "{:?}", proposal.problems);
    // Nothing changes until a person accepts.
    assert_eq!(card(&store, 1).await.issue.title, "Task cards");
    assert!(card(&store, 2).await.removal.is_none());

    write(&store, move |tx, actor| {
        idea_delivery::accept(tx, 24, actor, "TRK", 1, proposal.id)
    })
    .await
    .unwrap();
    let delivered = idea(&store).await;
    assert_eq!(delivered.idea.stage, Stage::InDelivery);
    assert_eq!(delivered.idea.approved_version, Some(6));
    assert!(delivered.tracing.difference.is_none());
    assert_eq!(card(&store, 1).await.issue.title, "Write the CSV file");
    let removed = card(&store, 2).await;
    assert!(!removed.issue.archived);
    assert!(removed.removal.is_some(), "the gate holds the removal");
    let new = card(&store, 3).await;
    assert_eq!(new.serves[0].requirement_id, added);
    assert_eq!(new.issue.initiative_id, removed.issue.initiative_id);
    store.close().await;
}

#[tokio::test]
async fn a_dropped_idea_asks_about_its_open_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    deliver(&store).await;
    write(&store, |tx, actor| {
        let dropped = StageMove {
            stage: Stage::Dropped,
            version: None,
        };
        ideas::move_stage(tx, 20, actor, "TRK", 1, dropped)
    })
    .await
    .unwrap();
    let asked: Vec<i64> = idea(&store)
        .await
        .tracing
        .open_tasks
        .iter()
        .map(|t| t.number)
        .collect();
    assert_eq!(asked, [1, 2]);

    let decide = |choice, number: i64, agent: bool| {
        write(&store, move |tx, actor| {
            let mut actor = *actor;
            if agent {
                actor.role = Role::Agent;
            }
            let wanted = OpenTasks {
                choice,
                tasks: Some(vec![number]),
            };
            idea_replanning::decide_open_tasks(tx, 21, &actor, "TRK", 1, wanted)
        })
    };
    assert!(matches!(
        decide(OpenChoice::Keep, 1, true).await,
        Err(StoreError::Rejected(Rejection::Forbidden(_)))
    ));
    let after = decide(OpenChoice::Park, 1, false).await.unwrap();
    assert_eq!(after.tracing.open_tasks.len(), 1);
    let columns = store
        .read(|c| projects::list_columns(c, "TRK"))
        .await
        .unwrap();
    let parked = card(&store, 1).await.issue.column_id;
    assert!(
        columns
            .iter()
            .any(|c| c.id == parked && c.state_type == StateType::Backlog)
    );
    let after = decide(OpenChoice::Remove, 2, false).await.unwrap();
    assert!(after.tracing.open_tasks.is_empty());
    assert!(card(&store, 2).await.removal.is_some());
    store.close().await;
}

#[tokio::test]
async fn a_removal_review_names_the_requirement_it_would_uncover() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let [cards, _] = deliver(&store).await;
    let request = write(&store, |tx, actor| {
        let patch = SettingsPatch {
            review_removals: Some(true),
            ..SettingsPatch::default()
        };
        intake::set_settings(tx, 20, actor, "TRK", patch)?;
        let reason = "Not needed".into();
        removal::apply(tx, 21, actor, "TRK", 1, Step::Request { reason })?;
        let options = vec![Choice::CancelReconnect { runs: Runs::Wait }];
        removal::apply(tx, 22, actor, "TRK", 1, Step::Options(options))
    })
    .await
    .unwrap();
    let warnings = &request.options[0].warnings;
    let named = format!("leaves must requirement {cards} of idea 1 (\"Exports cards\") uncovered");
    assert!(warnings.contains(&named), "{warnings:?}");
    store.close().await;
}

/// Adds a must requirement to the delivered idea, which sends it back to
/// planning. Returns the requirement's id and the idea's version.
async fn reopen(store: &Store) -> (i64, i64) {
    let added = write(store, |tx, actor| {
        let new = NewRequirement {
            text: "Exports labels".into(),
            kind: RequirementKind::Must,
            status: None,
        };
        Ok(ideas::add_requirement(tx, 30, actor, "TRK", 1, new)?.id)
    })
    .await
    .unwrap();
    let reopened = idea(store).await.idea;
    assert_eq!(reopened.stage, Stage::Planning);
    (added, reopened.version)
}

fn labels_task(depends_on: &[&str]) -> Task {
    Task {
        depends_on: depends_on.iter().map(|k| k.to_string()).collect(),
        ..task("labels")
    }
}

fn change(card: i64, title: &str, depends_on: &[&str]) -> CardChange {
    CardChange {
        card,
        title: Some(title.into()),
        goal: "A goal".into(),
        done_when: "It works".into(),
        depends_on: depends_on.iter().map(|k| k.to_string()).collect(),
    }
}

async fn propose(
    store: &Store,
    version: i64,
    breakdown: Breakdown,
) -> Result<idea_planning::Proposal, StoreError> {
    write(store, move |tx, actor| {
        idea_planning::propose(tx, 40, actor, "TRK", 1, version, breakdown)
    })
    .await
}

/// Whether card `from` blocks card `to` of TRK.
async fn blocks(store: &Store, from: i64, to: i64) -> bool {
    let links = card(store, to).await.links;
    links.blocked_by.iter().any(|l| l.number == from)
}

#[tokio::test]
async fn new_tasks_may_depend_on_cards_of_the_project_without_a_cycle() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    deliver(&store).await;
    write(&store, |tx, actor| {
        let new = issues::NewIssue {
            title: "Set up logging".into(),
            ..issues::NewIssue::default()
        };
        issues::create_issue(tx, 20, actor, "TRK", new)?;
        create_project(tx, 21, "OPS", "Operations", None)?;
        projects::create_issue_type(tx, 21, actor, "OPS", "Task")?;
        let new = issues::NewIssue {
            title: "Rotate the logs".into(),
            ..issues::NewIssue::default()
        };
        issues::create_issue(tx, 22, actor, "OPS", new)?;
        crate::links::add_link(tx, 23, actor, "TRK", 1, 2, crate::links::LinkKind::Blocks)
    })
    .await
    .unwrap();
    let (added, version) = reopen(&store).await;
    let with = |task: Task, changes: Vec<CardChange>| Breakdown {
        tasks: vec![task],
        coverage: vec![covers(added, &["labels"])],
        changes,
        ..Breakdown::default()
    };

    // Refused outright: a card of another project, one there is not, one named
    // twice, a card waiting on itself and a task named like a card.
    let mut card_like = labels_task(&[]);
    card_like.key = "TRK-9".into();
    let refused = [
        with(labels_task(&["OPS-1"]), Vec::new()),
        with(labels_task(&["TRK-99"]), Vec::new()),
        with(labels_task(&["TRK-3", "trk-3"]), Vec::new()),
        with(labels_task(&[]), vec![change(1, "Cards", &["TRK-1"])]),
        with(card_like, Vec::new()),
    ];
    for wrong in refused {
        let result = propose(&store, version, wrong.clone()).await;
        assert!(
            matches!(result, Err(StoreError::Rejected(Rejection::Invalid(_)))),
            "{wrong:?}: {result:?}"
        );
    }

    // The new task waits on TRK-1, which would wait on the new task.
    let through_new = with(
        labels_task(&["TRK-1"]),
        vec![change(1, "Cards", &["labels"])],
    );
    let problems = propose(&store, version, through_new)
        .await
        .unwrap()
        .problems;
    assert_eq!(
        problems,
        ["the dependencies form a cycle through the tasks labels and the cards TRK-1"]
    );
    // TRK-1 blocks TRK-2 already.
    let through_old = with(labels_task(&[]), vec![change(1, "Cards", &["TRK-2"])]);
    let problems = propose(&store, version, through_old)
        .await
        .unwrap()
        .problems;
    assert_eq!(
        problems,
        ["the dependencies form a cycle through the cards TRK-1, TRK-2"]
    );

    let right = with(
        labels_task(&["TRK-3"]),
        vec![change(2, "Comments", &["labels"])],
    );
    let proposal = propose(&store, version, right).await.unwrap();
    assert!(proposal.problems.is_empty(), "{:?}", proposal.problems);
    write(&store, move |tx, actor| {
        idea_delivery::accept(tx, 41, actor, "TRK", 1, proposal.id)
    })
    .await
    .unwrap();
    let new = idea(&store).await.tracing.coverage;
    assert!(new.iter().any(|c| c.requirement_id == added));
    assert_eq!(card(&store, 4).await.issue.title, "Task labels");
    assert!(blocks(&store, 3, 4).await);
    assert!(blocks(&store, 4, 2).await);
    store.close().await;
}

#[tokio::test]
async fn changed_tasks_have_to_pass_the_readiness_checks() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    deliver(&store).await;
    write(&store, |tx, actor| {
        let gate = SettingsPatch {
            enabled: Some(true),
            ..SettingsPatch::default()
        };
        intake::set_settings(tx, 20, actor, "TRK", gate)
    })
    .await
    .unwrap();
    let (added, version) = reopen(&store).await;
    let with = |changes: Vec<CardChange>| Breakdown {
        tasks: vec![labels_task(&[])],
        coverage: vec![covers(added, &["labels"])],
        changes,
        ..Breakdown::default()
    };

    let unmarked = with(vec![change(1, "Decision: CSV or JSON", &[])]);
    let problems = propose(&store, version, unmarked).await.unwrap().problems;
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert!(
        problems[0].starts_with("card TRK-1 fails the readiness check decision_marked"),
        "{problems:?}"
    );
    assert_eq!(card(&store, 1).await.issue.title, "Task cards");

    // A changed card that now waits on a new task keeps passing: the proposal
    // reviews its links.
    let linked = with(vec![change(1, "Write the CSV file", &["labels"])]);
    let proposal = propose(&store, version, linked).await.unwrap();
    assert!(proposal.problems.is_empty(), "{:?}", proposal.problems);
    write(&store, move |tx, actor| {
        idea_delivery::accept(tx, 41, actor, "TRK", 1, proposal.id)
    })
    .await
    .unwrap();
    assert!(blocks(&store, 3, 1).await);
    let changed = card(&store, 1).await;
    assert_eq!(changed.issue.title, "Write the CSV file");
    assert!(changed.readiness.is_some_and(|r| r.ready));
    store.close().await;
}
