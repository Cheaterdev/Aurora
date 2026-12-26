//! The attention inbox: one test per source, each showing that the item
//! appears from existing state and leaves by every route that resolves it, and
//! the cost of the query on a large database.

use std::time::Instant;

use rusqlite::{Transaction, params};
use serde_json::json;

use crate::auth::{Principal, Role, Scope};
use crate::comments::{self, NewComment};
use crate::completion;
use crate::confirmation;
use crate::idea_delivery;
use crate::idea_planning::{self, Breakdown, Coverage, Size, Task};
use crate::ideas::{
    self, NewIdea, NewRequirement, RequirementKind, RequirementPatch, RequirementStatus, Stage,
    StageMove,
};
use crate::inbox::{self, Item, Kind, SubjectKind};
use crate::issues::{self, IssuePatch, MoveTarget, NewIssue};
use crate::projects::{self, StateType};
use crate::runs::{self, Outcome, RunStatus};
use crate::workflow_engine as engine;
use crate::workflows::{self, Draft};
use crate::{Store, StoreError};

mod triage;

const KEY: &str = "DEMO";

fn principal(user_id: i64, role: Role) -> Principal {
    Principal {
        user_id,
        role,
        scope: Scope::Write,
    }
}

fn target(column_id: i64) -> MoveTarget {
    serde_json::from_value(json!({ "column_id": column_id })).unwrap()
}

struct World {
    store: Store,
    _dir: tempfile::TempDir,
    owner: Principal,
    agent: Principal,
    agent_id: i64,
    project_id: i64,
    todo: i64,
    done: i64,
    canceled: i64,
    workflow_id: i64,
    hold_label: i64,
}

/// Project DEMO with an owner, the agent `bot`, an enabled workflow `build`
/// whose hold label is `hold`, and `cards` cards in Todo.
async fn world(cards: i64) -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let made = store
        .write(move |tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                     (1, 'olive', 'human', 'owner'),
                     (3, 'bot', 'agent', 'agent');",
            )?;
            let owner = principal(1, Role::Owner);
            let project = projects::create_project(tx, 1, &owner, KEY, "Demo", None)?;
            projects::create_issue_type(tx, 1, &owner, KEY, "Task")?;
            let columns = projects::list_columns(tx, KEY)?;
            let of = |state| columns.iter().find(|c| c.state_type == state).unwrap().id;
            let (todo, done, canceled) = (
                of(StateType::Unstarted),
                of(StateType::Completed),
                of(StateType::Canceled),
            );
            let agent = crate::agents::create_agent(
                tx,
                2,
                &owner,
                crate::agents::NewAgent {
                    user_id: Some(3),
                    command: "agent".into(),
                    projects: vec![KEY.into()],
                    ..Default::default()
                },
            )?;
            let hold = projects::create_label(tx, 2, &owner, KEY, "hold", "#000000")?;
            let definition = json!({
                "name": "build",
                "budget": {"max_runs_per_day": 5},
                "hold_label": hold.id,
                "nodes": [{"key": "build", "role": "Builder", "agent": "bot"}],
                "links": [{"key": "changed", "on": "issue.updated",
                           "action": {"kind": "start_node"}, "to": "build"}]
            });
            let workflow = workflows::create_workflow(tx, 3, &owner, KEY, Draft { definition })?;
            workflows::set_enabled(tx, 3, &owner, KEY, "build", true)?;
            for n in 1..=cards {
                let new: NewIssue =
                    serde_json::from_value(json!({"title": format!("card {n}")})).unwrap();
                let card = issues::create_issue(tx, 4, &owner, KEY, new)?;
                issues::move_issue(tx, 4, &owner, KEY, card.issue.number, target(todo))?;
            }
            Ok((
                project.project.id,
                todo,
                done,
                canceled,
                agent.id,
                workflow.id,
                hold.id,
            ))
        })
        .await
        .unwrap();
    let (project_id, todo, done, canceled, agent_id, workflow_id, hold_label) = made;
    World {
        _dir: dir,
        store,
        owner: principal(1, Role::Owner),
        agent: principal(3, Role::Agent),
        agent_id,
        project_id,
        todo,
        done,
        canceled,
        workflow_id,
        hold_label,
    }
}

impl World {
    async fn items(&self) -> Vec<Item> {
        self.store
            .read(|conn| inbox::items(conn, 1_000, None, None))
            .await
            .unwrap()
    }

