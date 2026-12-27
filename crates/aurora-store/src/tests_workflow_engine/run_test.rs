//! The "run a test" block: the run it queues, the branch its end takes, what
//! survives a restart and a repeated event, and who may save such a workflow.

use serde_json::{Value, json};

use super::*;
use crate::test_definitions::{self, NewTestDefinition, TestDefinitionPatch};
use crate::validation_runs::{self, Finish, State};
use crate::workflow_templates::{self, ExportOptions};
use crate::workflows::Edit;

fn definition(confirm: bool) -> Value {
    json!({"name": "check", "links": [
        {"key": "test", "on": "issue.updated", "settle_seconds": 0,
         "requires_confirmation": confirm,
         "action": {"kind": "run_test", "definition": "unit"}},
        {"key": "good", "after": "test", "branch": "pass",
         "action": {"kind": "comment", "text": "passed"}},
        {"key": "bad", "after": "test", "branch": "fail",
         "action": {"kind": "comment", "text": "failed"}}
    ]})
}

/// Adds a revision `name` to the change of card 1, made by a run of its own.
fn add_revision(tx: &Transaction<'_>, name: &str) -> Result<(), StoreError> {
    let agent_id = tx.query_row("SELECT id FROM agent", [], |r| r.get(0))?;
    let run = Starter.start_node(
        tx,
        20,
        &StartNode {
            agent_id,
            project: "TRK",
            number: 1,
            trigger_event_id: None,
            actor: None,
            context_name: None,
            question: None,
            mark: engine::Mark {
                workflow_id: 0,
                version: 0,
                node: None,
                link: "",
                round: 0,
                message: "",
                plan_version: None,
                batch: None,
            },
        },
    )?;
    tx.execute(
        "UPDATE run SET status = 'succeeded' WHERE id = ?1",
        [run.run.id],
    )?;
    tx.execute(
        "INSERT INTO change_revision (change_id, run_id, revision, created, files_changed)
         SELECT id, ?2, ?1, 1, 1 FROM change",
        rusqlite::params![name, run.run.id],
    )?;
    Ok(())
}

/// [`world`] with its own workflow off, a repository, a revision on card 1,
/// the definition "unit" and the workflow "check" on.
async fn testing(confirm: bool) -> (tempfile::TempDir, Store) {
    let (dir, store) = world(0).await;
    run_engine(&store, 10).await;
    store
        .write(move |tx| {
            workflows::set_enabled(tx, 20, &owner(), "TRK", "build", false)?;
            tx.execute("UPDATE project SET repo_path = '/repo'", [])?;
            tx.execute(
                "INSERT INTO change (issue_id, project_id, provider, identifier, state, created,
                                     updated)
                 SELECT id, project_id, 'git', 'a', 'open', 1, 1 FROM issue",
                [],
            )?;
            add_revision(tx, "abc1")?;
            let new = NewTestDefinition {
                name: "unit".into(),
                command: vec!["cargo".into()],
                ..Default::default()
            };
            test_definitions::create(tx, 20, &owner(), "TRK", new)?;
            let draft = Draft {
                definition: definition(confirm),
            };
            workflows::create_workflow(tx, 21, &owner(), "TRK", draft)?;
            workflows::set_enabled(tx, 22, &owner(), "TRK", "check", true)?;
            Ok(())
        })
        .await
        .unwrap();
    (dir, store)
}

async fn comments(store: &Store) -> Vec<String> {
    store
        .read(|c| {
            let mut stmt = c.prepare("SELECT body FROM comment ORDER BY id")?;
            let found = stmt.query_map([], |r| r.get(0))?;
            Ok(found.collect::<Result<_, _>>()?)
        })
        .await
        .unwrap()
}

/// Claims the queued run and ends it.
async fn end(store: &Store, state: State) {
    store
        .write(move |tx| {
            let job = validation_runs::claim_next(tx, 200)?.expect("a queued run");
            let finish = Finish {
                state,
                ..Finish::inconclusive("why")
            };
            validation_runs::finish(tx, 210, job.id, &finish)?;
            Ok(())
        })
        .await
        .unwrap();
}

