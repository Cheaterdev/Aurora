//! Teams of agents and of people, and migration 0113 that added them.

use crate::agents::{self, NewAgent};
use crate::auth::{self, Principal, Role, Scope};
use crate::comments;
use crate::events::{self, Event, EventFilter};
use crate::issues::{self, IssuePatch, NewIssue};
use crate::project_contexts::{self, ContextInput};
use crate::projects::Rejection;
use crate::teams::{self, Duty, NewHumanTeam, TeamPatch, TeamSort};
use crate::tests_support::projects as test_projects;
use crate::{Store, StoreError};

fn owner() -> Principal {
    Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

fn rejection<T: std::fmt::Debug>(result: Result<T, StoreError>) -> Rejection {
    match result {
        Err(StoreError::Rejected(r)) => r,
        other => panic!("expected a rejection, got {other:?}"),
    }
}

fn new_agent(name: &str, projects: &[&str]) -> NewAgent {
    NewAgent {
        name: Some(name.to_string()),
        command: "claude".into(),
        projects: projects.iter().map(|p| p.to_string()).collect(),
        ..NewAgent::default()
    }
}

fn human(name: &str, members: &[i64], areas: &[i64]) -> NewHumanTeam {
    NewHumanTeam {
        name: name.into(),
        description: "Keeps the pages".into(),
        members: members.to_vec(),
        areas: areas.to_vec(),
        ..NewHumanTeam::default()
    }
}

/// The owner (1), a member (2), project AA with the contexts "ui" and "store".
async fn world() -> (tempfile::TempDir, Store, i64, i64) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (ui, storage) = store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                     (1, 'owner', 'human', 'owner'),
                     (2, 'member', 'human', 'member');",
            )?;
            test_projects::create_project(tx, 1, "AA", "AA", None)?;
            let mut ids = Vec::new();
            for name in ["ui", "store"] {
                let input = ContextInput {
                    name: name.into(),
                    ..ContextInput::default()
                };
                ids.push(project_contexts::save(tx, 1, &owner(), "AA", None, input)?.id);
            }
            Ok((ids[0], ids[1]))
        })
        .await
        .unwrap();
    (dir, store, ui, storage)
}

async fn log(store: &Store) -> Vec<Event> {
    store
        .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
}

