//! The upgrade which turns agents, contexts and assignments into teams, and how
//! cards are given to teams afterwards.

use rusqlite::{Transaction, params};
use serde_json::{Value, json};

use crate::agents::{self, NewAgent};
use crate::auth::{Principal, Role, Scope};
use crate::events::{self, Event, EventFilter};
use crate::issues::{self, IssueFilter, IssuePatch, NewIssue};
use crate::project_contexts::{self, LinkInput};
use crate::runs::{self, Limits, NewRun, RunReason};
use crate::teams;
use crate::{Store, automations, invariants, projects, prompt, workflows};

const BEFORE: usize = 113;
const OWNER: i64 = 1;
const ADA: i64 = 2;

fn owner() -> Principal {
    Principal {
        user_id: OWNER,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

fn user(tx: &Transaction<'_>, name: &str) -> i64 {
    tx.query_row("SELECT id FROM user WHERE name = ?1", [name], |r| r.get(0))
        .unwrap()
}

fn context(tx: &Transaction<'_>, name: &str) -> i64 {
    tx.query_row(
        "SELECT id FROM project_context WHERE name = ?1",
        [name],
        |r| r.get(0),
    )
    .unwrap()
}

/// Card `number`'s assignee and area, by name.
fn card(c: &rusqlite::Connection, number: i64) -> (String, String) {
    c.query_row(
        "SELECT COALESCE(u.name, ''), COALESCE(p.name, '') FROM issue i
         LEFT JOIN user u ON u.id = i.assignee_id
         LEFT JOIN project_context p ON p.id = i.context_id
         WHERE i.number = ?1",
        [number],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .unwrap()
}

/// Gives the card as the release before teams did: to the user itself.
fn give(tx: &Transaction<'_>, number: i64, to: i64) {
    let id: i64 = tx
        .query_row("SELECT id FROM issue WHERE number = ?1", [number], |r| {
            r.get(0)
        })
        .unwrap();
    tx.execute("UPDATE issue SET assignee_id = ?1 WHERE id = ?2", [to, id])
        .unwrap();
    tx.execute(
        "INSERT INTO event (time, actor_id, project_id, entity_kind, entity_id, kind, payload_json)
         VALUES (5, 1, 1, 'issue', ?1, 'issue.updated', ?2)",
        params![
            id,
            json!({"changes": {"assignee_id": {"from": null, "to": to}}}).to_string()
        ],
    )
    .unwrap();
}

async fn old_world() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old = Store::open_at_version(&path, BEFORE).unwrap();
    old.write(|tx| {
        tx.execute_batch(
            "INSERT INTO user (id, name, kind, role) VALUES
                 (1, 'owner', 'human', 'owner'),
                 (2, 'Ada Source', 'human', 'member');",
        )?;
        projects::create_project(tx, 1, &owner(), "TRK", "Tracker", None)?;
        projects::create_issue_type(tx, 1, &owner(), "TRK", "Task")?;
        for name in ["ui", "store", "docs", "shared", "empty"] {
            // As that release stored it: `save` needs tables it did not have.
            let instructions = match name {
                "empty" => String::new(),
                _ => format!("Care for {name}"),
            };
            tx.execute(
                "INSERT INTO project_context (project_id, name, instructions, paths)
                 VALUES (1, ?1, ?2, '[]')",
                params![name, instructions],
            )?;
        }
        for (agent, contexts) in [
            ("multi", &["ui", "store"][..]),
            ("solo", &["docs"]),
            ("pair-a", &["shared"]),
            ("pair-b", &["shared"]),
            ("lone", &[]),
        ] {
            let made = agents::create_agent(
                tx,
                2,
                &owner(),
                NewAgent {
                    name: Some(agent.into()),
                    command: "claude".into(),
                    projects: vec!["TRK".into()],
                    max_cost_micros: Some(700),
                    manage_workflows: Some(agent == "multi"),
                    ..NewAgent::default()
                },
            )?;
            for name in contexts {
                let link = LinkInput {
                    effort: Some("low".into()),
                    ..LinkInput::default()
                };
                let id = context(tx, name);
                project_contexts::set_link(tx, 2, &owner(), "TRK", id, made.id, link)?;
            }
            if agent == "multi" {
                prompt::save_template(tx, 2, &owner(), made.id, Some("TRK"), None, "Hello")?;
            }
        }
        // 1 and 2 are multi's two areas, 3 solo's, 4 the shared one, 5 and 6
        // are Ada's and the owner's, 7 is untagged, 8 is solo's on another area.
        for tag in ["ui", "store", "docs", "shared", "ui", "", "", "store"] {
            let new = NewIssue {
                title: format!("card in {tag}"),
                context_id: (!tag.is_empty()).then(|| context(tx, tag)),
                ..NewIssue::default()
            };
            issues::create_issue(tx, 3, &owner(), "TRK", new)?;
        }
        let rule = automations::NewRule {
            name: "to ada".into(),
            trigger: automations::Trigger {
                event: "issue.updated".into(),
            },
            condition: Some(json!({"field": "assignee_id", "op": "in", "value": [ADA]})),
            actions: vec![json!({"kind": "assign", "assignee_id": ADA})],
            enabled: Some(true),
        };
        workflows::rule_view::create_rule(tx, 4, &owner(), "TRK", rule)?;

        for (number, to) in [
            (1, "multi"),
            (2, "multi"),
            (3, "solo"),
            (4, "pair-a"),
            (5, "Ada Source"),
            (6, "owner"),
            (7, "multi"),
            (8, "solo"),
        ] {
            give(tx, number, user(tx, to));
        }
        tx.execute_batch(
            "INSERT INTO run (id, agent_id, issue_id, project_id, reason, status, boot_id,
                              message, created, queued_at)
             SELECT 1, a.id, i.id, 1, 'assigned', 'queued', 'old', 'go', 6, 6
             FROM agent a JOIN user u ON u.id = a.user_id, issue i
             WHERE u.name = 'multi' AND i.number = 1;
             INSERT INTO event (time, project_id, entity_kind, entity_id, kind, payload_json)
             SELECT 6, 1, 'run', 1, 'run.created', json_object('agent_id', agent_id,
                    'issue', json_object('number', 1), 'queued', json('true'))
             FROM run WHERE id = 1;",
        )?;
        Ok(())
    })
    .await
    .unwrap();
    old.close().await;
    (dir, path)
}

async fn events_after(store: &Store, after: i64) -> Vec<Event> {
    store
        .read(move |c| events::read_events(c, after, Some(500), &EventFilter::default()))
        .await
        .unwrap()
}

#[tokio::test]
async fn the_upgrade_turns_what_exists_into_teams() {
    let (_dir, path) = old_world().await;
    let last: i64 = rusqlite::Connection::open(&path)
        .unwrap()
        .query_row("SELECT MAX(id) FROM event", [], |r| r.get(0))
        .unwrap();

    let store = Store::open(&path).unwrap();
    let cards = store
        .read(|c| Ok((1..=8).map(|n| card(c, n)).collect::<Vec<_>>()))
        .await
        .unwrap();
    let expected = [
        ("multi-ui", "ui"),
        ("multi-store", "store"),
        ("solo", "docs"),
        ("pair-a", "shared"),
        ("Ada-Source-team", "ui"),
        ("owner-team", ""),
        ("multi", ""),
        ("solo", "store"),
    ];
    for (got, want) in cards.iter().zip(expected) {
        assert_eq!((got.0.as_str(), got.1.as_str()), want);
    }

    let (all, list, copy, source, templates, queued, notices, rule) = store
        .read(|c| {
            let copy: i64 = c.query_row(
                "SELECT a.id FROM agent a JOIN user u ON u.id = a.user_id
                 WHERE u.name = 'multi-ui'",
                [],
                |r| r.get(0),
            )?;
            let source: i64 = c.query_row(
                "SELECT shares_limits_of FROM agent WHERE id = ?1",
                [copy],
                |r| r.get(0),
            )?;
            let templates: i64 = c.query_row(
                "SELECT COUNT(*) FROM prompt_template WHERE agent_id = ?1 AND body = 'Hello'",
                [copy],
                |r| r.get(0),
            )?;
            let queued: (i64, String) =
                c.query_row("SELECT agent_id, status FROM run", [], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?;
            let notices: i64 =
                c.query_row("SELECT COUNT(*) FROM notification", [], |r| r.get(0))?;
            let rule: String =
                c.query_row("SELECT body_json FROM workflow_link", [], |r| r.get(0))?;
            Ok((
                teams::list(c)?,
                project_contexts::list(c, "TRK")?,
                agents::agent_config(c, copy)?,
                agents::agent_config(c, source)?,
                templates,
                queued,
                notices,
                serde_json::from_str::<Value>(&rule)?,
            ))
        })
        .await
        .unwrap();

    // Five agents, two copies, two people.
    assert_eq!(all.len(), 9);
    for context in &list {
        let owner = context
            .team_user_id
            .map(|id| all.iter().find(|t| t.user_id == id).unwrap().name.as_str());
        let wanted = match context.name.as_str() {
            "ui" => Some("multi-ui"),
            "store" => Some("multi-store"),
            "docs" => Some("solo"),
            _ => None,
        };
        assert_eq!(owner, wanted, "{}", context.name);
    }
    assert_eq!(copy.private, source.private);
    assert_eq!(copy.projects, ["TRK"]);
    assert_eq!(
        (
            copy.max_concurrent,
            copy.max_cost_micros,
            copy.manage_workflows
        ),
        (source.max_concurrent, source.max_cost_micros, true)
    );
    assert_eq!(templates, 1);
    assert_eq!(queued, (source.id, "queued".to_string()));
    assert_eq!(notices, 0);

    let team_of_ada = all.iter().find(|t| t.name == "Ada-Source-team").unwrap();
    assert_eq!(team_of_ada.members[0].user_id, ADA);
    let team = team_of_ada.user_id;
    assert_eq!(rule["action"]["assignee_id"], team, "{rule}");
    assert!(
        rule.to_string().contains(&format!("\"value\":[{team}]")),
        "{rule}"
    );

    let added = events_after(&store, last).await;
    assert!(!added.is_empty());
    for event in &added {
        assert_eq!(event.payload["origin"], "imported", "{}", event.kind);
        let triggers = store
            .read({
                let event = event.clone();
                move |c| agents::triggers_for_event(c, &event)
            })
            .await
            .unwrap();
        assert!(triggers.is_empty(), "{}", event.kind);
    }
    store.close().await;
    let report = invariants::check_file(&path).unwrap();
    assert!(report.ok(), "{report:?}");
}

#[tokio::test]
async fn cards_given_afterwards_go_to_teams_and_copies_share_the_limit() {
    let (_dir, path) = old_world().await;
    let store = Store::open(&path).unwrap();

    store
        .write(|tx| {
            let give = |tx: &Transaction<'_>, number, to| {
                let patch = IssuePatch {
                    assignee_id: Some(Some(to)),
                    ..IssuePatch::default()
                };
                issues::update_issue(tx, 20, &owner(), "TRK", number, patch)
            };
            // An agent team brings its area.
            let solo = user(tx, "solo");
            give(tx, 7, solo)?;
            assert_eq!(card(tx, 7), ("solo".into(), "docs".into()));
            // A person means their own team, which leaves the area.
            give(tx, 7, ADA)?;
            assert_eq!(card(tx, 7), ("Ada-Source-team".into(), "docs".into()));
            // An agent without an area leaves it too.
            let multi = user(tx, "multi");
            give(tx, 7, multi)?;
            assert_eq!(card(tx, 7), ("multi".into(), "docs".into()));

            let made = issues::create_issue(
                tx,
                21,
                &owner(),
                "TRK",
                NewIssue {
                    title: "new".into(),
                    assignee_id: Some(user(tx, "multi-store")),
                    ..NewIssue::default()
                },
            )?;
            assert_eq!(card(tx, made.issue.number).1, "store");

            let filter = IssueFilter {
                assignee_id: Some(ADA),
                ..IssueFilter::default()
            };
            assert_eq!(issues::list_issues(tx, "TRK", &filter)?.total, 1);
            Ok(())
        })
        .await
        .unwrap();

    // A condition naming the person or the source agent still holds.
    let multi = store
        .read(|c| {
            Ok(
                c.query_row("SELECT id FROM user WHERE name = 'multi'", [], |r| {
                    r.get::<_, i64>(0)
                })?,
            )
        })
        .await
        .unwrap();
    for (number, person) in [(5, ADA), (1, multi)] {
        let holds = store
            .read(move |c| {
                let events = events::read_events(c, 0, Some(500), &EventFilter::default())?;
                let id: i64 =
                    c.query_row("SELECT id FROM issue WHERE number = ?1", [number], |r| {
                        r.get(0)
                    })?;
                let event = events
                    .iter()
                    .rev()
                    .find(|e| e.entity_kind == "issue" && e.entity_id == id)
                    .unwrap();
                let condition = json!({"field": "assignee_id", "op": "eq", "value": person});
                automations::condition_holds(c, &condition, event)
            })
            .await
            .unwrap();
        assert!(holds, "card {number}");
    }

    store
        .write(|tx| {
            let limits = Limits {
                max_runs: 10,
                ..Limits::default()
            };
            let run = |tx: &Transaction<'_>, name: &str, number| {
                let agent_id = tx.query_row(
                    "SELECT id FROM agent WHERE user_id = ?1",
                    [user(tx, name)],
                    |r| r.get(0),
                )?;
                runs::create_run(
                    tx,
                    30,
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
                        boot_id: "new".into(),
                        failed: None,
                        worktree_root: None,
                        base_branch: None,
                        comment_id: None,
                        limits: Some(limits),
                    },
                )
            };
            tx.execute("UPDATE run SET status = 'canceled', finished = 29", [])?;
            let first = run(tx, "multi-ui", 1)?;
            let second = run(tx, "multi-store", 2)?;
            assert_eq!(first.run.status, runs::RunStatus::Starting);
            assert_eq!(second.run.status, runs::RunStatus::Queued);
            Ok(())
        })
        .await
        .unwrap();
    store.close().await;
}

#[tokio::test]
async fn a_new_account_gets_a_team_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let hash = crate::auth::hash_password("a long enough password").unwrap();
    let made = store
        .write(move |tx| crate::auth::create_owner(tx, 1, "Jo Doe", &hash))
        .await
        .unwrap();
    let all = store.read(teams::list).await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].name, "Jo-Doe-team");
    assert_eq!(all[0].members[0].user_id, made.id);
    store.close().await;
}