/// Delivers the whole event log to the engine again.
async fn replay(store: &Store) {
    store
        .write(|tx| {
            tx.execute(
                "UPDATE consumer_cursor SET last_event_id = 0 WHERE name = ?1",
                [engine::CONSUMER],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    run_engine(store, 900).await;
}

const TESTS: &str = "SELECT COUNT(*) FROM validation_run";

#[tokio::test]
async fn a_passed_test_takes_the_pass_branch_once_and_a_failed_one_the_other() {
    for (state, said) in [
        (State::Passed, "passed"),
        (State::Failed, "failed"),
        (State::Inconclusive, "failed"),
    ] {
        let (_dir, store) = testing(false).await;
        retitle(&store, "two").await;
        run_engine(&store, 100).await;
        replay(&store).await;
        assert_eq!(number(&store, TESTS).await, 1);
        assert_eq!(
            number(
                &store,
                "SELECT COUNT(*) FROM validation_run WHERE trigger_kind = 'workflow'"
            )
            .await,
            1
        );
        assert!(comments(&store).await.is_empty());
        end(&store, state).await;
        run_engine(&store, 300).await;
        replay(&store).await;
        assert_eq!(comments(&store).await, [said], "{state:?}");
    }
}

#[tokio::test]
async fn waiting_survives_a_restart_which_ends_a_running_test_on_the_fail_side() {
    let (dir, store) = testing(false).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    store.close().await;
    // Queued across a restart, then running across another.
    let store = Store::open(dir.path().join("test.db")).unwrap();
    run_engine(&store, 150).await;
    store
        .write(|tx| {
            validation_runs::reconcile(tx, 160)?;
            validation_runs::claim_next(tx, 170)?.expect("still queued");
            Ok(())
        })
        .await
        .unwrap();
    store.close().await;
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(|tx| validation_runs::reconcile(tx, 180).map(drop))
        .await
        .unwrap();
    run_engine(&store, 300).await;
    assert_eq!(comments(&store).await, ["failed"]);
}

#[tokio::test]
async fn a_test_that_ended_before_is_reused_and_followed_at_once() {
    let (_dir, store) = testing(false).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    end(&store, State::Passed).await;
    run_engine(&store, 300).await;
    retitle(&store, "three").await;
    run_engine(&store, 400).await;
    assert_eq!(number(&store, TESTS).await, 1);
    assert_eq!(comments(&store).await, ["passed", "passed"]);
}

#[tokio::test]
async fn a_pass_does_not_act_on_a_revision_nobody_tested() {
    let (_dir, store) = testing(false).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    store.write(|tx| add_revision(tx, "abc2")).await.unwrap();
    end(&store, State::Passed).await;
    run_engine(&store, 300).await;
    assert!(comments(&store).await.is_empty());
    assert_eq!(
        number(
            &store,
            "SELECT COUNT(*) FROM workflow_firing WHERE link_key = 'good'
             AND state = 'skipped_stale' AND reason LIKE '%newer revision%'"
        )
        .await,
        1
    );
}

fn refused<T: std::fmt::Debug>(result: Result<T, StoreError>, words: &str) {
    let why = result.expect_err("refused").to_string();
    assert!(why.contains(words), "{why}");
}

#[tokio::test]
async fn only_the_owner_saves_turns_on_or_confirms_a_workflow_that_runs_a_test() {
    let (_dir, store) = testing(true).await;
    retitle(&store, "two").await;
    run_engine(&store, 100).await;
    store
        .write(|tx| {
            tx.execute("UPDATE agent SET manage_workflows = 1", [])?;
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (9, 'mia', 'human', 'member')",
                [],
            )?;
            let member = Principal {
                user_id: 9,
                role: Role::Member,
                scope: Scope::Write,
            };
            let agent = Principal {
                user_id: 3,
                role: Role::Agent,
                scope: Scope::Write,
            };
            let firing: i64 = tx.query_row("SELECT id FROM workflow_firing", [], |r| r.get(0))?;
            refused(
                engine::confirm(tx, 110, &member, "TRK", firing),
                "only the owner",
            );
            let current = workflows::enabled_workflows(tx, "TRK")?.remove(0);
            let file =
                workflow_templates::export(tx, &owner(), "TRK", "check", ExportOptions::default())?;
            workflows::set_enabled(tx, 120, &owner(), "TRK", "check", false)?;
            for actor in [member, agent] {
                let mut copy = definition(false);
                copy["name"] = json!("copy");
                refused(
                    workflows::create_workflow(tx, 130, &actor, "TRK", Draft { definition: copy }),
                    "only the owner",
                );
                // Neither the rest of it, nor taking the test out.
                let mut other = serde_json::to_value(&current.definition)?;
                other["links"][0]["on"] = json!("issue.created");
                other["links"][1]["action"]["text"] = json!("ok");
                let mut without = other.clone();
                without["links"] = json!([{"key": "note", "on": "issue.moved",
                    "action": {"kind": "comment", "text": "moved"}}]);
                for definition in [other, without] {
                    let edit = Edit {
                        version: current.version,
                        definition,
                    };
                    refused(
                        workflows::update_workflow(tx, 140, &actor, "TRK", "check", edit),
                        "only the owner",
                    );
                }
                refused(
                    workflows::set_enabled(tx, 150, &actor, "TRK", "check", true),
                    if actor.role == Role::Agent {
                        "only a person"
                    } else {
                        "only the owner"
                    },
                );
                let import = serde_json::from_value(json!({"template": file, "name": "imported"}))?;
                refused(
                    workflow_templates::import(tx, 160, &actor, "TRK", import),
                    "only the owner",
                );
            }
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn a_named_definition_is_renamed_with_it_and_cannot_be_removed() {
    let (_dir, store) = testing(false).await;
    retitle(&store, "two").await;
    store
        .write(|tx| {
            let unit = test_definitions::get_by_name(tx, "TRK", "unit")?;
            let patch = TestDefinitionPatch {
                name: Some("quick".into()),
                ..Default::default()
            };
            test_definitions::update(tx, 50, &owner(), "TRK", unit.id, patch)?;
            refused(
                test_definitions::delete(tx, 60, &owner(), "TRK", unit.id),
                "runs quick",
            );
            Ok(())
        })
        .await
        .unwrap();
    run_engine(&store, 100).await;
    assert_eq!(number(&store, TESTS).await, 1);
}

#[tokio::test]
async fn the_branches_of_a_test_are_checked() {
    let (_dir, store) = testing(false).await;
    store
        .write(|tx| {
            let mut wrong = definition(false);
            wrong["name"] = json!("wrong");
            wrong["links"][0]["action"]["definition"] = json!("nothing");
            wrong["links"][1]
                .as_object_mut()
                .expect("a link")
                .remove("branch");
            wrong["links"][2]["branch"] = json!("pass");
            wrong["links"]
                .as_array_mut()
                .expect("links")
                .push(json!({"key": "more", "after": "bad", "branch": "fail",
                             "action": {"kind": "comment", "text": "x"}}));
            let draft = Draft { definition: wrong };
            let why = workflows::create_workflow(tx, 30, &owner(), "TRK", draft)
                .expect_err("refused")
                .to_string();
            for words in [
                "no test definition named",
                "say which end to follow",
                "runs no test",
            ] {
                assert!(why.contains(words), "{words}: {why}");
            }
            Ok(())
        })
        .await
        .unwrap();
}
