//! Migration 0020 and the completion policy: the rules, the decision, and the
//! one transaction that writes a move or its refusal.

use rusqlite::Connection;

use crate::auth::{Principal, Role, Scope};
use crate::completion::{
    CheckOutcome, CheckResult, Evidence, Plan, PolicyPatch, Refusal, Settled, get_policy,
    plan_move, set_policy, settle_move,
};
use crate::links::LinkKind;
use crate::migrations::MIGRATIONS;
use crate::projects::StateType;
use crate::tests_support::issues::{self, MoveTarget, NewIssue};
use crate::tests_support::{links, projects, test_actor};
use crate::{OpenOptions, Rejection, Store, StoreError};

fn agent() -> Principal {
    Principal {
        user_id: 7,
        role: Role::Agent,
        scope: Scope::Write,
    }
}

fn is_conflict(err: &StoreError) -> bool {
    matches!(err, StoreError::Rejected(Rejection::Conflict(_)))
}

#[tokio::test]
async fn populated_version_nineteen_database_gets_no_policy_and_keeps_its_behaviour() {
    // Migrates on to the latest version, so it also covers 0021.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let v19 =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..19]).unwrap();
    assert_eq!(v19.schema_version(), 19);
    v19.close().await;
    let raw = Connection::open(&path).unwrap();
    raw.execute_batch(
        "INSERT INTO user (id, name, kind, role) VALUES (1, 'Owner', 'human', 'owner');
         INSERT INTO project (id, key, name, created, next_issue_number) VALUES (1, 'AA', 'First', 10, 2);
         INSERT INTO \"column\" (id, project_id, name, state_type, position)
             VALUES (1, 1, 'Todo', 'unstarted', 0), (2, 1, 'Done', 'completed', 1);
         INSERT INTO issue_type (id, project_id, name) VALUES (1, 1, 'Task');
         INSERT INTO issue (id, project_id, number, type_id, column_id, title, position, created, updated)
             VALUES (1, 1, 1, 1, 1, 'one', 1.0, 1, 1);",
    )
    .unwrap();
    drop(raw);

    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    let policy = store.read(|c| get_policy(c, "AA")).await.unwrap();
    assert!(!policy.active());
    assert_eq!(policy.check_timeout_seconds, 600);
    // An agent moves the card as before.
    let moved = store
        .write(|tx| {
            crate::issues::move_issue(
                tx,
                20,
                &agent_in(tx),
                "AA",
                1,
                MoveTarget {
                    column_id: 2,
                    ..MoveTarget::default()
                },
            )
        })
        .await
        .unwrap();
    assert_eq!(moved.issue.column_id, 2);
    store.close().await;
}

fn agent_in(tx: &rusqlite::Transaction<'_>) -> Principal {
    tx.execute(
        "INSERT OR IGNORE INTO user (id, name, kind, role) VALUES (7, 'bot', 'agent', 'agent')",
        [],
    )
    .unwrap();
    agent()
}

/// TRK with issues 1-3 in a started column; returns (started, completed).
async fn world() -> (tempfile::TempDir, Store, i64, i64) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let ids = store
        .write(|tx| {
            agent_in(tx);
            let detail = projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_issue_type(tx, 1, "TRK", "Task")?;
            let find = |state: StateType| {
                detail
                    .columns
                    .iter()
                    .find(|c| c.state_type == state)
                    .map(|c| c.id)
                    .unwrap()
            };
            let (started, done) = (find(StateType::Started), find(StateType::Completed));
            for _ in 0..3 {
                issues::create_issue(
                    tx,
                    2,
                    "TRK",
                    NewIssue {
                        title: "an issue".into(),
                        column_id: Some(started),
                        ..NewIssue::default()
                    },
                )?;
            }
            Ok((started, done))
        })
        .await
        .unwrap();
    (dir, store, ids.0, ids.1)
}

fn target(column_id: i64) -> MoveTarget {
    MoveTarget {
        column_id,
        ..MoveTarget::default()
    }
}

fn passed() -> CheckResult {
    CheckResult {
        outcome: CheckOutcome::Passed,
        tail: String::new(),
        truncated: false,
    }
}

fn failed(tail: &str) -> CheckResult {
    CheckResult {
        outcome: CheckOutcome::Failed { exit_code: Some(2) },
        tail: tail.into(),
        truncated: false,
    }
}

fn require_check() -> PolicyPatch {
    PolicyPatch {
        require_check: Some(true),
        check_command: Some(Some(vec!["cargo".into(), "test".into()])),
        ..PolicyPatch::default()
    }
}

