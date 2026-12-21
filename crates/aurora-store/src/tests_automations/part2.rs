//! Automations, second half: starting agents, run events as triggers, the dry
//! run, and agents that manage rules.

use serde_json::{Value, json};

use super::*;
use crate::agents::{self, AgentPatch, NewAgent};
use crate::automations::{RunStarter, StartAgent, TestRequest};
use crate::contexts::Pick;
use crate::runs::{
    self, Created, LimitHit, Limits as RunLimits, NewRun, Outcome, RunReason, RunStatus,
};

/// What the server's runner does for `start_agent`, reduced to the store call.
struct Starter;

impl RunStarter for Starter {
    fn start(
        &self,
        tx: &rusqlite::Transaction<'_>,
        now: i64,
        request: &StartAgent<'_>,
    ) -> Result<Created, StoreError> {
        runs::create_run_choosing(
            tx,
            now,
            Some(request.actor),
            NewRun {
                agent_id: request.agent_id,
                project: request.project.to_string(),
                number: request.number,
                reason: RunReason::Manual,
                trigger_event_id: Some(request.trigger_event_id),
                message: Some("go".into()),
                template_source: None,
                template_id: None,
                edited: false,
                boot_id: "b".into(),
                failed: None,
                worktree_root: None,
                base_branch: None,
                comment_id: None,
                limits: Some(RunLimits::default()),
            },
            &request
                .context_name
                .map_or(Pick::Auto, |name| Pick::Name(name.to_string())),
        )
    }
}

/// The consumer, with agents it can start, until it has caught up. Returns the
/// runs it created.
pub(super) async fn pump_runs(w: &World, limits: Limits, now: i64) -> Vec<Created> {
    let mut all = Vec::new();
    for _ in 0..200 {
        let (more, mut started) = w
            .store
            .write(move |tx| automations::step_with(tx, now, limits, &Starter))
            .await
            .unwrap();
        all.append(&mut started);
        if !more {
            return all;
        }
    }
    panic!("the consumer does not settle");
}

/// An agent registered for `projects`; returns its registry id and user id.
pub(super) async fn agent(w: &World, name: &str, projects: &[&str], manage: bool) -> (i64, i64) {
    let name = name.to_string();
    let projects: Vec<String> = projects.iter().map(ToString::to_string).collect();
    w.store
        .write(move |tx| {
            agents::create_agent(
                tx,
                5,
                &owner(),
                NewAgent {
                    name: Some(name),
                    command: "x".into(),
                    projects,
                    manage_automations: Some(manage),
                    max_concurrent: Some(1),
                    ..NewAgent::default()
                },
            )
            .map(|a| (a.id, a.user_id))
        })
        .await
        .unwrap()
}

fn agent_principal(user_id: i64) -> Principal {
    Principal {
        user_id,
        role: Role::Agent,
        scope: Scope::Write,
    }
}

async fn finish(w: &World, run: i64, outcome: Outcome) {
    w.store
        .write(move |tx| runs::finish_run(tx, 500, None, run, outcome))
        .await
        .unwrap();
}

async fn context_name_of(w: &World, run: i64) -> Option<String> {
    w.store
        .read(move |c| {
            Ok(c.query_row(
                "SELECT x.name FROM run r JOIN agent_context x ON x.id = r.context_id
                 WHERE r.id = ?1",
                [run],
                |r| r.get::<_, String>(0),
            )
            .ok())
        })
        .await
        .unwrap()
}

fn start(agent: &str, context: Option<&str>) -> Value {
    match context {
        Some(name) => json!({"kind": "start_agent", "agent": agent, "context": name}),
        None => json!({"kind": "start_agent", "agent": agent}),
    }
}

pub(super) fn invalid(r: Rejection) -> String {
    match r {
        Rejection::Invalid(why) => why,
        other => panic!("expected invalid, got {other:?}"),
    }
}

// ---- start_agent ----