    /// The kinds of the card's signals, or empty when it is not in the inbox.
    async fn card(&self, number: i64) -> Vec<Kind> {
        self.items()
            .await
            .into_iter()
            .find(|i| i.subject == SubjectKind::Card && i.number == number)
            .map(|i| i.signals.iter().map(|s| s.kind).collect())
            .unwrap_or_default()
    }

    async fn write<T: Send + 'static>(
        &self,
        f: impl FnOnce(&Transaction<'_>, &Principal, &Principal) -> Result<T, StoreError>
        + Send
        + 'static,
    ) -> T {
        let (owner, agent) = (self.owner, self.agent);
        self.store
            .write(move |tx| f(tx, &owner, &agent))
            .await
            .unwrap()
    }

    /// The card needs confirmation and the agent tried to complete it.
    async fn make_ready(&self, number: i64) {
        let done = self.done;
        self.write(move |tx, owner, agent| {
            confirmation::set_required(tx, 5, owner, KEY, number, true)?;
            completion::settle_move(
                tx,
                6,
                agent,
                KEY,
                number,
                target(done),
                None,
                Some("look at the page"),
            )?;
            Ok(())
        })
        .await;
    }

    /// A run of the agent on the card that ends with a question.
    async fn ask_person(&self, number: i64, at: i64) -> i64 {
        let agent_id = self.agent_id;
        self.write(move |tx, owner, _| {
            let created = runs::create_run(
                tx,
                at,
                Some(owner.user_id),
                runs::NewRun {
                    agent_id,
                    project: KEY.into(),
                    number,
                    reason: runs::RunReason::Manual,
                    trigger_event_id: None,
                    message: Some("go".into()),
                    template_source: None,
                    template_id: None,
                    edited: false,
                    boot_id: "boot".into(),
                    failed: None,
                    worktree_root: None,
                    base_branch: None,
                    comment_id: None,
                    limits: None,
                },
            )?;
            let mut outcome = Outcome::new(RunStatus::Succeeded);
            outcome.exit_code = Some(0);
            outcome.question = Some("Which colour?".into());
            runs::finish_run(tx, at + 1, None, created.run.id, outcome)?;
            Ok(created.run.id)
        })
        .await
    }

    /// A firing of `build` on the card: `state`, with a marker when `marker`.
    async fn firing(&self, number: i64, state: &'static str, marker: bool) -> i64 {
        let (project_id, workflow_id) = (self.project_id, self.workflow_id);
        self.write(move |tx, _, _| {
            tx.execute(
                "INSERT INTO workflow_firing
                     (workflow_id, workflow_name, workflow_version, link_key, project_id,
                      issue_id, first_event_id, latest_event_id, created, due, column_id,
                      body_json, state, reason, decided, marker)
                 SELECT ?1, 'build', 1, 'changed', ?2, i.id, 1, 1, 7, 7, i.column_id, '{}',
                        ?4, CASE WHEN ?5 THEN 'round limit of link \"changed\" reached (2)'
                                 ELSE '' END,
                        8, CASE WHEN ?5 THEN 'open' END
                 FROM issue i WHERE i.project_id = ?2 AND i.number = ?3",
                params![workflow_id, project_id, number, state, marker],
            )?;
            Ok(tx.last_insert_rowid())
        })
        .await
    }

    async fn set_labels(&self, number: i64, labels: Vec<i64>) {
        self.write(move |tx, owner, _| {
            let patch = IssuePatch {
                labels: Some(labels),
                ..Default::default()
            };
            issues::update_issue(tx, 9, owner, KEY, number, patch)?;
            Ok(())
        })
        .await;
    }

    /// Saves the workflow with `hold_label` changed.
    async fn edit_workflow(&self, hold_label: Option<i64>) {
        self.write(move |tx, owner, _| {
            let current = workflows::get_workflow(tx, owner, KEY, "build")?;
            let mut definition = serde_json::to_value(&current.definition)?;
            definition["hold_label"] = json!(hold_label);
            let edit = workflows::Edit {
                version: current.version,
                definition,
            };
            workflows::update_workflow(tx, 9, owner, KEY, "build", edit)?;
            Ok(())
        })
        .await;
    }

    async fn archive(&self, number: i64) {
        self.write(move |tx, owner, _| issues::archive_issue(tx, 9, owner, KEY, number))
            .await;
    }

    async fn move_to(&self, number: i64, column: i64) {
        self.write(move |tx, owner, _| {
            issues::move_issue(tx, 9, owner, KEY, number, target(column))
        })
        .await;
    }
}