async fn count(store: &Store, sql: &'static str) -> i64 {
    store
        .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
        .await
        .unwrap()
}

#[tokio::test]
async fn only_the_owner_sets_a_policy_and_a_check_needs_its_command() {
    let (_dir, store, _, _) = world().await;
    let denied = store
        .write(|tx| {
            set_policy(
                tx,
                5,
                &agent_in(tx),
                "TRK",
                PolicyPatch {
                    require_blockers_done: Some(true),
                    ..PolicyPatch::default()
                },
            )
        })
        .await
        .unwrap_err();
    assert!(matches!(
        denied,
        StoreError::Rejected(Rejection::Forbidden(_))
    ));

    let invalid = |patch: PolicyPatch| {
        let store = store.clone();
        async move {
            store
                .write(move |tx| set_policy(tx, 5, &test_actor(tx), "TRK", patch))
                .await
                .unwrap_err()
        }
    };
    for patch in [
        PolicyPatch::default(),
        PolicyPatch {
            require_check: Some(true),
            ..PolicyPatch::default()
        },
        PolicyPatch {
            check_command: Some(Some(vec![])),
            ..PolicyPatch::default()
        },
        PolicyPatch {
            check_command: Some(Some(vec!["  ".into()])),
            ..PolicyPatch::default()
        },
        PolicyPatch {
            check_timeout_seconds: Some(0),
            ..PolicyPatch::default()
        },
        PolicyPatch {
            check_timeout_seconds: Some(3601),
            ..PolicyPatch::default()
        },
    ] {
        assert!(matches!(
            invalid(patch).await,
            StoreError::Rejected(Rejection::Invalid(_))
        ));
    }

    store
        .write(|tx| set_policy(tx, 5, &test_actor(tx), "TRK", require_check()))
        .await
        .unwrap();
    // The command cannot go while the check is required.
    let err = invalid(PolicyPatch {
        check_command: Some(None),
        ..PolicyPatch::default()
    })
    .await;
    assert!(matches!(err, StoreError::Rejected(Rejection::Invalid(_))));
    // Repeating the same setting writes no second event.
    let events = count(
        &store,
        "SELECT COUNT(*) FROM event WHERE kind = 'completion_policy.updated'",
    )
    .await;
    store
        .write(|tx| set_policy(tx, 6, &test_actor(tx), "TRK", require_check()))
        .await
        .unwrap();
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM event WHERE kind = 'completion_policy.updated'"
        )
        .await,
        events
    );
    // The command is not in the log.
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM event WHERE payload_json LIKE '%cargo%'"
        )
        .await,
        0
    );
}

#[tokio::test]
async fn the_blockers_rule_names_the_open_ones_and_ignores_archived_ones() {
    let (_dir, store, started, done) = world().await;
    store
        .write(move |tx| {
            set_policy(
                tx,
                5,
                &test_actor(tx),
                "TRK",
                PolicyPatch {
                    require_blockers_done: Some(true),
                    ..PolicyPatch::default()
                },
            )?;
            links::add_link(tx, 5, "TRK", 1, 3, LinkKind::Blocks)?;
            links::add_link(tx, 5, "TRK", 2, 3, LinkKind::Blocks)?;
            issues::archive_issue(tx, 5, "TRK", 2)?;
            Ok(())
        })
        .await
        .unwrap();
    let (plan, from) = store
        .read(move |c| plan_move(c, &agent(), "TRK", 3, done))
        .await
        .unwrap();
    assert_eq!(from, started);
    let Plan::Refuse(Refusal::Blockers(open)) = plan else {
        panic!("expected a refusal");
    };
    assert_eq!(open.len(), 1);
    assert_eq!(open[0].identifier, "TRK-1");

    // Settling writes the refusal, not the move.
    let settled = store
        .write(move |tx| settle_move(tx, 9, &agent_in(tx), "TRK", 3, target(done), None, None))
        .await
        .unwrap();
    assert!(matches!(settled, Settled::Refused(Refusal::Blockers(_))));
    let column: i64 = count(&store, "SELECT column_id FROM issue WHERE number = 3").await;
    assert_eq!(column, started);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM comment").await, 1);
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM event WHERE kind = 'issue.completion_refused'"
        )
        .await,
        1
    );

    // The plain move refuses the agent too, whoever forgot to ask.
    let err = store
        .write(move |tx| crate::issues::move_issue(tx, 10, &agent_in(tx), "TRK", 3, target(done)))
        .await
        .unwrap_err();
    assert!(is_conflict(&err), "{err}");

    // Done blocker: the move goes through.
    store
        .write(move |tx| issues::move_issue(tx, 11, "TRK", 1, target(done)))
        .await
        .unwrap();
    let settled = store
        .write(move |tx| settle_move(tx, 12, &agent_in(tx), "TRK", 3, target(done), None, None))
        .await
        .unwrap();
    assert!(matches!(settled, Settled::Moved(_)));
}

