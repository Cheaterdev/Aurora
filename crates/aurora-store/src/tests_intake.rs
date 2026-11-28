use rusqlite::params;
use serde_json::{Value, json};

use crate::auth::{Principal, Role, Scope};
use crate::intake::{self, Check, LineChange, MarkPatch, SettingsPatch, TriageStatus};
use crate::issues::{self, IssueDetail, IssuePatch, MoveTarget, NewIssue};
use crate::links::{self, LinkKind};
use crate::projects::{self, StateType};
use crate::{Store, StoreError};

const READY_TEXT: &str = "Goal: a thing\nDone when: it works";

struct Board {
    _dir: tempfile::TempDir,
    store: Store,
    owner: Principal,
    agent: Principal,
    triage: Principal,
    todo: i64,
    done: i64,
    wanted: i64,
    size_label: i64,
}

fn person(user_id: i64, role: Role) -> Principal {
    Principal {
        user_id,
        role,
        scope: Scope::Write,
    }
}

async fn write<T: Send + 'static>(
    store: &Store,
    f: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    store.write(f).await
}

async fn board() -> Board {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    let (owner, agent, triage, todo, done, wanted, size_label) = write(&store, |tx| {
        let user = |name: &str, kind: &str, role: &str| -> Result<i64, StoreError> {
            tx.execute(
                "INSERT INTO user (name, kind, role) VALUES (?1, ?2, ?3)",
                params![name, kind, role],
            )?;
            Ok(tx.last_insert_rowid())
        };
        let owner = person(user("olive", "human", "owner")?, Role::Owner);
        let agent = person(user("bot", "agent", "agent")?, Role::Agent);
        let triage = person(user("sorter", "agent", "agent")?, Role::Agent);
        projects::create_project(tx, 1, &owner, "AA", "A", None)?;
        projects::create_issue_type(tx, 1, &owner, "AA", "Task")?;
        let label = projects::create_label(tx, 1, &owner, "AA", "size-S", "#112233")?;
        let settings = intake::set_settings(
            tx,
            1,
            &owner,
            "AA",
            SettingsPatch {
                enabled: Some(true),
                triage_agent_id: Some(Some(triage.user_id)),
                ..SettingsPatch::default()
            },
        )?;
        let columns = projects::list_columns(tx, "AA")?;
        let of = |state| columns.iter().find(|c| c.state_type == state).unwrap().id;
        Ok((
            owner,
            agent,
            triage,
            of(StateType::Unstarted),
            of(StateType::Completed),
            settings.wanted_column_id.unwrap(),
            label.id,
        ))
    })
    .await
    .unwrap();
    Board {
        _dir: dir,
        store,
        owner,
        agent,
        triage,
        todo,
        done,
        wanted,
        size_label,
    }
}

impl Board {
    async fn create(&self, actor: &Principal, title: &str, text: &str) -> IssueDetail {
        let actor = *actor;
        let new: NewIssue =
            serde_json::from_value(json!({"title": title, "description": text})).unwrap();
        write(&self.store, move |tx| {
            issues::create_issue(tx, 2, &actor, "AA", new)
        })
        .await
        .unwrap()
    }

    async fn update(&self, actor: &Principal, number: i64, patch: Value) -> IssueDetail {
        let actor = *actor;
        let patch: IssuePatch = serde_json::from_value(patch).unwrap();
        write(&self.store, move |tx| {
            issues::update_issue(tx, 3, &actor, "AA", number, patch)
        })
        .await
        .unwrap()
    }

    async fn mark(
        &self,
        actor: &Principal,
        number: i64,
        patch: Value,
    ) -> Result<IssueDetail, StoreError> {
        let actor = *actor;
        let patch: MarkPatch = serde_json::from_value(patch).unwrap();
        write(&self.store, move |tx| {
            intake::mark(tx, 3, &actor, "AA", number, patch)
        })
        .await
    }

    async fn shift(
        &self,
        actor: &Principal,
        number: i64,
        column: i64,
        reason: Option<&str>,
    ) -> Result<IssueDetail, StoreError> {
        let actor = *actor;
        let mut body = json!({"column_id": column});
        if let Some(reason) = reason {
            body["skip_reason"] = json!(reason);
        }
        let target: MoveTarget = serde_json::from_value(body).unwrap();
        write(&self.store, move |tx| {
            issues::move_issue(tx, 4, &actor, "AA", number, target)
        })
        .await
    }