#[tokio::test]
async fn a_card_ready_for_confirmation_waits_until_a_person_settles_it() {
    let w = world(4).await;
    assert!(w.items().await.is_empty());
    for n in 1..=4 {
        w.make_ready(n).await;
    }
    let items = w.items().await;
    assert_eq!(items.len(), 4);
    let first = &items[0];
    assert_eq!(first.kind, Kind::Confirmation);
    assert_eq!(first.subject, SubjectKind::Card);
    assert_eq!((first.project.as_str(), first.number), (KEY, 1));
    assert_eq!(first.label, "DEMO-1");
    assert_eq!(first.link, "/p/DEMO/1");
    assert_eq!(first.title, "card 1");
    assert_eq!((first.since, first.age_ms), (6, 994));
    assert_eq!(first.reason, "ready for confirmation: look at the page");
    assert!(first.blocks.contains("confirms"));

    // Confirm, Send back, a person completing it by hand, archiving.
    w.write(|tx, owner, _| confirmation::confirm(tx, 10, owner, KEY, 1, None))
        .await;
    assert!(w.card(1).await.is_empty());
    w.write(|tx, owner, _| confirmation::send_back(tx, 10, owner, KEY, 2, "not yet"))
        .await;
    assert!(w.card(2).await.is_empty());
    w.move_to(3, w.done).await;
    assert!(w.card(3).await.is_empty());
    w.archive(4).await;
    assert!(w.items().await.is_empty());
}

#[tokio::test]
async fn a_successful_run_that_left_files_uncommitted_waits_even_on_a_completed_card() {
    let w = world(5).await;
    let mut runs = Vec::new();
    for n in 1..=5 {
        runs.push(w.ask_person(n, 20).await);
    }
    // The same runs, ended well instead: 1 to 4 left two files, 5 nothing.
    let clean = runs[4];
    w.write(move |tx, _, _| {
        tx.execute(
            "UPDATE run SET outcome = 'success',
                 repo_evidence = json_object('uncommitted_count',
                                             CASE WHEN id = ?1 THEN 0 ELSE 2 END)",
            [clean],
        )?;
        Ok(())
    })
    .await;
    assert!(w.card(5).await.is_empty());

    w.move_to(1, w.done).await;
    let first = w.items().await.into_iter().find(|i| i.number == 1).unwrap();
    assert_eq!(first.kind, Kind::NeedsPerson);
    assert_eq!(first.signals[0].run_id, Some(runs[0]));
    assert!(first.reason.contains("left 2 file(s) uncommitted"));

    w.write(|tx, owner, _| {
        comments::add_comment(
            tx,
            30,
            owner,
            KEY,
            1,
            NewComment {
                body: "Not needed.".into(),
                parent: None,
            },
        )
    })
    .await;
    assert!(w.card(1).await.is_empty());

    w.move_to(2, w.canceled).await;
    assert!(w.card(2).await.is_empty());
    w.archive(3).await;
    assert!(w.card(3).await.is_empty());
    w.ask_person(4, 40).await;
    let again = w.items().await;
    assert_eq!(again.len(), 1);
    assert_eq!(again[0].signals.len(), 1, "the newer run supersedes");
}

#[tokio::test]
async fn a_run_that_needs_a_person_waits_until_answered_or_superseded() {
    let w = world(4).await;
    for n in 1..=4 {
        w.ask_person(n, 20).await;
    }
    let items = w.items().await;
    assert_eq!(items.len(), 4);
    let first = &items[0];
    assert_eq!(first.kind, Kind::NeedsPerson);
    assert_eq!(first.since, 21);
    assert!(first.signals[0].run_id.is_some());
    assert!(
        first
            .reason
            .starts_with("the run of bot ended needing a person"),
        "{}",
        first.reason
    );

    // The agent's own comment answers nothing.
    w.write(|tx, _, agent| {
        comments::add_comment(
            tx,
            30,
            agent,
            KEY,
            1,
            NewComment {
                body: "still waiting".into(),
                parent: None,
            },
        )
    })
    .await;
    assert_eq!(w.card(1).await, vec![Kind::NeedsPerson]);

    // A person's answer, a newer run, closing the card, archiving it.
    w.write(|tx, owner, _| {
        comments::add_comment(
            tx,
            30,
            owner,
            KEY,
            1,
            NewComment {
                body: "Blue.".into(),
                parent: None,
            },
        )
    })
    .await;
    assert!(w.card(1).await.is_empty());
    let agent_id = w.agent_id;
    w.write(move |tx, owner, _| {
        let created = runs::create_run(
            tx,
            40,
            Some(owner.user_id),
            runs::NewRun {
                agent_id,
                project: KEY.into(),
                number: 2,
                reason: runs::RunReason::Manual,
                trigger_event_id: None,
                message: Some("again".into()),
                template_source: None,
                template_id: None,
                edited: false,
                boot_id: "boot".into(),
                failed: None,
                worktree_root: None,
                base_branch: None,
                comment_id: None,
                limits: None,
            },
        )?;
        Ok(created.run.id)
    })
    .await;
    assert!(w.card(2).await.is_empty());
    w.move_to(3, w.canceled).await;
    assert!(w.card(3).await.is_empty());
    w.archive(4).await;
    assert!(w.items().await.is_empty());
}

