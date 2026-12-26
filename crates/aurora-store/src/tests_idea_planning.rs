//! Planning on an approved idea: questions, answers and the stored proposal.

use rusqlite::Transaction;

use crate::auth::{Principal, Role};
use crate::events::{self, EventFilter};
use crate::idea_delivery;
use crate::idea_discovery::{self, Discovery, DuplicateKind, Match, Report};
use crate::idea_planner;
use crate::idea_planning::{self, Breakdown, Coverage, MAX_ROUNDS, Proposal, Size, Task};
use crate::ideas::{
    self, IdeaPatch, NewIdea, NewRequirement, RequirementKind, RequirementPatch, RequirementStatus,
    Stage, StageMove,
};
use crate::initiatives::{self, NewInitiative};
use crate::intake::{self, SettingsPatch};
use crate::issues::{self, NewIssue};
use crate::projects::Rejection;
use crate::tests_support::projects::create_project;
use crate::tests_support::test_actor;
use crate::{Store, StoreError, notifications};

async fn write<T: Send + 'static>(
    store: &Store,
    f: impl FnOnce(&Transaction<'_>, &Principal) -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    store.write(move |tx| f(tx, &test_actor(tx))).await
}

/// Project TRK with one idea that has a must requirement, and its id.
async fn seed(store: &Store) -> i64 {
    write(store, |tx, actor| {
        create_project(tx, 1, "TRK", "Tracker", None)?;
        crate::projects::create_issue_type(tx, 1, actor, "TRK", "Task")?;
        // The test actor's row has no owner role of its own.
        tx.execute(
            "UPDATE user SET role = 'owner' WHERE id = ?1",
            [actor.user_id],
        )?;
        let new = NewIdea {
            title: "Export".into(),
            body: None,
        };
        ideas::create_idea(tx, 10, actor, "TRK", new)?;
        let must = NewRequirement {
            text: "Exports every card".into(),
            kind: RequirementKind::Must,
            status: None,
        };
        Ok(ideas::add_requirement(tx, 11, actor, "TRK", 1, must)?.id)
    })
    .await
    .unwrap()
}

async fn approve(store: &Store) {
    write(store, |tx, actor| {
        let wanted = StageMove {
            stage: Stage::Approved,
            version: None,
        };
        ideas::move_stage(tx, 12, actor, "TRK", 1, wanted)
    })
    .await
    .unwrap();
}

async fn stage_and_version(store: &Store) -> (Stage, i64) {
    let idea = store
        .read(|c| ideas::get_idea(c, "TRK", 1))
        .await
        .unwrap()
        .idea;
    (idea.stage, idea.version)
}

async fn ask(store: &Store, version: i64, questions: &[&str]) -> Result<Vec<i64>, StoreError> {
    let questions: Vec<String> = questions.iter().map(|q| q.to_string()).collect();
    write(store, move |tx, actor| {
        let idea = idea_planning::ask(tx, 20, actor, "TRK", 1, version, &questions)?;
        Ok(idea
            .requirements
            .iter()
            .filter(|r| r.kind == RequirementKind::Question)
            .map(|r| r.id)
            .collect())
    })
    .await
}

async fn answer(store: &Store, id: i64) {
    write(store, move |tx, actor| {
        let patch = RequirementPatch {
            text: Some("Which format? CSV.".into()),
            status: Some(RequirementStatus::Answered),
            ..RequirementPatch::default()
        };
        ideas::update_requirement(tx, 21, actor, "TRK", 1, id, patch)
    })
    .await
    .unwrap();
}

fn breakdown(requirement_id: i64) -> Breakdown {
    let task = |key: &str, depends_on: &[&str]| Task {
        key: key.into(),
        title: format!("Task {key}"),
        goal: "A goal".into(),
        done_when: "It works".into(),
        size: Size::Small,
        team: "test actor".into(),
        depends_on: depends_on.iter().map(|k| k.to_string()).collect(),
    };
    Breakdown {
        changes: Vec::new(),
        removals: Vec::new(),
        tasks: vec![task("read", &[]), task("write", &["read"])],
        coverage: vec![Coverage {
            requirement_id,
            tasks: vec!["read".into(), "write".into()],
        }],
    }
}