#[tokio::test]
async fn a_check_needs_evidence_and_the_evidence_must_fit_the_card() {
    let (_dir, store, started, done) = world().await;
    store
        .write(|tx| set_policy(tx, 5, &test_actor(tx), "TRK", require_check()))
        .await
        .unwrap();

    // No evidence: a conflict, nothing written.
    let err = store
        .write(move |tx| settle_move(tx, 9, &agent_in(tx), "TRK", 1, target(done), None, None))
        .await
        .unwrap_err();
    assert!(is_conflict(&err), "{err}");
    // The plain move refuses as well.
    let err = store
        .write(move |tx| crate::issues::move_issue(tx, 9, &agent_in(tx), "TRK", 1, target(done)))
        .await
        .unwrap_err();
    assert!(is_conflict(&err), "{err}");

    // Evidence for another column of origin: the card moved meanwhile.
    let stale = Evidence {
        from_column: done,
        result: passed(),
    };
    let err = store
        .write(move |tx| {
            settle_move(
                tx,
                9,
                &agent_in(tx),
                "TRK",
                1,
                target(done),
                Some(stale),
                None,
            )
        })
        .await
        .unwrap_err();
    assert!(is_conflict(&err), "{err}");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM comment").await, 0);
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM event WHERE kind = 'issue.moved'"
        )
        .await,
        0
    );

    // A failed check: the reason becomes one comment and one event.
    let bad = Evidence {
        from_column: started,
        result: failed("assertion failed: left == right"),
    };
    let settled = store
        .write(move |tx| {
            settle_move(
                tx,
                10,
                &agent_in(tx),
                "TRK",
                1,
                target(done),
                Some(bad),
                None,
            )
        })
        .await
        .unwrap();
    let Settled::Refused(Refusal::Check { outcome, .. }) = settled else {
        panic!("expected a refusal");
    };
    assert_eq!(outcome, CheckOutcome::Failed { exit_code: Some(2) });
    let body: String = store
        .read(|c| Ok(c.query_row("SELECT body FROM comment", [], |r| r.get(0))?))
        .await
        .unwrap();
    assert!(
        body.starts_with("[Aurora]") && body.contains("assertion failed"),
        "{body}"
    );
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM event WHERE kind = 'issue.completion_refused'"
        )
        .await,
        1
    );
    assert_eq!(
        count(&store, "SELECT column_id FROM issue WHERE number = 1").await,
        started
    );

    // A passing check moves the card and the event says so.
    let good = Evidence {
        from_column: started,
        result: passed(),
    };
    store
        .write(move |tx| {
            settle_move(
                tx,
                11,
                &agent_in(tx),
                "TRK",
                1,
                target(done),
                Some(good),
                None,
            )
        })
        .await
        .unwrap();
    assert_eq!(
        count(&store, "SELECT column_id FROM issue WHERE number = 1").await,
        done
    );
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM event WHERE kind = 'issue.moved' \
             AND json_extract(payload_json, '$.policy.check') = 'passed'"
        )
        .await,
        1
    );

    // A person is not asked for evidence; the move is flagged.
    store
        .write(move |tx| issues::move_issue(tx, 12, "TRK", 2, target(done)))
        .await
        .unwrap();
    assert_eq!(
        count(
            &store,
            "SELECT COUNT(*) FROM event WHERE kind = 'issue.moved' \
             AND json_extract(payload_json, '$.policy.bypassed') = 1"
        )
        .await,
        1
    );
}

#[tokio::test]
async fn the_event_log_still_replays_to_the_tables_with_the_new_events() {
    let (_dir, store, started, done) = world().await;
    store
        .write(move |tx| {
            set_policy(tx, 5, &test_actor(tx), "TRK", require_check())?;
            settle_move(
                tx,
                6,
                &agent_in(tx),
                "TRK",
                1,
                target(done),
                Some(Evidence {
                    from_column: started,
                    result: failed("no"),
                }),
                None,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let report = store
        .read(|c| Ok(crate::invariants::check(c)))
        .await
        .unwrap();
    assert!(report.ok(), "{:?}", report.failed());
}