impl World {
    /// A run of the agent on the card that is finished at `at + 1`.
    async fn end_run(&self, number: i64, at: i64, outcome: Outcome) -> i64 {
        let agent_id = self.agent_id;
        self.write(move |tx, owner, _| {
            let created = runs::create_run(
                tx,
                at,
                Some(owner.user_id),
                runs::NewRun {
                    agent_id,
                    project: KEY.into(),
                    number,
                    reason: runs::RunReason::Manual,
                    trigger_event_id: None,
                    message: Some("go".into()),
                    template_source: None,
                    template_id: None,
                    edited: false,
                    boot_id: "boot".into(),
                    failed: None,
                    worktree_root: None,
                    base_branch: None,
                    comment_id: None,
                    limits: None,
                },
            )?;
            let id = created.run.id;
            assert!(runs::finish_run(tx, at + 1, None, id, outcome.clone())?);
            // A repeat changes nothing and tells nobody twice.
            assert!(!runs::finish_run(tx, at + 2, None, id, outcome)?);
            Ok(id)
        })
        .await
    }

    /// The notifications about the run, by kind.
    async fn told(&self, run_id: i64) -> Vec<String> {
        self.store
            .read(move |c| {
                let mut stmt = c.prepare("SELECT kind FROM notification WHERE run_id = ?1")?;
                let rows = stmt.query_map([run_id], |r| r.get(0))?;
                Ok(rows.collect::<Result<_, _>>()?)
            })
            .await
            .unwrap()
    }
}

fn ended(status: RunStatus) -> Outcome {
    Outcome::new(status)
}

fn over_budget() -> Outcome {
    let mut outcome = Outcome::new(RunStatus::Canceled);
    outcome.budget_stop = Some(runs::BudgetStop {
        limit: runs::BudgetLimit::Cost,
        max: 1,
        observed: 2,
    });
    outcome
}

#[tokio::test]
async fn a_run_that_ended_badly_waits_and_is_told() {
    let w = world(4).await;
    let failed = w.end_run(1, 20, ended(RunStatus::Failed)).await;
    let interrupted = w.end_run(2, 20, ended(RunStatus::Interrupted)).await;
    let budget = w.end_run(3, 20, over_budget()).await;
    let canceled = w.end_run(4, 20, ended(RunStatus::Canceled)).await;

    for (number, run, kind, words) in [
        (1, failed, "failed", "the run of bot failed"),
        (2, interrupted, "interrupted", "was interrupted"),
        (3, budget, "stopped_by_budget", "stopped by a budget"),
    ] {
        let item = w.items().await.into_iter().find(|i| i.number == number);
        let item = item.unwrap();
        assert_eq!(item.kind, Kind::RunFailed);
        assert_eq!(item.signals[0].run_id, Some(run));
        assert!(item.reason.contains(words), "{}", item.reason);
        assert_eq!(w.told(run).await, vec![kind.to_string()]);
    }
    assert!(w.card(4).await.is_empty());
    assert!(w.told(canceled).await.is_empty());
}