    async fn failing(&self, number: i64) -> Vec<Check> {
        let found = write(&self.store, move |tx| issues::get_issue(tx, "AA", number))
            .await
            .unwrap();
        let readiness = found.readiness.unwrap();
        readiness
            .checks
            .iter()
            .filter(|c| !c.passed)
            .map(|c| c.check)
            .collect()
    }

    async fn events(&self, kind: &'static str) -> Vec<Value> {
        write(&self.store, move |tx| {
            let mut stmt =
                tx.prepare("SELECT payload_json FROM event WHERE kind = ?1 ORDER BY id")?;
            let rows = stmt
                .query_map([kind], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()?;
            rows.iter()
                .map(|text| Ok(serde_json::from_str(text)?))
                .collect()
        })
        .await
        .unwrap()
    }
}

#[tokio::test]
async fn each_check_fails_until_the_card_meets_it() {
    let b = board().await;
    let owner = b.owner;
    let card = b.create(&owner, "Decision: pick one", "nothing yet").await;
    let number = card.issue.number;
    let other = b.create(&owner, "other", "").await.issue.number;
    assert_eq!(
        b.failing(number).await,
        [
            Check::Goal,
            Check::DoneWhen,
            Check::SizeLabel,
            Check::LinksReviewed,
            Check::PlanPlace,
            Check::DecisionMarked,
        ]
    );

    b.update(&owner, number, json!({"description": "Goal: a thing"}))
        .await;
    assert!(!b.failing(number).await.contains(&Check::Goal));
    b.update(&owner, number, json!({"description": READY_TEXT}))
        .await;
    assert!(!b.failing(number).await.contains(&Check::DoneWhen));
    b.update(&owner, number, json!({"labels": [b.size_label]}))
        .await;
    assert!(!b.failing(number).await.contains(&Check::SizeLabel));
    b.update(&owner, number, json!({"title": "pick one"})).await;
    assert!(!b.failing(number).await.contains(&Check::DecisionMarked));
    b.mark(&owner, number, json!({"links_reviewed": true}))
        .await
        .unwrap();
    assert!(!b.failing(number).await.contains(&Check::LinksReviewed));
    b.mark(&owner, number, json!({"open_question": "which one?"}))
        .await
        .unwrap();
    assert!(b.failing(number).await.contains(&Check::NoOpenQuestion));
    b.mark(&owner, number, json!({"open_question": null}))
        .await
        .unwrap();
    assert_eq!(b.failing(number).await, [Check::PlanPlace]);

    write(&b.store, move |tx| {
        links::add_link(tx, 3, &owner, "AA", number, other, LinkKind::Relates)?;
        Ok(())
    })
    .await
    .unwrap();
    // The link gives the card its place, and the review is of the links as
    // they were. Every card has a type, and no link marks a duplicate, so
    // those two checks have no failing case here.
    assert_eq!(b.failing(number).await, [Check::LinksReviewed]);
}

#[tokio::test]
async fn a_standalone_reason_gives_a_card_its_place() {
    let b = board().await;
    let owner = b.owner;
    let number = b.create(&owner, "one", READY_TEXT).await.issue.number;
    assert!(b.failing(number).await.contains(&Check::PlanPlace));
    b.mark(&owner, number, json!({"standalone_reason": "alone"}))
        .await
        .unwrap();
    assert!(!b.failing(number).await.contains(&Check::PlanPlace));
}

#[tokio::test]
async fn a_refusal_names_the_checks_and_a_person_may_skip_with_a_reason() {
    let b = board().await;
    let (owner, agent) = (b.owner, b.agent);
    let number = b.create(&owner, "one", READY_TEXT).await.issue.number;

    let refused = b.shift(&owner, number, b.todo, None).await.unwrap_err();
    let text = refused.to_string();
    for part in [
        "readiness gate: AA-1 cannot move to",
        "size_label (a size label such as size-S)",
        "links_reviewed",
        "plan_place",
        "A person may skip the gate by giving skip_reason.",
    ] {
        assert!(text.contains(part), "{part:?} missing in {text}");
    }
    assert!(!text.contains("done_when"), "{text}");

    for actor in [&agent, &b.triage] {
        let refused = b
            .shift(actor, number, b.todo, Some("please"))
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("Only a person may skip"),
            "{refused}"
        );
    }
    assert!(b.events("issue.readiness_skipped").await.is_empty());