async fn proposal(store: &Store) -> Proposal {
    store
        .read(|c| idea_planning::current_proposal(c, "TRK", 1))
        .await
        .unwrap()
        .unwrap()
}

async fn count(store: &Store, sql: &'static str) -> i64 {
    store
        .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
        .await
        .unwrap()
}

/// Cards, links, initiatives and size labels: what accepting makes.
async fn made(store: &Store) -> [i64; 4] {
    [
        count(store, "SELECT COUNT(*) FROM issue").await,
        count(store, "SELECT COUNT(*) FROM issue_link").await,
        count(store, "SELECT COUNT(*) FROM initiative").await,
        count(store, "SELECT COUNT(*) FROM label").await,
    ]
}

async fn accept(store: &Store, id: i64) -> Result<Proposal, StoreError> {
    write(store, move |tx, actor| {
        idea_delivery::accept(tx, 40, actor, "TRK", 1, id)
    })
    .await
}

#[tokio::test]
async fn an_uncovered_requirement_and_a_cycle_go_back_to_the_planner() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let must = seed(&store).await;
    approve(&store).await;
    let before = made(&store).await;

    let mut uncovered = breakdown(must);
    uncovered.coverage.clear();
    let id = propose(&store, 2, uncovered).await.unwrap();
    assert_eq!(stage_and_version(&store).await, (Stage::Planning, 2));
    let problems = proposal(&store).await.problems;
    assert_eq!(
        problems,
        [
            format!("must requirement {must} is not covered by any task"),
            "task \"read\" covers no requirement".to_string(),
            "task \"write\" covers no requirement".to_string(),
        ]
    );
    assert!(is_conflict(&accept(&store, id).await));

    let mut cycle = breakdown(must);
    cycle.tasks[0].depends_on = vec!["write".into()];
    propose(&store, 2, cycle).await.unwrap();
    assert_eq!(stage_and_version(&store).await.0, Stage::Planning);
    assert_eq!(
        proposal(&store).await.problems,
        ["the dependencies form a cycle through the tasks read, write"]
    );
    assert_eq!(made(&store).await, before);
}

#[tokio::test]
async fn every_task_names_a_team_and_its_card_is_given_to_it() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let must = seed(&store).await;
    approve(&store).await;

    let mut wrong = breakdown(must);
    wrong.tasks[0].team = String::new();
    wrong.tasks[1].team = "nobody".into();
    propose(&store, 2, wrong).await.unwrap();
    assert_eq!(
        proposal(&store).await.problems,
        [
            "task \"read\" has no team: name the one that does it in `team`",
            "task \"write\" names \"nobody\", which is no team or person",
        ]
    );
    assert_eq!(made(&store).await[0], 0);

    let id = propose(&store, 2, breakdown(must)).await.unwrap();
    accept(&store, id).await.unwrap();
    let held = "SELECT COUNT(*) FROM issue i JOIN user u ON u.id = i.assignee_id
                WHERE u.name = 'test actor'";
    assert_eq!(count(&store, held).await, 2);

    // In no cycle yet, and already kept sound.
    let refused = write(&store, |tx, actor| {
        let patch = issues::IssuePatch {
            description: Some(None),
            ..issues::IssuePatch::default()
        };
        issues::update_issue(tx, 50, actor, "TRK", 1, patch).map(|_| ())
    })
    .await;
    assert!(is_conflict(&refused), "{refused:?}");
}