#[tokio::test]
async fn a_run_that_ended_badly_leaves_by_a_newer_run_a_persons_move_or_dismissal() {
    let w = world(5).await;
    let mut ids = Vec::new();
    for n in 1..=5 {
        ids.push(w.end_run(n, 20, ended(RunStatus::Failed)).await);
    }

    // An agent's move and a person's comment settle nothing.
    let done = w.done;
    let todo = w.todo;
    let started = w
        .write(move |tx, _, agent| {
            let columns = projects::list_columns(tx, KEY)?;
            let started = columns
                .iter()
                .find(|c| c.state_type == StateType::Started)
                .unwrap()
                .id;
            issues::move_issue(tx, 30, agent, KEY, 1, target(started))?;
            Ok(started)
        })
        .await;
    w.write(|tx, owner, _| {
        let body = "Looking.".into();
        comments::add_comment(tx, 30, owner, KEY, 1, NewComment { body, parent: None })
    })
    .await;
    assert_eq!(w.card(1).await, vec![Kind::RunFailed]);

    assert_ne!(started, todo);
    w.write(move |tx, owner, _| issues::move_issue(tx, 31, owner, KEY, 1, target(todo)))
        .await;
    assert!(w.card(1).await.is_empty());

    w.end_run(2, 40, ended(RunStatus::Succeeded)).await;
    assert!(w.card(2).await.is_empty());

    let run = ids[2];
    for _ in 0..2 {
        w.write(move |tx, owner, _| crate::inbox_triage::dismiss_run(tx, 50, owner, KEY, 3, run))
            .await;
    }
    assert!(w.card(3).await.is_empty());
    let events: i64 = w
        .write(|tx, _, _| {
            Ok(tx.query_row(
                "SELECT COUNT(*) FROM event WHERE kind = 'run.dismissed'",
                [],
                |r| r.get(0),
            )?)
        })
        .await;
    assert_eq!(events, 1);

    w.move_to(4, done).await;
    assert!(w.card(4).await.is_empty());
    w.archive(5).await;
    assert!(w.items().await.is_empty());
}

#[tokio::test]
async fn a_link_waiting_for_confirmation_waits_until_confirmed_or_rejected() {
    let w = world(3).await;
    let confirmed = w.firing(1, "waiting", false).await;
    let rejected = w.firing(2, "waiting", false).await;
    w.firing(3, "waiting", false).await;
    let items = w.items().await;
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].kind, Kind::LinkConfirmation);
    assert_eq!(items[0].signals[0].firing_id, Some(confirmed));
    assert_eq!(items[0].since, 8);
    assert_eq!(
        items[0].reason,
        "workflow \"build\", link \"changed\" waits for confirmation"
    );

    w.write(move |tx, owner, _| engine::confirm(tx, 10, owner, KEY, confirmed))
        .await;
    assert!(w.card(1).await.is_empty());
    w.write(move |tx, owner, _| engine::reject(tx, 10, owner, KEY, rejected))
        .await;
    assert!(w.card(2).await.is_empty());
    w.archive(3).await;
    assert!(w.items().await.is_empty());
}

#[tokio::test]
async fn a_waiting_for_a_person_marker_waits_until_dismissed_or_the_workflow_changes() {
    let w = world(3).await;
    let dismissed = w.firing(1, "stopped_limit", true).await;
    w.firing(2, "stopped_limit", true).await;
    w.firing(3, "stopped_limit", true).await;
    let items = w.items().await;
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].kind, Kind::WorkflowLimit);
    assert_eq!(
        items[0].reason,
        "workflow \"build\" is waiting for a person: round limit of link \"changed\" reached (2)"
    );
    assert!(items[0].blocks.contains("does not follow link \"changed\""));

    w.write(move |tx, owner, _| engine::dismiss(tx, 10, owner, KEY, dismissed))
        .await;
    assert!(w.card(1).await.is_empty());
    w.move_to(3, w.done).await;
    assert!(w.card(3).await.is_empty());
    // A person changing the workflow takes down its markers.
    assert_eq!(w.card(2).await, vec![Kind::WorkflowLimit]);
    w.edit_workflow(None).await;
    assert!(w.items().await.is_empty());
}

#[tokio::test]
async fn a_held_card_waits_until_the_label_or_the_hold_goes() {
    let w = world(3).await;
    let hold = w.hold_label;
    for n in 1..=3 {
        w.set_labels(n, vec![hold]).await;
    }
    let items = w.items().await;
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].kind, Kind::Held);
    assert_eq!(items[0].since, 9);
    assert_eq!(
        items[0].reason,
        "the card carries the label \"hold\", which holds it"
    );
    assert!(
        items[0]
            .blocks
            .contains("workflow \"build\" ignores the card")
    );

    w.set_labels(1, Vec::new()).await;
    assert!(w.card(1).await.is_empty());
    assert_eq!(w.card(2).await, vec![Kind::Held]);

    // Turning the workflow off, then on again; then unsetting its hold label.
    w.write(|tx, owner, _| workflows::set_enabled(tx, 11, owner, KEY, "build", false))
        .await;
    assert!(w.items().await.is_empty());
    w.write(|tx, owner, _| workflows::set_enabled(tx, 12, owner, KEY, "build", true))
        .await;
    assert_eq!(w.items().await.len(), 2);
    w.edit_workflow(None).await;
    assert!(w.items().await.is_empty());
}