#[tokio::test]
async fn start_agent_is_checked_when_the_rule_is_saved() {
    let w = world().await;
    agent(&w, "builder", &["TRK"], false).await;
    agent(&w, "elsewhere", &[], false).await;
    let case = |action: Value| rule("s", "issue.moved", json!({}), vec![action]);
    let why = invalid(add_rule_err(&w, case(start("nobody", None))).await);
    assert!(why.contains("not a registered agent"), "{why}");
    let why = invalid(add_rule_err(&w, case(start("elsewhere", None))).await);
    assert!(why.contains("not registered for project TRK"), "{why}");
    let why = invalid(add_rule_err(&w, case(start("builder", Some("  ")))).await);
    assert!(why.contains("context name"), "{why}");
    let why = invalid(
        add_rule_err(
            &w,
            case(json!({"kind": "start_agent", "agent": "builder", "model": "x"})),
        )
        .await,
    );
    assert!(why.contains("action 1"), "{why}");
    let saved = add_rule(&w, case(start("builder", Some("review")))).await;
    assert_eq!(
        saved.actions,
        [automations::Action::StartAgent {
            agent: "builder".into(),
            context: Some("review".into()),
        }]
    );
    checks_green(&w.store).await;
}

#[tokio::test]
async fn start_agent_starts_the_run_with_the_named_context_and_respects_the_queue() {
    let w = world().await;
    agent(&w, "builder", &["TRK"], false).await;
    add_rule(
        &w,
        rule(
            "go",
            "issue.moved",
            json!({"field": "to_column_id", "op": "eq", "value": w.progress}),
            vec![start("builder", Some("review"))],
        ),
    )
    .await;
    let (one, two) = (new_issue(&w, "one").await, new_issue(&w, "two").await);
    move_to(&w, one, w.progress).await;
    move_to(&w, two, w.progress).await;
    let started = pump_runs(&w, Limits::default(), 100).await;
    assert_eq!(started.len(), 2);
    assert_eq!(started[0].run.status, RunStatus::Starting);
    assert!(started[0].key.is_some());
    assert_eq!(
        context_name_of(&w, started[0].run.id).await.as_deref(),
        Some("review")
    );
    // The agent runs one at a time: the second waits in the queue.
    assert_eq!(started[1].run.status, RunStatus::Queued);
    let log = firings(&w).await;
    assert_eq!(
        log.iter().map(|f| f.outcome.as_str()).collect::<Vec<_>>(),
        ["fired", "fired"]
    );
    // The run was started on behalf of the automation user, by the event.
    let by: String = w
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT u.name FROM run r JOIN user u ON u.id = r.created_by ORDER BY r.id LIMIT 1",
                [],
                |r| r.get(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(by, "automation");
    // Nothing is started twice.
    assert!(pump_runs(&w, Limits::default(), 101).await.is_empty());
    checks_green(&w.store).await;
}

#[tokio::test]
async fn start_agent_is_refused_and_logged_when_the_issue_already_has_a_run() {
    let w = world().await;
    agent(&w, "builder", &["TRK"], false).await;
    add_rule(
        &w,
        rule(
            "go",
            "issue.moved",
            json!({"field": "to_column_id", "op": "eq", "value": w.progress}),
            vec![
                json!({"kind": "comment", "text": "starting"}),
                start("builder", None),
            ],
        ),
    )
    .await;
    let n = new_issue(&w, "one").await;
    move_to(&w, n, w.progress).await;
    move_to(&w, n, w.todo).await;
    move_to(&w, n, w.progress).await;
    let started = pump_runs(&w, Limits::default(), 100).await;
    assert_eq!(started.len(), 1);
    let log = firings(&w).await;
    assert_eq!(
        log.iter().map(|f| f.outcome.as_str()).collect::<Vec<_>>(),
        ["fired", "refused"]
    );
    assert!(log[1].reason.contains("active run"), "{}", log[1].reason);
    // The comment of the refused firing was rolled back with it.
    assert_eq!(comments_of(&w, n).await.len(), 1);
    checks_green(&w.store).await;
}

#[tokio::test]
async fn without_a_runner_start_agent_is_refused_and_the_consumer_goes_on() {
    let w = world().await;
    agent(&w, "builder", &["TRK"], false).await;
    add_rule(
        &w,
        rule(
            "go",
            "issue.created",
            json!({}),
            vec![start("builder", None)],
        ),
    )
    .await;
    new_issue(&w, "one").await;
    pump(&w, Limits::default(), 100).await;
    let log = firings(&w).await;
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].outcome, "refused");
    assert!(log[0].reason.contains("cannot start agents"));
}