#[tokio::test]
async fn the_round_limit_hands_the_idea_to_the_owner() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let must = seed(&store).await;
    approve(&store).await;
    let mut wrong = breakdown(must);
    wrong.coverage.clear();

    for _ in 1..MAX_ROUNDS {
        propose(&store, 2, wrong.clone()).await.unwrap();
        assert_eq!(stage_and_version(&store).await.0, Stage::Planning);
    }
    let told = "SELECT COUNT(*) FROM notification WHERE kind = 'idea_breakdown'";
    assert_eq!(count(&store, told).await, 0);
    let id = propose(&store, 2, wrong.clone()).await.unwrap();
    assert_eq!(stage_and_version(&store).await.0, Stage::BreakdownProposed);
    assert_eq!(count(&store, told).await, 1);
    assert!(is_conflict(&propose(&store, 2, breakdown(must)).await));

    let refused = write(&store, move |tx, actor| {
        idea_planning::refuse(tx, 35, actor, "TRK", 1, id, "Cover the export")
    })
    .await
    .unwrap();
    assert_eq!(refused.problems.last().unwrap(), "Cover the export");
    assert_eq!(stage_and_version(&store).await.0, Stage::Planning);
    propose(&store, 2, breakdown(must)).await.unwrap();
    assert_eq!(stage_and_version(&store).await.0, Stage::BreakdownProposed);
}

#[tokio::test]
async fn accepting_makes_the_cards_with_their_links_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = Store::open(&path).unwrap();
    let must = seed(&store).await;
    approve(&store).await;
    let before = made(&store).await;
    let id = propose(&store, 2, breakdown(must)).await.unwrap();
    // The check tries the cards out and leaves nothing behind.
    assert_eq!(made(&store).await, before);

    let agent = write(&store, move |tx, actor| {
        let agent = Principal {
            role: Role::Agent,
            ..*actor
        };
        idea_delivery::accept(tx, 40, &agent, "TRK", 1, id)
    })
    .await;
    assert!(matches!(
        agent,
        Err(StoreError::Rejected(Rejection::Forbidden(_)))
    ));
    assert!(is_conflict(&accept(&store, id + 1).await));

    let accepted = accept(&store, id).await.unwrap();
    assert_eq!(accepted.accepted, Some(40));
    assert!(accepted.initiative.is_some());
    assert_eq!(stage_and_version(&store).await.0, Stage::InDelivery);
    let after = made(&store).await;
    assert_eq!(accept(&store, id).await.unwrap(), accepted);
    assert_eq!(made(&store).await, after);
    assert_eq!(
        [
            after[0] - before[0],
            after[1] - before[1],
            after[2] - before[2]
        ],
        // No initiative: the idea is one.
        [2, 1, 0]
    );
    store.close().await;

    let store = Store::open(&path).unwrap();
    let (cards, second) = store
        .read(|c| {
            Ok((
                idea_delivery::cards(c, "TRK", 1)?,
                issues::get_issue(c, "TRK", 2)?,
            ))
        })
        .await
        .unwrap();
    let seen: Vec<_> = cards
        .iter()
        .map(|c| (c.issue.as_str(), c.task.as_str(), c.idea_version))
        .collect();
    assert_eq!(seen, [("TRK-1", "read", 2), ("TRK-2", "write", 2)]);
    assert!(cards.iter().all(|c| c.requirements == [must]));
    assert!(
        second
            .issue
            .description
            .contains("Planned from idea 1 (\"Export\"), version 2.")
    );
    let in_initiative = "SELECT COUNT(*) FROM issue WHERE initiative_id IS NOT NULL";
    assert_eq!(count(&store, in_initiative).await, 2);
}

#[tokio::test]
async fn a_trusted_idea_accepts_a_passing_proposal_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let must = seed(&store).await;
    approve(&store).await;
    write(&store, |tx, actor| {
        idea_planning::set_auto_accept(tx, 25, actor, "TRK", 1, true)
    })
    .await
    .unwrap();
    let mut wrong = breakdown(must);
    wrong.coverage.clear();
    propose(&store, 2, wrong).await.unwrap();
    assert_eq!(made(&store).await[0], 0);

    propose(&store, 2, breakdown(must)).await.unwrap();
    assert_eq!(stage_and_version(&store).await.0, Stage::InDelivery);
    assert_eq!(made(&store).await[0], 2);
    assert!(proposal(&store).await.accepted.is_some());
}

