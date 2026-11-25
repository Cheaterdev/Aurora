//! What a coordinator's first message adds: the notes, the handoffs and the
//! board state, and who does not get them.

use rusqlite::params;

use crate::agents::{self, NewAgent};
use crate::auth::Principal;
use crate::documents::{self, NewDocument};
use crate::notes;
use crate::prompt::coordinator::{MAX_HANDOFFS, MAX_NEEDS_PERSON, MAX_NOTES_BYTES};
use crate::prompt::{PromptRequest, TriggerCtx, TriggerKind, render_prompt};
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::{projects, test_actor};
use crate::{Store, StoreError};

const NOW: i64 = 1_000_000;

struct World {
    _dir: tempfile::TempDir,
    store: Store,
    /// Coordinator registered for TRK and OTH.
    coordinator: i64,
    /// Worker registered for TRK and OTH.
    worker: i64,
    /// Coordinator registered for OTH only.
    elsewhere: i64,
    /// The agent user that writes handoffs.
    writer: i64,
    notes_doc: i64,
    task: i64,
}

fn request(agent_id: i64, project: &'static str, number: i64) -> PromptRequest<'static> {
    PromptRequest {
        agent_id,
        project,
        number,
        trigger: TriggerCtx::new(TriggerKind::Manual),
        workdir: None,
        branch: None,
        run_id: None,
        public_url: Some("http://aurora.test"),
        override_template: None,
    }
}

fn make(
    tx: &rusqlite::Transaction<'_>,
    actor: &Principal,
    name: &str,
    role: &str,
    projects: &[&str],
) -> Result<agents::Agent, StoreError> {
    agents::create_agent(
        tx,
        2,
        actor,
        NewAgent {
            name: Some(name.into()),
            command: "x".into(),
            role: Some(role.into()),
            projects: projects.iter().map(|p| p.to_string()).collect(),
            ..NewAgent::default()
        },
    )
}

async fn world(notes_body: String) -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let ids = store
        .write(move |tx| {
            let actor = test_actor(tx);
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_project(tx, 1, "OTH", "Other", None)?;
            let task = projects::create_issue_type(tx, 1, "TRK", "Task")?;
            projects::create_issue_type(tx, 1, "OTH", "Item")?;
            let coordinator = make(tx, &actor, "boss", "coordinator", &["TRK", "OTH"])?;
            let worker = make(tx, &actor, "builder", "worker", &["TRK", "OTH"])?;
            let elsewhere = make(tx, &actor, "far", "coordinator", &["OTH"])?;
            let doc = documents::create_document(
                tx,
                2,
                &actor,
                "TRK",
                NewDocument {
                    title: "Notes".into(),
                    body: Some(notes_body),
                    parent: None,
                },
            )?
            .document
            .id;
            notes::pin(tx, 3, &actor, "TRK", doc)?;
            Ok((
                coordinator.id,
                worker.id,
                elsewhere.id,
                coordinator.user_id,
                doc,
                task.id,
            ))
        })
        .await
        .unwrap();
    World {
        _dir: dir,
        store,
        coordinator: ids.0,
        worker: ids.1,
        elsewhere: ids.2,
        writer: ids.3,
        notes_doc: ids.4,
        task: ids.5,
    }
}

impl World {
    async fn render(&self, agent: i64, project: &'static str, number: i64) -> String {
        self.store
            .read(move |c| render_prompt(c, NOW, &request(agent, project, number)))
            .await
            .unwrap()
            .text
    }

    async fn card(&self, title: &str) -> i64 {
        let title = title.to_string();
        let task = self.task;
        self.store
            .write(move |tx| {
                Ok(issues::create_issue(
                    tx,
                    10,
                    "TRK",
                    NewIssue {
                        title,
                        type_id: Some(task),
                        ..NewIssue::default()
                    },
                )?
                .issue
                .number)
            })
            .await
            .unwrap()
    }