#[tokio::test]
async fn both_sorts_are_saved_with_their_areas_and_events() {
    let (_dir, store, ui, storage) = world().await;
    let before = log(&store).await.len();
    let (bot, people) = store
        .write(move |tx| {
            let bot = teams::create_agent(
                tx,
                5,
                &owner(),
                new_agent("Storage", &["AA"]),
                Duty::Role,
                &[storage],
            )?;
            let people = teams::create_human(tx, 6, &owner(), human("UI", &[2, 1, 2], &[ui]))?;
            Ok((bot, people))
        })
        .await
        .unwrap();

    assert_eq!((bot.sort, bot.duty), (TeamSort::Agent, Duty::Role));
    assert!(bot.members.is_empty() && bot.agent_id.is_some());
    assert_eq!(people.sort, TeamSort::Human);
    assert_eq!(people.description, "Keeps the pages");
    let mut members: Vec<i64> = people.members.iter().map(|m| m.user_id).collect();
    members.sort_unstable();
    assert_eq!(members, [1, 2]);
    assert_eq!(people.areas[0].context_id, ui);
    assert_eq!(people.areas[0].project, "AA");

    let (bot_id, people_id) = (bot.user_id, people.user_id);
    let (read, contexts, all) = store
        .read(move |c| {
            Ok((
                teams::get(c, people_id)?,
                project_contexts::list(c, "AA")?,
                teams::list(c)?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(read, people);
    assert_eq!(all, [bot, people]);
    for context in contexts {
        let wanted = if context.id == ui { people_id } else { bot_id };
        assert_eq!(context.team_user_id, Some(wanted));
        assert_eq!(context.revision, 1);
    }

    let kinds: Vec<String> = log(&store)
        .await
        .split_off(before)
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            "user.created",
            "agent.created",
            "project_context.owner_changed",
            "team.created",
            "user.created",
            "project_context.owner_changed",
            "team.created",
        ]
    );
    store.close().await;
}

#[tokio::test]
async fn refused_names_members_and_areas_change_nothing() {
    let (_dir, store, ui, storage) = world().await;
    store
        .write(move |tx| teams::create_human(tx, 5, &owner(), human("UI", &[2], &[ui])))
        .await
        .unwrap();
    let before = log(&store).await.len();

    for name in ["two words", "", "ui", "Member"] {
        let result = store
            .write(move |tx| teams::create_human(tx, 6, &owner(), human(name, &[], &[])))
            .await;
        let refused = rejection(result);
        assert!(
            matches!(refused, Rejection::Invalid(_) | Rejection::Conflict(_)),
            "{name:?}: {refused:?}"
        );
    }
    let result = store
        .write(move |tx| {
            teams::create_agent(tx, 6, &owner(), new_agent("a b", &["AA"]), Duty::Owner, &[])
        })
        .await;
    assert!(matches!(rejection(result), Rejection::Invalid(_)));

    // The area has an owner already; the whole team is refused with it.
    let result = store
        .write(move |tx| teams::create_human(tx, 6, &owner(), human("other", &[], &[ui])))
        .await;
    assert!(matches!(rejection(result), Rejection::Conflict(_)));
    // Not registered for the project.
    let result = store
        .write(move |tx| {
            teams::create_agent(
                tx,
                6,
                &owner(),
                new_agent("away", &[]),
                Duty::Owner,
                &[storage],
            )
        })
        .await;
    assert!(matches!(rejection(result), Rejection::Invalid(_)));
    assert_eq!(log(&store).await.len(), before);

    let bot = store
        .write(|tx| agents::create_agent(tx, 7, &owner(), new_agent("bot", &["AA"])))
        .await
        .unwrap();
    let team_user = store
        .read(|c| Ok(teams::list(c)?.into_iter().find(|t| t.name == "UI")))
        .await
        .unwrap()
        .unwrap()
        .user_id;
    for member in [bot.user_id, team_user] {
        let result = store
            .write(move |tx| teams::create_human(tx, 8, &owner(), human("x", &[member], &[])))
            .await;
        assert!(matches!(rejection(result), Rejection::Invalid(_)));
    }
    let result = store
        .write(move |tx| auth::create_key(tx, 8, &owner(), team_user, "key", Scope::Write))
        .await;
    assert!(matches!(rejection(result), Rejection::Forbidden(_)));
    let result = store
        .write(move |tx| {
            let new = NewAgent {
                user_id: Some(team_user),
                name: None,
                ..new_agent("", &[])
            };
            agents::create_agent(tx, 8, &owner(), new)
        })
        .await;
    assert!(matches!(rejection(result), Rejection::Invalid(_)));
    store.close().await;
}

#[tokio::test]
async fn a_change_is_logged_once_and_areas_can_move_on() {
    let (_dir, store, ui, _) = world().await;
    let (people, bot) = store
        .write(move |tx| {
            let people = teams::create_human(tx, 5, &owner(), human("UI", &[2], &[ui]))?;
            let bot = agents::create_agent(tx, 5, &owner(), new_agent("bot", &["AA"]))?;
            Ok((people.user_id, bot))
        })
        .await
        .unwrap();

    let result = store
        .write(move |tx| agents::delete_agent(tx, 6, &owner(), bot.id))
        .await;
    assert!(
        result.is_ok(),
        "an agent without areas is deleted as before"
    );

    let patch = TeamPatch {
        name: Some("Pages".into()),
        members: Some(vec![1]),
        areas: Some(Vec::new()),
        ..TeamPatch::default()
    };
    let again = patch.clone();
    let changed = store
        .write(move |tx| teams::update(tx, 7, &owner(), people, patch))
        .await
        .unwrap();
    assert_eq!(changed.name, "Pages");
    assert!(changed.areas.is_empty());
    let before = log(&store).await.len();
    store
        .write(move |tx| teams::update(tx, 8, &owner(), people, again))
        .await
        .unwrap();
    assert_eq!(log(&store).await.len(), before);

    let bot = store
        .write(move |tx| {
            teams::create_agent(
                tx,
                9,
                &owner(),
                new_agent("next", &["AA"]),
                Duty::Owner,
                &[ui],
            )
        })
        .await
        .unwrap();
    let agent = bot.agent_id.unwrap();
    let result = store
        .write(move |tx| agents::delete_agent(tx, 10, &owner(), agent))
        .await;
    assert!(matches!(rejection(result), Rejection::Conflict(_)));
    store.close().await;
}

#[tokio::test]
async fn an_upgraded_file_keeps_its_agents_and_areas() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old = Store::open_at_version(&path, 112).unwrap();
    old.write(|tx| {
        tx.execute_batch(
            "INSERT INTO user (id, name, kind, role) VALUES (1, 'old bot', 'agent', 'agent');
             INSERT INTO project (id, key, name, created, next_issue_number)
                 VALUES (1, 'AA', 'First', 10, 1);
             INSERT INTO agent (id, user_id, command, created, updated, manage_workflows)
                 VALUES (1, 1, 'claude', 10, 10, 0);
             INSERT INTO agent_project (agent_id, project_id) VALUES (1, 1);
             INSERT INTO project_context (id, project_id, name, instructions, revision)
                 VALUES (1, 1, 'ui', 'Care', 3);
             INSERT INTO project_context_agent (context_id, agent_id) VALUES (1, 1);",
        )?;
        Ok(())
    })
    .await
    .unwrap();
    old.close().await;

    let store = Store::open(&path).unwrap();
    let (team, contexts, agent) = store
        .read(|c| {
            Ok((
                teams::get(c, 1)?,
                project_contexts::list(c, "AA")?,
                agents::agent_config(c, 1)?,
            ))
        })
        .await
        .unwrap();
    assert_eq!((team.name.as_str(), team.duty), ("old bot", Duty::Owner));
    // The only agent of the only context it serves takes that area over.
    assert_eq!(team.areas.len(), 1);
    assert!(team.members.is_empty());
    assert_eq!(contexts[0].team_user_id, Some(1));
    assert_eq!((contexts[0].revision, contexts[0].agents.len()), (3, 1));
    assert!(!agent.manage_workflows && !agent.manage_contexts && !agent.manage_automations);
    assert_eq!(agent.projects, ["AA"]);
    store.close().await;
}

#[tokio::test]
async fn a_team_of_people_is_switched_off_suggested_and_removed() {
    let (_dir, store, ui, _storage) = world().await;
    store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO issue_type (id, project_id, name) VALUES (1, 1, 'Chore')",
                [],
            )?;
            let team = teams::create_human(tx, 2, &owner(), human("infra", &[2], &[ui]))?.user_id;
            let offered = |tx: &rusqlite::Connection| -> Result<Vec<String>, StoreError> {
                Ok(comments::mention_candidates(tx, "AA", "infra")?
                    .into_iter()
                    .map(|c| format!("{}:{}", c.name, c.kind))
                    .collect())
            };
            assert_eq!(offered(tx)?, ["infra:team"]);
            let card = NewIssue {
                title: "release".into(),
                assignee_id: Some(team),
                ..NewIssue::default()
            };
            let number = issues::create_issue(tx, 3, &owner(), "AA", card.clone())?
                .issue
                .number;

            let off = TeamPatch {
                enabled: Some(false),
                ..TeamPatch::default()
            };
            assert!(!teams::update(tx, 4, &owner(), team, off)?.enabled);
            assert!(offered(tx)?.is_empty());
            let refused = issues::create_issue(tx, 5, &owner(), "AA", card);
            assert!(matches!(rejection(refused), Rejection::Invalid(_)));
            // The card it has stays editable.
            let same = IssuePatch {
                assignee_id: Some(Some(team)),
                title: Some("release 2".into()),
                ..IssuePatch::default()
            };
            issues::update_issue(tx, 6, &owner(), "AA", number, same)?;

            let refused = teams::remove_human(tx, 7, &owner(), team);
            assert!(matches!(rejection(refused), Rejection::Conflict(_)));
            let free = IssuePatch {
                assignee_id: Some(None),
                ..IssuePatch::default()
            };
            issues::update_issue(tx, 8, &owner(), "AA", number, free)?;
            teams::remove_human(tx, 9, &owner(), team)?;

            assert!(teams::list(tx)?.iter().all(|t| t.user_id != team));
            let gone = teams::find(tx, &teams::Named::Id(team));
            assert!(matches!(rejection(gone), Rejection::NotFound(_)));
            let left = teams::get(tx, team)?;
            assert!(left.members.is_empty() && left.areas.is_empty());
            assert!(teams::is_human_team(tx, team)?);
            Ok(())
        })
        .await
        .unwrap();
    assert!(log(&store).await.iter().any(|e| e.kind == "team.deleted"));
    store.close().await;
}

#[tokio::test]
async fn a_persons_own_team_stays_on() {
    let (_dir, store, _, _) = world().await;
    store
        .write(|tx| {
            let team = teams::create_personal(tx, 2, None, 2)?;
            let off = TeamPatch {
                enabled: Some(false),
                ..TeamPatch::default()
            };
            let refused = teams::update(tx, 3, &owner(), team, off);
            assert!(matches!(rejection(refused), Rejection::Invalid(_)));
            let refused = teams::remove_human(tx, 4, &owner(), team);
            assert!(matches!(rejection(refused), Rejection::Invalid(_)));
            Ok(())
        })
        .await
        .unwrap();
    store.close().await;
}