#[tokio::test]
async fn cards_have_to_fit_the_plan_and_pass_the_intake_gate() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let must = seed(&store).await;
    approve(&store).await;
    write(&store, |tx, actor| {
        let gate = SettingsPatch {
            enabled: Some(true),
            ..SettingsPatch::default()
        };
        intake::set_settings(tx, 15, actor, "TRK", gate)?;
        let types = crate::projects::list_issue_types(tx, "TRK")?;
        let new = NewIssue {
            title: "task READ".into(),
            type_id: Some(types[0].id),
            ..NewIssue::default()
        };
        issues::create_issue(tx, 16, actor, "TRK", new)
    })
    .await
    .unwrap();
    let before = made(&store).await;

    let mut wrong = breakdown(must);
    wrong.tasks[1].title = "Decision: which format".into();
    propose(&store, 2, wrong).await.unwrap();
    let problems = proposal(&store).await.problems;
    assert_eq!(problems.len(), 2, "{problems:?}");
    assert_eq!(
        problems[0],
        "task \"read\" repeats the unfinished card TRK-1"
    );
    assert!(problems[1].contains("readiness check decision_marked"));
    assert_eq!(made(&store).await, before);

    let mut right = breakdown(must);
    right.tasks[0].title = "Read the cards".into();
    let id = propose(&store, 2, right).await.unwrap();
    assert!(proposal(&store).await.problems.is_empty());
    accept(&store, id).await.unwrap();
    // A person accepted, so the cards enter through the wanted column.
    let routed = "SELECT COUNT(*) FROM issue i JOIN intake_policy p
                  ON p.wanted_column_id = i.column_id WHERE i.number > 1";
    assert_eq!(count(&store, routed).await, 2);
}

#[tokio::test]
async fn only_an_approver_or_a_planner_run_may_ask_and_propose() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let must = seed(&store).await;
    approve(&store).await;
    // An agent without a planner run, one naming some other run, and a person
    // nobody made an approver.
    for (role, run) in [
        (Role::Agent, None),
        (Role::Agent, Some(7)),
        (Role::Member, None),
    ] {
        let asked = write(&store, move |tx, actor| {
            let other = Principal {
                user_id: actor.user_id,
                role,
                scope: actor.scope,
            };
            let questions = ["Which format?".to_string()];
            idea_planner::ask(tx, 20, &other, run, "TRK", 1, 2, &questions)
        })
        .await;
        let proposed = write(&store, move |tx, actor| {
            let other = Principal {
                user_id: actor.user_id,
                role,
                scope: actor.scope,
            };
            idea_planner::propose(tx, 20, &other, run, "TRK", 1, 2, breakdown(must))
        })
        .await;
        for refused in [asked.map(|_| ()), proposed.map(|_| ())] {
            assert!(
                matches!(refused, Err(StoreError::Rejected(Rejection::Forbidden(_)))),
                "{role:?} {run:?}: {refused:?}"
            );
        }
    }
    write(&store, move |tx, actor| {
        idea_planner::propose(tx, 21, actor, None, "TRK", 1, 2, breakdown(must))
    })
    .await
    .unwrap();
    assert_eq!(stage_and_version(&store).await.0, Stage::BreakdownProposed);
}

async fn propose(store: &Store, version: i64, wanted: Breakdown) -> Result<i64, StoreError> {
    write(store, move |tx, actor| {
        Ok(idea_planning::propose(tx, 30, actor, "TRK", 1, version, wanted)?.id)
    })
    .await
}

fn is_conflict<T>(result: &Result<T, StoreError>) -> bool {
    matches!(result, Err(StoreError::Rejected(Rejection::Conflict(_))))
}

fn is_invalid<T>(result: &Result<T, StoreError>) -> bool {
    matches!(result, Err(StoreError::Rejected(Rejection::Invalid(_))))
}

