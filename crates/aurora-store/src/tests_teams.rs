//! Teams of agents and of people, and migration 0113 that added them.

use crate::agents::{self, NewAgent};
use crate::area_versions::{self, State};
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
    // The text it had counts as approved.
    let versions = store
        .read(|c| area_versions::list(c, &owner(), "AA", 1))
        .await
        .unwrap();
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].instructions, "Care");
    assert_eq!(versions[0].state, State::InForce);
    assert_eq!(contexts[0].pending_version, None);
    store.close().await;
}

fn as_agent(user_id: i64) -> Principal {
    Principal {
        user_id,
        role: Role::Agent,
        scope: Scope::Write,
    }
}

fn input(name: &str, instructions: Option<&str>) -> ContextInput {
    ContextInput {
        name: name.into(),
        instructions: instructions.map(Into::into),
        ..ContextInput::default()
    }
}

#[tokio::test]
async fn a_teams_instructions_wait_until_a_person_approves_them() {
    let (_dir, store, ui, storage) = world().await;
    store
        .write(move |tx| {
            let new = NewAgent {
                manage_contexts: Some(true),
                ..new_agent("Pages", &["AA"])
            };
            let team = teams::create_agent(tx, 2, &owner(), new, Duty::Owner, &[ui])?;
            let actor = as_agent(team.user_id);
            let save = |id, value| project_contexts::save(tx, 3, &actor, "AA", Some(id), value);
            project_contexts::save(tx, 2, &owner(), "AA", Some(ui), input("ui", Some("first")))?;
            let revision = project_contexts::find(tx, "AA", ui)?.revision;

            let mut value = input("ui", Some("second"));
            value.paths = Some(vec!["pages/".into()]);
            let written = save(ui, value)?;
            // The paths apply at once; the earlier text stays in force.
            assert_eq!(written.paths, ["pages"]);
            assert_eq!(written.instructions, "first");
            assert_eq!(written.pending_version, Some(2));
            assert_eq!(written.revision, revision);
            // The same text again is not another version, and the owner
            // saving the text in force leaves the waiting one.
            assert_eq!(
                save(ui, input("ui", Some("second")))?.pending_version,
                Some(2)
            );
            let kept = project_contexts::save(
                tx,
                4,
                &owner(),
                "AA",
                Some(ui),
                input("ui", Some("first")),
            )?;
            assert_eq!(kept.pending_version, Some(2));

            for refused in [
                save(ui, input("renamed", None)),
                save(storage, input("store", Some("mine"))),
                save(
                    ui,
                    ContextInput {
                        limit_paths: Some(false),
                        ..input("ui", None)
                    },
                ),
                save(
                    ui,
                    ContextInput {
                        archived: true,
                        ..input("ui", None)
                    },
                ),
                area_versions::approve(tx, 5, &actor, "AA", ui, 2),
            ] {
                assert!(matches!(rejection(refused), Rejection::Forbidden(_)));
            }

            let third = save(ui, input("ui", Some("third")))?;
            assert_eq!(third.pending_version, Some(3));
            let stale = area_versions::approve(tx, 6, &owner(), "AA", ui, 2);
            assert!(matches!(rejection(stale), Rejection::Conflict(_)));
            let approved = area_versions::approve(tx, 6, &owner(), "AA", ui, 3)?;
            assert_eq!(approved.instructions, "third");
            assert_eq!(approved.pending_version, None);
            assert_eq!(approved.revision, revision + 1);
            let again = area_versions::approve(tx, 7, &owner(), "AA", ui, 3)?;
            assert_eq!(again.revision, revision + 1);

            // Writing the text in force back withdraws what was waiting.
            save(ui, input("ui", Some("fourth")))?;
            assert_eq!(save(ui, input("ui", Some("third")))?.pending_version, None);
            save(ui, input("ui", Some("sixth")))?;

            let states: Vec<(i64, State)> = area_versions::list(tx, &actor, "AA", ui)?
                .iter()
                .map(|v| (v.version, v.state))
                .collect();
            assert_eq!(
                states,
                [
                    (6, State::Waiting),
                    (5, State::InForce),
                    (4, State::Past),
                    (3, State::Past),
                    (2, State::Past),
                    (1, State::Past),
                ]
            );
            let other = area_versions::list(tx, &actor, "AA", storage);
            assert!(matches!(rejection(other), Rejection::Forbidden(_)));

            // Without the right, the owning team changes nothing.
            let new = new_agent("Plain", &["AA"]);
            let plain = teams::create_agent(tx, 8, &owner(), new, Duty::Owner, &[storage])?;
            let refused = project_contexts::save(
                tx,
                9,
                &as_agent(plain.user_id),
                "AA",
                Some(storage),
                input("store", Some("mine")),
            );
            assert!(matches!(rejection(refused), Rejection::Forbidden(_)));
            Ok(())
        })
        .await
        .unwrap();
    let kinds: Vec<String> = log(&store).await.into_iter().map(|e| e.kind).collect();
    let count = |kind: &str| kinds.iter().filter(|k| *k == kind).count();
    assert_eq!(count("project_context.instructions_proposed"), 5);
    assert_eq!(count("project_context.instructions_approved"), 1);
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
            // The member (2) finds the card of their team as their own.
            for (who, found) in [(2, 1), (team, 1), (1, 0)] {
                let of = issues::IssueFilter {
                    assignee_id: Some(who),
                    ..issues::IssueFilter::default()
                };
                assert_eq!(issues::list_issues(tx, "AA", &of)?.issues.len(), found);
            }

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