    let moved = b
        .shift(&owner, number, b.todo, Some("urgent"))
        .await
        .unwrap();
    assert_eq!(moved.issue.column_id, b.todo);
    // The same move again changes nothing and records no second skip.
    b.shift(&owner, number, b.todo, Some("urgent"))
        .await
        .unwrap();
    let skips = b.events("issue.readiness_skipped").await;
    assert_eq!(skips.len(), 1, "{skips:?}");
    assert_eq!(skips[0]["reason"], "urgent");
    assert_eq!(skips[0]["to_column_id"], b.todo);
}

#[tokio::test]
async fn only_the_owner_changes_the_settings() {
    let b = board().await;
    for actor in [person(b.owner.user_id, Role::Member), b.triage] {
        let refused = write(&b.store, move |tx| {
            intake::set_settings(
                tx,
                5,
                &actor,
                "AA",
                SettingsPatch {
                    enabled: Some(false),
                    ..SettingsPatch::default()
                },
            )
        })
        .await;
        assert!(refused.is_err());
    }
}

#[tokio::test]
async fn the_text_a_person_wrote_is_kept_through_later_edits() {
    let b = board().await;
    let (owner, agent, triage) = (b.owner, b.agent, b.triage);
    let number = b.create(&owner, "raw", "as typed").await.issue.number;
    b.update(
        &triage,
        number,
        json!({"title": "refined", "description": READY_TEXT}),
    )
    .await;
    let after = b
        .update(&owner, number, json!({"description": "again"}))
        .await;
    let original = after.original.unwrap();
    assert_eq!(original.title, "raw");
    assert_eq!(original.description, "as typed");
    assert_eq!(after.issue.description, "again");

    let overwrite = write(&b.store, |tx| {
        tx.execute("UPDATE issue_original SET description = 'x'", [])?;
        Ok(())
    })
    .await;
    assert!(overwrite.is_err());

    let by_agent = b.create(&agent, "made by an agent", "text").await;
    assert!(by_agent.original.is_none());
}

#[tokio::test]
async fn the_status_follows_triage_and_a_persons_edit_restarts_it() {
    let b = board().await;
    let (owner, agent, triage) = (b.owner, b.agent, b.triage);
    let card = b.create(&owner, "one", READY_TEXT).await;
    let number = card.issue.number;
    assert_eq!(card.issue.column_id, b.wanted);
    let status = |d: &IssueDetail| d.readiness.as_ref().unwrap().status;
    assert_eq!(status(&card), Some(TriageStatus::Waiting));

    assert!(
        b.mark(&agent, number, json!({"triaging": true}))
            .await
            .is_err()
    );
    let marked = b
        .mark(&triage, number, json!({"triaging": true}))
        .await
        .unwrap();
    assert_eq!(status(&marked), Some(TriageStatus::Triaging));
    let asked = b
        .mark(&triage, number, json!({"open_question": "why?"}))
        .await
        .unwrap();
    assert_eq!(status(&asked), Some(TriageStatus::NeedsAnswer));
    // An agent's edit answers nothing.
    let edited = b.update(&triage, number, json!({"title": "two"})).await;
    assert_eq!(status(&edited), Some(TriageStatus::NeedsAnswer));
    let answered = b.update(&owner, number, json!({"title": "three"})).await;
    assert_eq!(status(&answered), Some(TriageStatus::Waiting));

    b.update(&triage, number, json!({"labels": [b.size_label]}))
        .await;
    b.mark(
        &triage,
        number,
        json!({"links_reviewed": true, "standalone_reason": "alone", "triaging": true}),
    )
    .await
    .unwrap();
    let ready = b.shift(&triage, number, b.todo, None).await.unwrap();
    assert_eq!(status(&ready), Some(TriageStatus::Ready));
    assert_eq!(b.events("issue.readiness_passed").await.len(), 1);
    assert!(
        b.mark(&triage, number, json!({"triaging": true}))
            .await
            .is_err()
    );
    let finished = b.shift(&owner, number, b.done, None).await.unwrap();
    assert_eq!(status(&finished), None);
}

#[test]
fn changed_lines_are_marked_in_reading_order() {
    assert_eq!(
        intake::line_changes("a\nb\nc", "a\nB\nc\nd"),
        [
            (LineChange::Same, "a"),
            (LineChange::Removed, "b"),
            (LineChange::Added, "B"),
            (LineChange::Same, "c"),
            (LineChange::Added, "d"),
        ]
    );
}