    /// Puts a card in the column of this state type.
    async fn put(&self, number: i64, state: &'static str) {
        self.store
            .write(move |tx| {
                tx.execute(
                    "UPDATE issue SET column_id = (SELECT id FROM \"column\"
                        WHERE project_id = issue.project_id AND state_type = ?2 LIMIT 1)
                     WHERE number = ?1 AND project_id = (SELECT id FROM project WHERE key = 'TRK')",
                    params![number, state],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    /// A comment by `agent` (true) or by the person (false).
    async fn say(&self, number: i64, by_agent: bool, body: &str, at: i64) -> i64 {
        let body = body.to_string();
        let writer = self.writer;
        self.store
            .write(move |tx| {
                let author: i64 = if by_agent {
                    writer
                } else {
                    tx.query_row(
                        "SELECT id FROM user WHERE kind = 'human' LIMIT 1",
                        [],
                        |r| r.get(0),
                    )?
                };
                tx.execute(
                    "INSERT INTO comment (issue_id, author_id, body, created)
                     VALUES ((SELECT id FROM issue WHERE number = ?1 AND project_id =
                              (SELECT id FROM project WHERE key = 'TRK')), ?2, ?3, ?4)",
                    params![number, author, body, at],
                )?;
                Ok(tx.last_insert_rowid())
            })
            .await
            .unwrap()
    }

    async fn label(&self, number: i64, name: &'static str) {
        self.store
            .write(move |tx| {
                // The second card with the same label finds it already there.
                projects::create_label(tx, 1, "TRK", name, "#ff0000").ok();
                tx.execute(
                    "INSERT INTO issue_label (issue_id, label_id)
                     SELECT i.id, l.id FROM issue i, label l
                     WHERE i.number = ?1 AND l.name = ?2
                       AND i.project_id = l.project_id
                       AND l.project_id = (SELECT id FROM project WHERE key = 'TRK')",
                    params![number, name],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn ready(&self, number: i64) {
        self.store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO issue_confirmation (issue_id, state, note, changed)
                     SELECT id, 'ready', 'look', 1 FROM issue WHERE number = ?1
                       AND project_id = (SELECT id FROM project WHERE key = 'TRK')",
                    [number],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn a_coordinator_gets_notes_handoffs_and_board_a_worker_gets_none() {
    let w = world("Release rhythm: Fridays.".into()).await;
    let done = w.card("Ship the page").await;
    let open = w.card("Still open").await;
    let ask = w.card("Pick a colour").await;
    let look = w.card("Check the layout").await;
    w.put(done, "completed").await;
    w.put(open, "started").await;
    w.label(ask, "decision").await;
    w.ready(look).await;
    let first = w
        .say(done, true, "\n  Done: the page works.\nmore", 100)
        .await;
    w.say(done, true, "Final: shipped.\nsecond line", 200).await;
    w.say(open, true, "not a handoff, the card is open", 300)
        .await;

    let text = w.render(w.coordinator, "TRK", ask).await;
    assert!(text.contains("## Coordinator notes\nRelease rhythm: Fridays."));
    assert!(text.contains("## Handoffs"));
    assert!(text.contains("TRK-1 Ship the page - http://aurora.test/p/TRK/1#comment-"));
    assert!(text.contains("Final: shipped."));
    assert!(!text.contains("Done: the page works."), "only the last one");
    assert!(!text.contains("not a handoff"));
    assert!(text.contains(&format!("#comment-{}", first + 1)));
    assert!(
        text.contains("- backlog: 2\n- unstarted: 0\n- started: 1\n- completed: 1\n- canceled: 0")
    );
    assert!(text.contains("- TRK-3 Pick a colour (labelled decision)"));
    assert!(text.contains("- TRK-4 Check the layout (waiting for confirmation)"));
    let notes_at = text.find("## Coordinator notes").unwrap();
    assert!(
        notes_at < text.find("## The task").unwrap(),
        "before the task"
    );

    let text = w.render(w.worker, "TRK", ask).await;
    for absent in [
        "Release rhythm",
        "## Handoffs",
        "## Board state",
        "## Needs a person",
        "coordinating",
    ] {
        assert!(!text.contains(absent), "{absent}");
    }
}

#[tokio::test]
async fn a_coordinator_of_another_project_gets_no_notes_or_board() {
    let w = world("Secret plan of TRK.".into()).await;
    let card = w.card("A card").await;
    w.put(card, "completed").await;
    w.say(card, true, "Handoff text", 100).await;
    let plain = w.card("Nothing said here").await;
    let text = w.render(w.elsewhere, "TRK", plain).await;
    for absent in [
        "Secret plan",
        "Handoff text",
        "## Board state",
        "## Handoffs",
    ] {
        assert!(!text.contains(absent), "{absent}");
    }
    let text = w.render(w.coordinator, "TRK", plain).await;
    assert!(text.contains("Secret plan of TRK."));
}

#[tokio::test]
async fn a_long_notes_text_is_cut_with_a_marker_and_the_link() {
    let body = "é".repeat(MAX_NOTES_BYTES);
    let w = world(body).await;
    let card = w.card("A card").await;
    let text = w.render(w.coordinator, "TRK", card).await;
    assert!(text.contains(&format!(
        "were cut here. Read the whole document: http://aurora.test/p/TRK/documents/{}]",
        w.notes_doc
    )));
    let kept = text.matches('é').count();
    assert!(
        kept <= MAX_NOTES_BYTES / 2 && kept > MAX_NOTES_BYTES / 2 - 8,
        "{kept}"
    );

    let exact = world("x".repeat(MAX_NOTES_BYTES)).await;
    let card = exact.card("A card").await;
    let text = exact.render(exact.coordinator, "TRK", card).await;
    assert!(
        !text.contains("were cut here"),
        "a text at the limit is whole"
    );
}

#[tokio::test]
async fn handoffs_are_capped_newest_first_and_without_notes_there_is_a_sentence() {
    let w = world("n".into()).await;
    let mut numbers = Vec::new();
    for n in 0..(MAX_HANDOFFS + 3) {
        let card = w.card(&format!("Card {n}")).await;
        w.put(card, "completed").await;
        w.say(card, true, &format!("handoff {n}"), 1000 + n as i64)
            .await;
        numbers.push(card);
    }
    let anchor = w.card("Anchor").await;
    let text = w.render(w.coordinator, "TRK", anchor).await;
    let listed = text.matches(" - http://aurora.test/p/TRK/").count();
    assert_eq!(listed, MAX_HANDOFFS);
    assert!(!text.contains("handoff 0\n") && !text.contains("handoff 2\n"));
    assert!(text.find("handoff 22").unwrap() < text.find("handoff 21").unwrap());
    assert_eq!(text, w.render(w.coordinator, "TRK", anchor).await);

    w.store
        .write(|tx| {
            let actor = test_actor(tx);
            notes::unpin(tx, 20, &actor, "TRK")?;
            Ok(())
        })
        .await
        .unwrap();
    let text = w.render(w.coordinator, "TRK", anchor).await;
    assert!(text.contains("No coordinator notes are pinned for this project."));
}

#[tokio::test]
async fn the_list_of_cards_that_need_a_person_is_capped_and_says_how_many_are_left() {
    let w = world("n".into()).await;
    let first = w.card("Decide 0").await;
    w.label(first, "decision").await;
    for n in 1..(MAX_NEEDS_PERSON + 5) {
        let card = w.card(&format!("Decide {n}")).await;
        w.label(card, "decision").await;
    }
    let text = w.render(w.coordinator, "TRK", first).await;
    assert_eq!(
        text.matches("(labelled decision)").count(),
        MAX_NEEDS_PERSON
    );
    assert!(text.contains("(5 more are not listed.)"));

    let empty = world("n".into()).await;
    let card = empty.card("Plain").await;
    let text = empty.render(empty.coordinator, "TRK", card).await;
    assert!(text.contains("Nothing needs a person."));
}