// ---- run events ----

#[tokio::test]
async fn a_rule_on_run_finished_sees_the_agent_and_the_outcome() {
    let w = world().await;
    agent(&w, "builder", &["TRK"], false).await;
    agent(&w, "other", &["TRK"], false).await;
    add_rule(
        &w,
        rule(
            "failed-note",
            "run.finished",
            json!({"all": [
                {"field": "run_agent", "op": "eq", "value": "builder"},
                {"field": "run_outcome", "op": "in", "value": ["failed", "interrupted"]},
            ]}),
            vec![
                json!({"kind": "comment", "text": "{issue}: the run did not finish well"}),
                json!({"kind": "add_label", "label_id": w.label}),
            ],
        ),
    )
    .await;
    add_rule(
        &w,
        rule(
            "paused",
            "run.limit_hit",
            json!({"field": "payload.reset_at", "op": "eq", "value": 777}),
            vec![json!({"kind": "comment", "text": "limit reached, back at 777"})],
        ),
    )
    .await;
    let a = new_issue(&w, "a").await;
    let b = new_issue(&w, "b").await;
    let c = new_issue(&w, "c").await;
    let d = new_issue(&w, "d").await;
    // Put the runs on four issues, each with a different agent or outcome.
    // The runs are created straight away, without the queue: no limits.
    let mut ids = Vec::new();
    for (number, agent_name) in [(a, "builder"), (b, "builder"), (c, "other"), (d, "builder")] {
        let agent_id: i64 = w
            .store
            .read(move |c| {
                Ok(c.query_row(
                    "SELECT a.id FROM agent a JOIN user u ON u.id = a.user_id WHERE u.name = ?1",
                    [agent_name],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        let created = w
            .store
            .write(move |tx| {
                runs::create_run(
                    tx,
                    50,
                    None,
                    NewRun {
                        agent_id,
                        project: "TRK".into(),
                        number,
                        reason: RunReason::Manual,
                        trigger_event_id: None,
                        message: Some("go".into()),
                        template_source: None,
                        template_id: None,
                        edited: false,
                        boot_id: "b".into(),
                        failed: None,
                        worktree_root: None,
                        base_branch: None,
                        comment_id: None,
                        limits: None,
                    },
                )
            })
            .await
            .unwrap();
        ids.push(created.run.id);
    }
    finish(&w, ids[0], Outcome::new(RunStatus::Failed).error("boom")).await;
    finish(&w, ids[1], Outcome::new(RunStatus::Succeeded)).await;
    finish(&w, ids[2], Outcome::new(RunStatus::Failed).error("boom")).await;
    let mut limited = Outcome::new(RunStatus::Canceled).error("usage limit");
    limited.limit_hit = Some(LimitHit {
        reset_at: Some(777),
    });
    finish(&w, ids[3], limited).await;
    pump(&w, Limits::default(), 600).await;
    // Only the builder's failed run matched; the issue is the run's issue.
    assert_eq!(
        comments_of(&w, a).await,
        ["TRK-1: the run did not finish well"]
    );
    assert_eq!(issue_of(&w, a).await.issue.labels, [w.label]);
    assert!(comments_of(&w, b).await.is_empty(), "it succeeded");
    assert!(comments_of(&w, c).await.is_empty(), "another agent");
    assert_eq!(comments_of(&w, d).await, ["limit reached, back at 777"]);
    let log = firings(&w).await;
    assert_eq!(log.len(), 2);
    assert!(log.iter().all(|f| f.outcome == "fired"));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn a_rule_on_a_run_event_cannot_start_runs_without_a_condition() {
    let w = world().await;
    agent(&w, "builder", &["TRK"], false).await;
    let why = invalid(
        add_rule_err(
            &w,
            rule(
                "forever",
                "run.finished",
                json!({}),
                vec![start("builder", None)],
            ),
        )
        .await,
    );
    assert!(why.contains("every time a run ends"), "{why}");
    add_rule(
        &w,
        rule(
            "once",
            "run.finished",
            json!({"field": "run_outcome", "op": "eq", "value": "failed"}),
            vec![start("builder", None)],
        ),
    )
    .await;
}

#[tokio::test]
async fn a_rule_that_restarts_its_own_runs_is_stopped_by_the_chain() {
    let w = world().await;
    agent(&w, "builder", &["TRK"], false).await;
    add_rule(
        &w,
        rule(
            "begin",
            "issue.moved",
            json!({"field": "to_column_id", "op": "eq", "value": w.progress}),
            vec![start("builder", None)],
        ),
    )
    .await;
    add_rule(
        &w,
        rule(
            "again",
            "run.finished",
            json!({"field": "run_outcome", "op": "eq", "value": "succeeded"}),
            vec![start("builder", None)],
        ),
    )
    .await;
    let n = new_issue(&w, "one").await;
    move_to(&w, n, w.progress).await;
    let first = pump_runs(&w, Limits::default(), 100).await;
    assert_eq!(first.len(), 1);
    // The run ends long after the firing; its end still belongs to the chain.
    finish(&w, first[0].run.id, Outcome::new(RunStatus::Succeeded)).await;
    let second = pump_runs(&w, Limits::default(), 200).await;
    assert_eq!(second.len(), 1, "the second rule starts one more run");
    finish(&w, second[0].run.id, Outcome::new(RunStatus::Succeeded)).await;
    let third = pump_runs(&w, Limits::default(), 300).await;
    assert!(third.is_empty(), "the chain contains the rule already");
    let log = firings(&w).await;
    let outcomes: Vec<(&str, &str)> = log
        .iter()
        .map(|f| (f.rule_name.as_str(), f.outcome.as_str()))
        .collect();
    assert_eq!(
        outcomes,
        [("begin", "fired"), ("again", "fired"), ("again", "refused")]
    );
    assert!(log[2].reason.contains("loop"), "{}", log[2].reason);
    checks_green(&w.store).await;
}

// ---- the dry run ----

async fn event_of(w: &World, kind: &'static str) -> i64 {
    all_events(&w.store)
        .await
        .into_iter()
        .rev()
        .find(|e| e.kind == kind)
        .map(|e| e.id)
        .unwrap()
}

async fn test_it(w: &World, request: TestRequest) -> Result<automations::TestResult, Rejection> {
    w.store
        .read(move |c| automations::test_rule(c, "TRK", request))
        .await
        .map_err(rejection)
}

#[tokio::test]
async fn the_dry_run_says_what_would_happen_and_changes_nothing() {
    let w = world().await;
    let n = new_issue(&w, "ship it").await;
    move_to(&w, n, w.done).await;
    let event = event_of(&w, "issue.moved").await;
    let the_rule = || {
        rule(
            "done-note",
            "issue.moved",
            json!({"field": "to_state_type", "op": "eq", "value": "completed"}),
            vec![
                json!({"kind": "comment", "text": "{issue} \"{title}\" done ({rule}, by {actor})"}),
                json!({"kind": "add_label", "label_id": w.label}),
            ],
        )
    };
    let events_before = all_events(&w.store).await.len();
    let on_event = test_it(
        &w,
        TestRequest {
            rule: Some(the_rule()),
            rule_id: None,
            event_id: Some(event),
            issue: None,
        },
    )
    .await
    .unwrap();
    assert!(on_event.trigger_matches && on_event.matches);
    assert_eq!(on_event.actions.len(), 2);
    assert_eq!(
        on_event.actions[0]["rendered"],
        "TRK-1 \"ship it\" done (done-note, by test actor)"
    );
    // A condition that does not hold: no actions.
    let mut other = the_rule();
    other.condition = Some(json!({"field": "to_state_type", "op": "eq", "value": "started"}));
    let no = test_it(
        &w,
        TestRequest {
            rule: Some(other),
            rule_id: None,
            event_id: Some(event),
            issue: None,
        },
    )
    .await
    .unwrap();
    assert!(no.trigger_matches && !no.matches && no.actions.is_empty());
    assert!(no.notes[0].contains("condition"));
    // The event is of another kind than the trigger.
    let mut created = the_rule();
    created.trigger = Trigger {
        event: "issue.created".into(),
    };
    let wrong = test_it(
        &w,
        TestRequest {
            rule: Some(created),
            rule_id: None,
            event_id: Some(event),
            issue: None,
        },
    )
    .await
    .unwrap();
    assert!(!wrong.trigger_matches && !wrong.matches);
    // A saved rule against a sample issue: the issue as it is now.
    let saved = add_rule(&w, the_rule()).await;
    let sample = test_it(
        &w,
        TestRequest {
            rule: None,
            rule_id: Some(saved.id),
            event_id: None,
            issue: Some(n),
        },
    )
    .await
    .unwrap();
    assert!(
        !sample.matches,
        "a sample has no move, so the move fields are false"
    );
    let by_state = test_it(
        &w,
        TestRequest {
            rule: Some(rule(
                "x",
                "issue.moved",
                json!({"field": "state_type", "op": "eq", "value": "completed"}),
                vec![json!({"kind": "comment", "text": "hi"})],
            )),
            rule_id: None,
            event_id: None,
            issue: Some(n),
        },
    )
    .await
    .unwrap();
    assert!(by_state.matches);
    // Bad requests say what is wrong.
    let both = TestRequest {
        rule: Some(the_rule()),
        rule_id: Some(saved.id),
        event_id: Some(event),
        issue: None,
    };
    assert!(invalid(test_it(&w, both).await.unwrap_err()).contains("exactly one"));
    let neither = TestRequest {
        rule: Some(the_rule()),
        rule_id: None,
        event_id: None,
        issue: None,
    };
    assert!(invalid(test_it(&w, neither).await.unwrap_err()).contains("exactly one"));
    let missing = TestRequest {
        rule: Some(the_rule()),
        rule_id: None,
        event_id: Some(9_999_999),
        issue: None,
    };
    assert!(matches!(
        test_it(&w, missing).await.unwrap_err(),
        Rejection::NotFound(_)
    ));
    let broken = TestRequest {
        rule: Some(rule(
            "b",
            "issue.moved",
            json!({"all": 3}),
            vec![json!({"kind": "comment", "text": "x"})],
        )),
        rule_id: None,
        event_id: Some(event),
        issue: None,
    };
    assert!(invalid(test_it(&w, broken).await.unwrap_err()).contains("condition"));
    // Nothing was written: no event beyond the saved rule's, no firing, no comment.
    assert_eq!(all_events(&w.store).await.len(), events_before + 1);
    assert!(firings(&w).await.is_empty());
    assert!(comments_of(&w, n).await.is_empty());
    assert!(issue_of(&w, n).await.issue.labels.is_empty());
    checks_green(&w.store).await;
}

// ---- agents that manage rules ----

#[tokio::test]
async fn an_agent_manages_rules_only_with_the_flag_and_only_for_its_projects() {
    let w = world().await;
    w.store
        .write(|tx| projects::create_project(tx, 6, "OTH", "Other", None).map(|_| ()))
        .await
        .unwrap();
    let (_, trusted) = agent(&w, "trusted", &["TRK"], true).await;
    let (plain_id, plain) = agent(&w, "plain", &["TRK"], false).await;
    let mk = |name: &str| {
        rule(
            name,
            "issue.created",
            json!({}),
            vec![json!({"kind": "comment", "text": "hi"})],
        )
    };
    let denied = |who: i64, key: &'static str, name: &'static str| {
        let new = mk(name);
        let store = w.store.clone();
        async move {
            rejection(
                store
                    .write(move |tx| {
                        automations::create_rule(tx, 10, &agent_principal(who), key, new)
                    })
                    .await
                    .unwrap_err(),
            )
        }
    };
    // Without the flag, and with the flag for a project that is not its own.
    assert!(matches!(
        denied(plain, "TRK", "a").await,
        Rejection::Forbidden(_)
    ));
    let why = match denied(trusted, "OTH", "b").await {
        Rejection::Forbidden(why) => why,
        other => panic!("{other:?}"),
    };
    assert!(why.contains("manage_automations"), "{why}");
    // With both, it may create, update, turn off and delete.
    let new = mk("c");
    let made = w
        .store
        .write(move |tx| automations::create_rule(tx, 10, &agent_principal(trusted), "TRK", new))
        .await
        .unwrap();
    let id = made.id;
    w.store
        .write(move |tx| {
            automations::set_enabled(tx, 11, &agent_principal(trusted), "TRK", id, false)?;
            automations::update_rule(
                tx,
                12,
                &agent_principal(trusted),
                "TRK",
                id,
                RulePatch {
                    name: Some("renamed".into()),
                    ..RulePatch::default()
                },
            )?;
            automations::delete_rule(tx, 13, &agent_principal(trusted), "TRK", id)
        })
        .await
        .unwrap();
    // The flag is the owner's to set, is an event, and takes effect at once.
    let on = w
        .store
        .write(move |tx| {
            agents::update_agent(
                tx,
                14,
                &owner(),
                plain_id,
                AgentPatch {
                    manage_automations: Some(true),
                    ..AgentPatch::default()
                },
            )
        })
        .await
        .unwrap();
    assert!(on.manage_automations);
    let new = mk("d");
    w.store
        .write(move |tx| automations::create_rule(tx, 15, &agent_principal(plain), "TRK", new))
        .await
        .unwrap();
    let off = w
        .store
        .write(move |tx| {
            agents::update_agent(
                tx,
                16,
                &owner(),
                plain_id,
                AgentPatch {
                    manage_automations: Some(false),
                    ..AgentPatch::default()
                },
            )
        })
        .await
        .unwrap();
    assert!(!off.manage_automations);
    assert!(matches!(
        denied(plain, "TRK", "e").await,
        Rejection::Forbidden(_)
    ));
    // A disabled agent loses the right, and the dry run needs it too.
    let trusted_id: i64 = w
        .store
        .read(move |c| {
            Ok(
                c.query_row("SELECT id FROM agent WHERE user_id = ?1", [trusted], |r| {
                    r.get(0)
                })?,
            )
        })
        .await
        .unwrap();
    w.store
        .write(move |tx| agents::set_enabled(tx, 17, &owner(), trusted_id, false).map(|_| ()))
        .await
        .unwrap();
    assert!(matches!(
        denied(trusted, "TRK", "f").await,
        Rejection::Forbidden(_)
    ));
    let check = w
        .store
        .read(move |c| automations::require_manager_of(c, &agent_principal(trusted), "TRK"))
        .await
        .unwrap_err();
    assert!(matches!(rejection(check), Rejection::Forbidden(_)));
    checks_green(&w.store).await;
}

#[tokio::test]
async fn the_flag_defaults_to_off_and_old_agents_keep_it_off_after_migration() {
    let w = world().await;
    let (id, _) = agent(&w, "default", &["TRK"], false).await;
    let listed = w
        .store
        .read(move |c| agents::get_agent(c, &owner(), id))
        .await
        .unwrap();
    assert!(!listed.manage_automations);
    let made = w
        .store
        .write(|tx| {
            agents::create_agent(
                tx,
                7,
                &owner(),
                NewAgent {
                    name: Some("implicit".into()),
                    command: "x".into(),
                    ..NewAgent::default()
                },
            )
        })
        .await
        .unwrap();
    assert!(!made.manage_automations);
}

// ---- limits ----

#[tokio::test]
async fn the_limits_are_the_caller_s_to_choose() {
    let w = world().await;
    add_rule(
        &w,
        rule(
            "c",
            "issue.created",
            json!({}),
            vec![json!({"kind": "comment", "text": "hi"})],
        ),
    )
    .await;
    assert_eq!(Limits::default().max_depth, 5);
    assert_eq!(Limits::default().per_minute, 30);
    let tight = Limits {
        max_depth: 5,
        per_minute: 2,
    };
    for n in 0..4 {
        new_issue(&w, &format!("i{n}")).await;
    }
    pump(&w, tight, 100).await;
    let outcomes: Vec<String> = firings(&w).await.into_iter().map(|f| f.outcome).collect();
    assert_eq!(outcomes, ["fired", "fired", "refused", "refused"]);
}