fn breakdown(requirement_id: i64) -> Breakdown {
    Breakdown {
        changes: Vec::new(),
        removals: Vec::new(),
        tasks: vec![Task {
            key: "one".into(),
            title: "Task one".into(),
            goal: "A goal".into(),
            done_when: "It works".into(),
            size: Size::Small,
            team: "olive".into(),
            depends_on: Vec::new(),
        }],
        coverage: vec![Coverage {
            requirement_id,
            tasks: vec!["one".into()],
        }],
    }
}

/// An approved idea with one must requirement: its number and requirement.
async fn approved_idea(w: &World, title: &'static str) -> (i64, i64) {
    w.write(move |tx, owner, _| {
        let idea = ideas::create_idea(
            tx,
            10,
            owner,
            KEY,
            NewIdea {
                title: title.into(),
                body: None,
            },
        )?;
        let number = idea.idea.number;
        let must = ideas::add_requirement(
            tx,
            11,
            owner,
            KEY,
            number,
            NewRequirement {
                text: "Does the thing".into(),
                kind: RequirementKind::Must,
                status: None,
            },
        )?;
        let wanted = StageMove {
            stage: Stage::Approved,
            version: None,
        };
        ideas::move_stage(tx, 12, owner, KEY, number, wanted)?;
        Ok((number, must.id))
    })
    .await
}

async fn idea_version(w: &World, number: i64) -> i64 {
    w.store
        .read(move |c| ideas::get_idea(c, KEY, number))
        .await
        .unwrap()
        .idea
        .version
}

async fn drop_idea(w: &World, number: i64) {
    w.write(move |tx, owner, _| {
        let wanted = StageMove {
            stage: Stage::Dropped,
            version: None,
        };
        ideas::move_stage(tx, 50, owner, KEY, number, wanted)
    })
    .await;
}

#[tokio::test]
async fn idea_questions_wait_until_every_one_is_answered() {
    let w = world(0).await;
    let (answered, _) = approved_idea(&w, "Export").await;
    let (dropped, _) = approved_idea(&w, "Import").await;
    let mut questions = Vec::new();
    for number in [answered, dropped] {
        let version = idea_version(&w, number).await;
        let asked = w
            .write(move |tx, owner, _| {
                let asked = vec!["Which format?".to_string(), "How often?".to_string()];
                idea_planning::ask(tx, 20, owner, KEY, number, version, &asked)
            })
            .await;
        questions.push(
            asked
                .requirements
                .iter()
                .filter(|r| r.kind == RequirementKind::Question)
                .map(|r| r.id)
                .collect::<Vec<_>>(),
        );
    }
    let items = w.items().await;
    assert_eq!(items.len(), 2);
    let first = &items[0];
    assert_eq!(first.kind, Kind::IdeaQuestions);
    assert_eq!(first.subject, SubjectKind::Idea);
    assert_eq!(first.label, "DEMO idea 1");
    assert_eq!(first.link, "/p/DEMO/ideas/1");
    assert_eq!(first.reason, "2 open question(s) about the idea");
    assert_eq!(first.since, 20);

    let answer = |id: i64| {
        move |tx: &Transaction<'_>, owner: &Principal, _: &Principal| {
            let patch = RequirementPatch {
                text: Some("Answered.".into()),
                status: Some(RequirementStatus::Answered),
                ..RequirementPatch::default()
            };
            ideas::update_requirement(tx, 30, owner, KEY, answered, id, patch)
        }
    };
    w.write(answer(questions[0][0])).await;
    let items = w.items().await;
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].reason, "1 open question(s) about the idea");
    w.write(answer(questions[0][1])).await;
    assert_eq!(w.items().await.len(), 1);
    drop_idea(&w, dropped).await;
    assert!(w.items().await.is_empty());
}