#[tokio::test]
async fn questions_wait_for_every_answer_and_notify_the_owner() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let must = seed(&store).await;
    assert!(is_conflict(&ask(&store, 2, &["Which format?"]).await));
    approve(&store).await;
    assert!(is_conflict(&ask(&store, 1, &["Which format?"]).await));
    assert!(is_invalid(&ask(&store, 2, &[]).await));
    // A refused question leaves the ones before it behind neither.
    assert!(is_invalid(&ask(&store, 2, &["Which format?", " "]).await));
    assert_eq!(stage_and_version(&store).await, (Stage::Approved, 2));

    let ids = ask(&store, 2, &["Which format?", "How often?"])
        .await
        .unwrap();
    assert_eq!(stage_and_version(&store).await, (Stage::NeedsAnswers, 4));
    assert!(is_conflict(&propose(&store, 4, breakdown(must)).await));
    let told = store
        .read(|c| {
            let owner: i64 = c.query_row(
                "SELECT id FROM user WHERE role = 'owner' ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )?;
            notifications::list(c, owner)
        })
        .await
        .unwrap();
    assert_eq!(told.len(), 1);
    assert_eq!(told[0].kind, "idea_questions");
    assert!(told[0].reason.as_deref().unwrap().contains("idea 1 of TRK"));

    answer(&store, ids[0]).await;
    assert_eq!(stage_and_version(&store).await.0, Stage::NeedsAnswers);
    answer(&store, ids[1]).await;
    assert_eq!(stage_and_version(&store).await, (Stage::Planning, 6));
    let kinds: Vec<String> = store
        .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
        .into_iter()
        .map(|e| e.kind)
        .collect();
    let count = |wanted: &str| kinds.iter().filter(|k| *k == wanted).count();
    assert_eq!(count("idea.questions_asked"), 1);
    assert_eq!(count("idea.answered"), 1);
}

