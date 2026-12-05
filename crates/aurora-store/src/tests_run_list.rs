//! The run list limited to some projects: nothing of the others shows.

use crate::Store;
use crate::agents::{self, NewAgent};
use crate::run_list::{self, Filter};
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::{projects, test_actor};

#[tokio::test]
async fn a_limited_list_shows_nothing_of_other_projects() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(|tx| {
            let actor = test_actor(tx);
            for (key, name) in [("TRK", "Tracker"), ("OTH", "Other")] {
                projects::create_project(tx, 1, key, name, None)?;
                projects::create_issue_type(tx, 1, key, "Task")?;
                issues::create_issue(
                    tx,
                    2,
                    key,
                    NewIssue {
                        title: format!("issue of {key}"),
                        ..NewIssue::default()
                    },
                )?;
            }
            for (name, project) in [("mine", 1), ("theirs", 2)] {
                let agent = agents::create_agent(
                    tx,
                    3,
                    &actor,
                    NewAgent {
                        name: Some(name.into()),
                        command: "x".into(),
                        projects: vec!["TRK".into(), "OTH".into()],
                        ..NewAgent::default()
                    },
                )?;
                tx.execute(
                    "INSERT INTO run (agent_id, issue_id, project_id, reason, status, boot_id,
                                      message, created)
                     VALUES (?1, ?2, ?2, 'manual', 'failed', 'boot', 'hi', 1)",
                    [agent.id, project],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();

    let list = |filter: Filter, allowed: Vec<String>| {
        let store = store.clone();
        async move {
            store
                .read(move |c| run_list::list(c, &filter, 1, Some(&allowed)))
                .await
                .unwrap()
        }
    };
    let mine = list(Filter::default(), vec!["TRK".into()]).await;
    assert_eq!(mine.rows.len(), 1);
    assert_eq!(mine.rows[0].project, "TRK");
    assert_eq!(mine.agents.len(), 1);
    assert_eq!(mine.agents[0].1, "mine");
    assert_eq!(mine.projects, [("TRK".to_string(), "Tracker".to_string())]);
    assert!(mine.any && !mine.more);

    let asked = Filter {
        project: Some("OTH".into()),
        ..Filter::default()
    };
    assert!(list(asked, vec!["TRK".into()]).await.rows.is_empty());

    let nothing = list(Filter::default(), Vec::new()).await;
    assert!(nothing.rows.is_empty() && !nothing.any);
    assert!(nothing.agents.is_empty() && nothing.projects.is_empty());
}