#[tokio::test]
async fn a_proposed_breakdown_waits_until_accepted_refused_or_dropped() {
    let w = world(0).await;
    let mut proposals = Vec::new();
    for title in ["Export", "Import", "Sync"] {
        let (number, must) = approved_idea(&w, title).await;
        let version = idea_version(&w, number).await;
        let proposal = w
            .write(move |tx, owner, _| {
                idea_planning::propose(tx, 30, owner, KEY, number, version, breakdown(must))
            })
            .await;
        proposals.push((number, proposal.id));
    }
    let items = w.items().await;
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].kind, Kind::IdeaBreakdown);
    assert_eq!(items[0].since, 30);

    let (accepted, accepted_id) = proposals[0];
    w.write(move |tx, owner, _| idea_delivery::accept(tx, 40, owner, KEY, accepted, accepted_id))
        .await;
    assert_eq!(w.items().await.len(), 2);
    let (refused, refused_id) = proposals[1];
    w.write(move |tx, owner, _| {
        idea_planning::refuse(tx, 40, owner, KEY, refused, refused_id, "too small")
    })
    .await;
    assert_eq!(w.items().await.len(), 1);
    drop_idea(&w, proposals[2].0).await;
    assert!(w.items().await.is_empty());
}

#[tokio::test]
async fn signals_about_one_card_collapse_into_one_item() {
    let w = world(2).await;
    w.set_labels(1, vec![w.hold_label]).await;
    w.firing(1, "stopped_limit", true).await;
    w.firing(1, "waiting", false).await;
    w.ask_person(1, 20).await;
    w.make_ready(1).await;
    w.ask_person(2, 30).await;

    let items = w.items().await;
    assert_eq!(items.len(), 2);
    let card = &items[0];
    assert_eq!(card.number, 1);
    assert_eq!(card.kind, Kind::Confirmation);
    assert_eq!(card.reason, "ready for confirmation: look at the page");
    let kinds: Vec<Kind> = card.signals.iter().map(|s| s.kind).collect();
    assert_eq!(
        kinds,
        vec![
            Kind::Confirmation,
            Kind::NeedsPerson,
            Kind::LinkConfirmation,
            Kind::WorkflowLimit,
            Kind::Held,
        ]
    );
    // The oldest signal (the confirmation, at 6) gives the age.
    assert_eq!(card.since, 6);
    assert_eq!(items[1].number, 2);

    // Archiving the card takes every signal with it.
    w.archive(1).await;
    assert_eq!(w.items().await.len(), 1);
}

#[tokio::test]
async fn ranking_puts_the_most_blocked_work_first_then_age_and_count_matches() {
    let w = world(5).await;
    w.ask_person(1, 20).await;
    w.ask_person(2, 30).await;
    w.ask_person(3, 40).await;
    w.make_ready(3).await;
    // 3 blocks 4, which blocks 5; 2 blocks 5.
    w.write(|tx, owner, _| {
        for (from, to) in [(3, 4), (4, 5), (2, 5)] {
            crate::links::add_link(tx, 9, owner, KEY, from, to, crate::links::LinkKind::Blocks)?;
        }
        Ok(())
    })
    .await;
    let ranked = || async {
        w.store
            .read(|conn| inbox::ranked(conn, 1_000, None, None))
            .await
            .unwrap()
            .into_iter()
            .map(|r| (r.item.number, r.blocked_cards))
            .collect::<Vec<_>>()
    };
    assert_eq!(ranked().await, vec![(3, 2), (2, 1), (1, 0)]);
    let count = w
        .store
        .read(|c| inbox::count(c, 1_000, None))
        .await
        .unwrap();
    assert_eq!(count, 3, "card 3's two signals count once");

    // A finished card ends the chain: card 5 no longer waits on card 3.
    w.move_to(4, w.done).await;
    // Then the oldest: card 3's age is its confirmation's, the oldest of all.
    assert_eq!(ranked().await, vec![(2, 1), (3, 0), (1, 0)]);
    w.move_to(5, w.done).await;
    assert_eq!(ranked().await, vec![(3, 0), (1, 0), (2, 0)]);
}

#[tokio::test]
async fn only_allowed_projects_are_listed() {
    let w = world(1).await;
    w.make_ready(1).await;
    let listed = |allowed: Option<Vec<String>>| {
        w.store
            .read(move |conn| Ok(inbox::items(conn, 1_000, allowed.as_deref(), None)?.len()))
    };
    assert_eq!(listed(None).await.unwrap(), 1);
    assert_eq!(listed(Some(vec![KEY.into()])).await.unwrap(), 1);
    assert_eq!(listed(Some(vec!["OTHER".into()])).await.unwrap(), 0);
    assert_eq!(listed(Some(Vec::new())).await.unwrap(), 0);
}