#[tokio::test]
async fn a_proposal_is_stored_with_the_version_it_was_made_from() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = Store::open(&path).unwrap();
    let must = seed(&store).await;
    assert!(is_conflict(&propose(&store, 2, breakdown(must)).await));
    approve(&store).await;
    assert!(is_conflict(&propose(&store, 1, breakdown(must)).await));

    let mut unknown_task = breakdown(must);
    unknown_task.tasks[1].depends_on = vec!["gone".into()];
    let mut twice = breakdown(must);
    twice.tasks[1].key = "read".into();
    for wrong in [unknown_task, twice, breakdown(must + 100)] {
        assert!(is_invalid(&propose(&store, 2, wrong).await));
    }
    assert_eq!(stage_and_version(&store).await.0, Stage::Approved);

    let first = propose(&store, 2, breakdown(must)).await.unwrap();
    let mut changed = breakdown(must);
    changed.tasks[0].size = Size::Large;
    let second = propose(&store, 2, changed.clone()).await.unwrap();
    assert!(second > first);
    assert_eq!(
        stage_and_version(&store).await,
        (Stage::BreakdownProposed, 2)
    );
    store.close().await;

    let store = Store::open(&path).unwrap();
    let current = store
        .read(|c| idea_planning::current_proposal(c, "TRK", 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((current.id, current.idea_version), (second, 2));
    assert_eq!(current.breakdown, changed);
}

fn report(existing: &str) -> Report {
    Report {
        existing: existing.into(),
        feasibility: "Feasible with the current store".into(),
        dependencies: vec!["The card list".into()],
        alternatives: Vec::new(),
        risks: vec!["Large projects".into()],
        open_questions: Vec::new(),
        size: Size::Medium,
    }
}

async fn discover(
    store: &Store,
    role: Role,
    version: i64,
    wanted: Report,
) -> Result<Discovery, StoreError> {
    write(store, move |tx, actor| {
        let who = Principal {
            user_id: actor.user_id,
            role,
            scope: actor.scope,
        };
        idea_discovery::record(tx, 25, &who, None, "TRK", 1, version, wanted)
    })
    .await
}

#[tokio::test]
async fn a_discovery_report_is_written_once_per_version_and_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let store = Store::open(&path).unwrap();
    seed(&store).await;
    // A draft does not wait for planning.
    assert!(is_conflict(
        &discover(&store, Role::Owner, 2, report("None")).await
    ));
    approve(&store).await;
    let (_, version) = stage_and_version(&store).await;
    let refused = discover(&store, Role::Member, version, report("None")).await;
    assert!(
        matches!(refused, Err(StoreError::Rejected(Rejection::Forbidden(_)))),
        "{refused:?}"
    );
    assert!(is_conflict(
        &discover(&store, Role::Owner, version - 1, report("None")).await
    ));
    assert!(is_invalid(
        &discover(&store, Role::Owner, version, report("  ")).await
    ));
    let mut long = report("None");
    long.risks = vec!["A risk".into(); idea_discovery::MAX_ITEMS + 1];
    assert!(is_invalid(
        &discover(&store, Role::Owner, version, long).await
    ));

    let first = discover(&store, Role::Owner, version, report("The CSV import"))
        .await
        .unwrap();
    assert_eq!(first.idea_version, version);
    assert_eq!(first.report, report("The CSV import"));
    // Written once: a second report of the same version is refused.
    assert!(is_conflict(
        &discover(&store, Role::Owner, version, report("Something else")).await
    ));
    let filter = EventFilter {
        kind_prefix: Some("idea.discovery_recorded".into()),
        ..EventFilter::default()
    };
    let recorded = store
        .read(move |c| events::read_events(c, 0, Some(500), &filter))
        .await
        .unwrap();
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].payload["version"], version);
    assert_eq!(recorded[0].payload["size"], "medium");

    // An edit makes a new version, which gets its own report once approved
    // again; the old one is kept.
    write(&store, |tx, actor| {
        let patch = IdeaPatch {
            title: None,
            body: Some("Export every card, with labels".into()),
        };
        ideas::update_idea(tx, 26, actor, "TRK", 1, patch)
    })
    .await
    .unwrap();
    let (_, edited) = stage_and_version(&store).await;
    assert!(edited > version);
    assert!(is_conflict(
        &discover(&store, Role::Owner, edited, report("None")).await
    ));
    approve(&store).await;
    discover(&store, Role::Owner, edited, report("The first report's"))
        .await
        .unwrap();
    store.close().await;

    let store = Store::open(&path).unwrap();
    let all = store
        .read(|c| idea_discovery::list(c, "TRK", 1))
        .await
        .unwrap();
    let versions: Vec<i64> = all.iter().map(|d| d.idea_version).collect();
    assert_eq!(versions, [edited, version]);
    let current = store
        .read(|c| idea_discovery::current(c, "TRK", 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(current.report.existing, "The first report's");
}

#[tokio::test]
async fn a_proposal_flags_existing_cards_and_initiatives_it_repeats() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let must = seed(&store).await;
    write(&store, |tx, actor| {
        for title in ["task READ", "Write task results", "Login page"] {
            let new = NewIssue {
                title: title.into(),
                ..NewIssue::default()
            };
            issues::create_issue(tx, 13, actor, "TRK", new)?;
        }
        let new = NewInitiative {
            name: "export".into(),
            description: None,
            status: None,
            target_date: None,
        };
        initiatives::create_initiative(tx, 13, actor, "TRK", new)?;
        Ok(())
    })
    .await
    .unwrap();
    approve(&store).await;
    let (_, version) = stage_and_version(&store).await;
    propose(&store, version, breakdown(must)).await.unwrap();
    let current = proposal(&store).await;
    let found: Vec<(Option<&str>, DuplicateKind, &str, Match)> = current
        .duplicates
        .iter()
        .map(|d| (d.task.as_deref(), d.kind, d.target.as_str(), d.matched))
        .collect();
    assert_eq!(
        found,
        [
            (None, DuplicateKind::Initiative, "export", Match::SameTitle),
            (Some("read"), DuplicateKind::Card, "TRK-1", Match::SameTitle),
            (
                Some("write"),
                DuplicateKind::Card,
                "TRK-2",
                Match::SimilarTitle
            ),
        ]
    );
    assert_eq!(current.duplicates[2].shared, ["task", "write"]);
    assert_eq!(current.duplicates[1].state, "backlog");
}