/// Inserts `cards` cards, a finished run on each, a needs-person run on every
/// tenth, a resolved marker on every fifth, plus their comments and events.
fn seed_large(tx: &Transaction<'_>, w: (i64, i64, i64), cards: i64) -> Result<(), StoreError> {
    let (project_id, todo, agent_id) = w;
    tx.execute(
        "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n WHERE x < ?3)
         INSERT INTO issue (project_id, number, type_id, column_id, title, position, created,
                            updated)
         SELECT ?1, 1000 + x, (SELECT id FROM issue_type WHERE project_id = ?1), ?2,
                'seeded ' || x, x, x, x
         FROM n",
        params![project_id, todo, cards],
    )?;
    tx.execute(
        "INSERT INTO run (agent_id, issue_id, project_id, reason, status, boot_id, message,
                          created, finished, outcome)
         SELECT ?1, i.id, ?2, 'manual', 'succeeded', 'boot', 'go', i.created, i.created + 1,
                CASE WHEN i.number % 10 = 0 THEN 'needs_person' ELSE 'success' END
         FROM issue i WHERE i.project_id = ?2 AND i.number > 1000",
        params![agent_id, project_id],
    )?;
    tx.execute(
        "INSERT INTO comment (issue_id, author_id, body, created)
         SELECT i.id, CASE WHEN i.number % 20 = 0 THEN 1 ELSE 3 END, 'seeded', i.created + 2
         FROM issue i WHERE i.project_id = ?1 AND i.number > 1000",
        [project_id],
    )?;
    tx.execute(
        "INSERT INTO workflow_firing
             (workflow_id, workflow_name, workflow_version, link_key, project_id, issue_id,
              first_event_id, latest_event_id, created, due, column_id, body_json, state,
              marker)
         SELECT w.id, 'build', 1, 'changed', ?1, i.id, 1, 1, i.created, i.created, ?2, '{}',
                CASE WHEN i.number % 50 = 0 THEN 'waiting' ELSE 'fired' END,
                CASE WHEN i.number % 5 = 0 THEN 'resolved' END
         FROM issue i, workflow w WHERE i.project_id = ?1 AND i.number > 1000",
        params![project_id, todo],
    )?;
    tx.execute(
        "INSERT INTO event (time, actor_id, project_id, entity_kind, entity_id, kind,
                            payload_json)
         SELECT i.created, 1, ?1, 'issue', i.id, 'issue.created', '{}'
         FROM issue i WHERE i.project_id = ?1 AND i.number > 1000",
        [project_id],
    )?;
    Ok(())
}

#[tokio::test]
async fn the_query_stays_cheap_and_indexed_on_a_large_board() {
    const CARDS: i64 = 20_000;
    let w = world(0).await;
    let seed = (w.project_id, w.todo, w.agent_id);
    w.store
        .write(move |tx| seed_large(tx, seed, CARDS))
        .await
        .unwrap();

    // Every source starts from an index on its own state: no table that grows
    // with the board is scanned whole.
    let plan: Vec<String> = w
        .store
        .read(|conn| {
            let mut stmt = conn.prepare(&format!(
                "EXPLAIN QUERY PLAN SELECT * FROM ({}) s",
                inbox::signals_sql()
            ))?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(3))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .unwrap();
    for line in &plan {
        for table in [
            "issue ",
            "run ",
            "comment ",
            "event ",
            "workflow_firing ",
            "idea ",
            "issue_confirmation ",
            "issue_label ",
        ] {
            let scanned =
                line.starts_with(&format!("SCAN {}", table.trim_end())) && !line.contains("USING");
            assert!(!scanned, "full scan of {table}: {plan:#?}");
        }
    }

    for index in ["run_left_uncommitted", "run_ended_badly"] {
        assert!(plan.iter().any(|line| line.contains(index)), "{plan:#?}");
    }

    let started = Instant::now();
    let items = w
        .store
        .read(|conn| inbox::items(conn, 1_000_000, None, None))
        .await
        .unwrap();
    let took = started.elapsed();
    // Needs-person runs on every tenth card, less the ones a person answered
    // (every twentieth); links wait on every fiftieth, which adds the answered
    // ones among them (every hundredth).
    assert_eq!(items.len() as i64, CARDS / 10 - CARDS / 20 + CARDS / 100);
    eprintln!(
        "inbox over {CARDS} cards: {} items in {took:?}",
        items.len()
    );
    assert!(took.as_millis() < 2_000, "the inbox took {took:?}");
}
