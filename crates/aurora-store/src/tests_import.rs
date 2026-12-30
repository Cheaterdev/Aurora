//! The importer: exact counts, preserved keys, repeat runs, rollback and the
//! silence of imported events. The fixture is `import/sample.json`.

use std::collections::BTreeMap;

use serde_json::json;

use crate::auth::{Principal, Role, Scope};
use crate::events::{self, Event, EventFilter};
use crate::import::{self, Bundle, Count, Options, Report};
use crate::migrations::MIGRATIONS;
use crate::webhooks::{self, NewWebhook, UrlPolicy};
use crate::workflow_engine::{self as engine, NodeStarter, StartNode};
use crate::workflows::rule_view;
use crate::{OpenOptions, Store, StoreError, agents, invariants, projects, snapshot};

/// The rule here only comments, so the engine never asks for a run.
struct NoAgents;

impl NodeStarter for NoAgents {
    fn start_node(
        &self,
        _tx: &rusqlite::Transaction<'_>,
        _now: i64,
        _request: &StartNode<'_>,
    ) -> Result<crate::runs::Created, StoreError> {
        Err(crate::projects::conflict("no agents here"))
    }
}

pub(crate) const SAMPLE: &str = include_str!("import/sample.json");

fn sample() -> Bundle {
    import::parse(SAMPLE).unwrap()
}

async fn world() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(|tx| {
            // Users are not replayed, so inserting them directly is fine.
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                     (1, 'owner', 'human', 'owner'),
                     (2, 'ada', 'human', 'member');",
            )?;
            Ok(())
        })
        .await
        .unwrap();
    (dir, store)
}

fn mapped() -> Options {
    Options {
        users: BTreeMap::from([("Ada Source".to_string(), "ada".to_string())]),
        ..Options::default()
    }
}

async fn run(
    store: &Store,
    now: i64,
    bundle: Bundle,
    options: Options,
) -> Result<Report, StoreError> {
    store
        .write(move |tx| import::import(tx, now, &bundle, &options))
        .await
}

async fn number(store: &Store, sql: &'static str) -> i64 {
    store
        .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
        .await
        .unwrap()
}

async fn text(store: &Store, sql: &'static str) -> String {
    store
        .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
        .await
        .unwrap()
}

async fn log(store: &Store) -> Vec<Event> {
    store
        .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
}

async fn assert_sound(store: &Store) {
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:?}", report.failed());
}

fn count(created: u64, updated: u64, skipped: u64) -> Count {
    Count {
        created,
        updated,
        skipped,
    }
}

async fn verification(store: &Store, bundle: Bundle) -> import::Verification {
    store
        .read(move |c| import::verify(c, &bundle))
        .await
        .unwrap()
}

#[tokio::test]
async fn the_sample_imports_with_exact_counts_and_keys() {
    let (_dir, store) = world().await;
    assert!(!verification(&store, sample()).await.matches());
    let report = run(&store, 10_000, sample(), mapped()).await.unwrap();

    let expected = BTreeMap::from([
        ("project", count(1, 0, 0)),
        ("column", count(3, 0, 0)),
        ("type", count(2, 0, 0)),
        ("label", count(2, 0, 0)),
        ("top_card", count(1, 0, 0)),
        ("issue", count(3, 0, 0)),
        ("link", count(2, 0, 0)),
        ("comment", count(4, 0, 0)),
        ("document", count(2, 0, 0)),
        ("document_link", count(3, 0, 0)),
    ]);
    assert_eq!(report.counts, expected);
    assert_eq!(
        report.unmapped_users.iter().collect::<Vec<_>>(),
        ["Linus Source", "grace@example.com"]
    );
    assert_eq!(report.unassigned.iter().collect::<Vec<_>>(), [&12]);
    let notes = report.not_imported.join("\n");
    for what in [
        "project description: 1",
        "column WIP limits: 1",
        "label group memberships: 1",
        "issue due dates: 1",
        "issue estimates: 1",
        "attachments",
        "comment m3: nested reply",
    ] {
        assert!(notes.contains(what), "{what} missing in {notes}");
    }

    let numbers = text(
        &store,
        "SELECT group_concat(number) FROM (SELECT number FROM issue ORDER BY number)",
    )
    .await;
    assert_eq!(numbers, "3,12,40,100000");
    let next = "SELECT next_issue_number FROM project WHERE key = 'DEMO'";
    assert_eq!(number(&store, next).await, 41);
    let under = "SELECT p.number FROM issue i JOIN issue p ON p.id = i.parent_id
                 WHERE i.number = 3";
    assert_eq!(number(&store, under).await, 100_000);
    let card = "SELECT title || '|' || description || '|' || created FROM issue
                WHERE number = 100000";
    assert_eq!(
        text(&store, card).await,
        "First release|Ship it\n\nTarget date: 2030-01-31|1000"
    );
    let initiatives = "SELECT COUNT(*) FROM initiative";
    assert_eq!(number(&store, initiatives).await, 0);
    let times = "SELECT created * 10000 + updated FROM issue WHERE number = 12";
    assert_eq!(number(&store, times).await, 1100 * 10000 + 2100);
    let child = "SELECT p.number FROM issue i JOIN issue p ON p.id = i.parent_id
                 WHERE i.number = 12 AND i.archived = 1";
    assert_eq!(number(&store, child).await, 40);
    let assignee = "SELECT assignee_id FROM issue WHERE number = 3";
    assert_eq!(number(&store, assignee).await, 2);

    // The mapped author wrote as themselves, the unmapped one is named in the text.
    let by_ada = "SELECT body FROM comment WHERE author_id = 2";
    assert_eq!(text(&store, by_ada).await, "Agreed.");
    let by_import = "SELECT m.body FROM comment m JOIN user u ON u.id = m.author_id
                     WHERE u.name = 'import' AND u.role = 'agent' AND m.created = 1400";
    assert_eq!(
        text(&store, by_import).await,
        "[imported] Linus Source:\nCan @owner look?"
    );
    let replies = "SELECT COUNT(*) FROM comment r JOIN comment t ON t.id = r.parent_id
                   WHERE t.created = 1400";
    assert_eq!(number(&store, replies).await, 2);
    let nested = "SELECT COUNT(*) FROM document d JOIN document p ON p.id = d.parent_id
                  WHERE d.title = 'Legend' AND p.title = 'Map plan'";
    assert_eq!(number(&store, nested).await, 1);
    let keys = "SELECT COUNT(*) FROM api_key";
    assert_eq!(number(&store, keys).await, 0);

    let found = verification(&store, sample()).await;
    assert!(found.matches(), "{found:?}");
    assert_eq!(found.counts["issues"].found, 3);
    assert_eq!(found.counts["links"].found, 2);
    assert_eq!(found.counts["comments"].found, 4);
    assert_eq!(found.counts["documents"].found, 2);

    let finished: Vec<Event> = log(&store)
        .await
        .into_iter()
        .filter(|e| e.kind == "import.finished")
        .collect();
    assert_eq!(finished.len(), 1);
    assert_eq!(finished[0].payload["counts"]["issue"]["created"], 3);
    assert_sound(&store).await;
    store.close().await;
}

#[tokio::test]
async fn a_second_run_creates_and_updates_nothing() {
    let (_dir, store) = world().await;
    run(&store, 10_000, sample(), mapped()).await.unwrap();
    let rows = "SELECT (SELECT COUNT(*) FROM issue) + (SELECT COUNT(*) FROM comment)
                     + (SELECT COUNT(*) FROM issue_link) + (SELECT COUNT(*) FROM document)
                     + (SELECT COUNT(*) FROM document_link)";
    let before = number(&store, rows).await;
    let events = log(&store).await.len();

    let again = run(&store, 20_000, sample(), mapped()).await.unwrap();
    for (kind, count) in &again.counts {
        assert_eq!((count.created, count.updated), (0, 0), "{kind}");
    }
    assert_eq!(again.counts["issue"].skipped, 3);
    assert_eq!(again.counts["link"].skipped, 2);
    assert_eq!(number(&store, rows).await, before);
    // Only the `import.finished` of the second run.
    assert_eq!(log(&store).await.len(), events + 1);
    assert_sound(&store).await;
    store.close().await;
}

#[tokio::test]
async fn a_newer_bundle_updates_only_what_changed() {
    let (_dir, store) = world().await;
    run(&store, 10_000, sample(), mapped()).await.unwrap();

    let mut newer = sample();
    let issue = newer.issues.iter_mut().find(|i| i.number == 12).unwrap();
    issue.title = "Renamed".into();
    issue.column = "c2".into();
    issue.updated = 9000;
    let comment = newer.comments.iter_mut().find(|c| c.id == "m1").unwrap();
    comment.body = "Edited.".into();
    comment.updated = Some(9100);
    let document = newer.documents.iter_mut().find(|d| d.id == "d2").unwrap();
    document.markdown = "More symbols.".into();
    document.updated = 9200;
    // Older than what was imported: ignored even though it differs.
    let stale = newer.issues.iter_mut().find(|i| i.number == 40).unwrap();
    stale.title = "Stale".into();
    stale.updated = 1;

    let report = run(&store, 20_000, newer, mapped()).await.unwrap();
    assert_eq!(report.counts["issue"], count(0, 1, 2));
    assert_eq!(report.counts["comment"], count(0, 1, 3));
    assert_eq!(report.counts["document"], count(0, 1, 1));
    let title = "SELECT title FROM issue WHERE number = 12";
    assert_eq!(text(&store, title).await, "Renamed");
    let untouched = "SELECT title FROM issue WHERE number = 40";
    assert_eq!(text(&store, untouched).await, "Print the map");
    let kept = "SELECT COUNT(*) FROM issue WHERE number = 12 AND archived = 1
                AND parent_id IS NOT NULL AND updated = 9000";
    assert_eq!(number(&store, kept).await, 1);
    assert_sound(&store).await;
    store.close().await;
}

#[tokio::test]
async fn a_dry_run_reports_and_changes_nothing() {
    let (_dir, store) = world().await;
    let events = log(&store).await.len();
    let options = Options {
        dry_run: true,
        ..mapped()
    };
    let report = run(&store, 10_000, sample(), options).await.unwrap();
    assert_eq!(report.counts["issue"], count(3, 0, 0));
    assert_eq!(log(&store).await.len(), events);
    let rows = "SELECT (SELECT COUNT(*) FROM project) + (SELECT COUNT(*) FROM import_source)
                     + (SELECT COUNT(*) FROM user WHERE name = 'import')";
    assert_eq!(number(&store, rows).await, 0);
    store.close().await;
}

#[tokio::test]
async fn a_failure_part_way_leaves_nothing_behind() {
    let (_dir, store) = world().await;
    let events = log(&store).await.len();
    // Refused only when the documents are written, after everything else.
    let mut bundle = sample();
    bundle.documents[0].title = String::new();
    let err = run(&store, 10_000, bundle, mapped()).await.unwrap_err();
    assert!(err.to_string().contains("document d2"), "{err}");

    let options = Options {
        users: BTreeMap::from([("Ada Source".to_string(), "nobody".to_string())]),
        ..Options::default()
    };
    let err = run(&store, 10_000, sample(), options).await.unwrap_err();
    assert!(err.to_string().contains("not an Aurora user"), "{err}");

    assert_eq!(log(&store).await.len(), events);
    let rows = "SELECT (SELECT COUNT(*) FROM project) + (SELECT COUNT(*) FROM issue)
                     + (SELECT COUNT(*) FROM import_source)";
    assert_eq!(number(&store, rows).await, 0);
    // The failed writes left no event flagged as imported behind either.
    store
        .write(|tx| {
            crate::tests_support::projects::create_project(tx, 1, "AFT", "After", None)?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(log(&store).await.last().unwrap().payload["origin"].is_null());
    store.close().await;
}

#[tokio::test]
async fn an_existing_project_is_protected() {
    let (_dir, store) = world().await;
    store
        .write(|tx| {
            crate::tests_support::projects::create_project(tx, 1, "DEMO", "Other name", None)?;
            Ok(())
        })
        .await
        .unwrap();
    let err = run(&store, 10_000, sample(), mapped()).await.unwrap_err();
    assert!(err.to_string().contains("--into-existing"), "{err}");

    let options = Options {
        into_existing: true,
        ..mapped()
    };
    let report = run(&store, 10_000, sample(), options.clone())
        .await
        .unwrap();
    assert_eq!(report.counts["project"], count(0, 0, 1));
    assert_eq!(report.counts["column"], count(3, 0, 0));
    assert_sound(&store).await;

    // A number that is taken by an issue from somewhere else is never reused.
    let mut other = sample();
    other.source = "another".into();
    let err = run(&store, 20_000, other, options).await.unwrap_err();
    assert!(err.to_string().contains("DEMO-"), "{err}");
    store.close().await;
}

#[tokio::test]
async fn imported_events_trigger_no_agent_automation_or_webhook() {
    let (_dir, store) = world().await;
    let owner = Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    };
    store
        .write(move |tx| {
            crate::projects::create_project(tx, 1, &owner, "DEMO", "Demo project", None)?;
            agents::create_agent(
                tx,
                2,
                &owner,
                agents::NewAgent {
                    name: Some("robot".into()),
                    command: "x".into(),
                    projects: vec!["DEMO".into()],
                    on_assign: Some(true),
                    on_mention: Some(true),
                    ..agents::NewAgent::default()
                },
            )?;
            engine::register_consumer(tx, 3)?;
            rule_view::create_rule(
                tx,
                3,
                &owner,
                "DEMO",
                serde_json::from_value(json!({
                    "name": "greet",
                    "trigger": { "event": "issue.created" },
                    "actions": [{ "kind": "comment", "text": "hello" }],
                }))?,
            )?;
            webhooks::create(
                tx,
                4,
                &owner,
                "DEMO",
                NewWebhook {
                    name: "hook".into(),
                    url: "https://hooks.example.com/aurora".into(),
                    kinds: vec!["issue.created".into(), "comment.created".into()],
                    enabled: None,
                },
                &UrlPolicy::default(),
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let mut bundle = sample();
    bundle.comments[1].body = "Can @robot look?".into();
    let options = Options {
        users: BTreeMap::from([("Ada Source".to_string(), "robot".to_string())]),
        ..Options::default()
    };
    let before = log(&store).await.last().unwrap().id;
    run(&store, 10_000, bundle, options).await.unwrap();

    let imported: Vec<Event> = log(&store)
        .await
        .into_iter()
        .filter(|e| e.id > before)
        .collect();
    assert!(imported.iter().any(|e| e.kind == "mention.created"));
    assert!(imported.iter().all(|e| e.payload["origin"] == "imported"));
    let triggers = store
        .read(move |c| {
            let mut found = 0;
            for event in &imported {
                found += agents::triggers_for_event(c, event)?.len();
            }
            Ok(found)
        })
        .await
        .unwrap();
    assert_eq!(triggers, 0);
    while store
        .write(|tx| engine::step(tx, 20_000, &NoAgents))
        .await
        .unwrap()
        .more
    {}
    while store.write(|tx| webhooks::step(tx, 20_000)).await.unwrap() {}
    let fired = "SELECT (SELECT COUNT(*) FROM webhook_delivery)
                      + (SELECT COUNT(*) FROM comment WHERE body = 'hello')";
    assert_eq!(number(&store, fired).await, 0);

    // The control: an ordinary write afterwards does reach both.
    store
        .write(|tx| {
            let type_id = tx.query_row("SELECT MIN(id) FROM issue_type", [], |r| r.get(0))?;
            crate::tests_support::issues::create_issue(
                tx,
                30_000,
                "DEMO",
                crate::issues::NewIssue {
                    title: "Written by hand".into(),
                    type_id: Some(type_id),
                    ..Default::default()
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
    while store
        .write(|tx| engine::step(tx, 40_000, &NoAgents))
        .await
        .unwrap()
        .more
    {}
    while store.write(|tx| webhooks::step(tx, 40_000)).await.unwrap() {}
    // One comment by the rule; deliveries for the issue and for that comment.
    assert_eq!(number(&store, fired).await, 3);
    assert_sound(&store).await;
    store.close().await;
}

#[tokio::test]
async fn a_reused_id_is_not_taken_for_the_deleted_import() {
    let (_dir, store) = world().await;
    run(&store, 10_000, sample(), mapped()).await.unwrap();
    let label = "SELECT id FROM label WHERE name = 'urgent-fix'";
    let old_label = number(&store, label).await;
    store
        .write(move |tx| {
            let owner = Principal {
                user_id: 1,
                role: Role::Owner,
                scope: Scope::Write,
            };
            projects::delete_label(tx, 11_000, &owner, "DEMO", old_label)?;
            projects::create_label(tx, 11_001, &owner, "DEMO", "unrelated", "#000000")?;
            Ok(())
        })
        .await
        .unwrap();
    // The new row took the id of the deleted one.
    let reused = "SELECT id FROM label WHERE name = 'unrelated'";
    assert_eq!(number(&store, reused).await, old_label);

    let report = run(&store, 20_000, sample(), mapped()).await.unwrap();
    assert_eq!(report.counts["label"], count(1, 0, 1));
    assert_eq!(report.counts["top_card"], count(0, 0, 1));
    assert_ne!(number(&store, label).await, old_label);
    assert_sound(&store).await;
    store.close().await;
}

#[tokio::test]
async fn a_later_issue_takes_its_source_number_under_the_same_top_card() {
    let (_dir, store) = world().await;
    run(&store, 10_000, sample(), mapped()).await.unwrap();

    let mut newer = sample();
    let mut issue = newer.issues[1].clone();
    (issue.id, issue.number, issue.title) = ("i41".into(), 41, "Fold the map".into());
    newer.issues.push(issue);
    let report = run(&store, 20_000, newer, mapped()).await.unwrap();
    assert_eq!(report.counts["issue"].created, 1);
    assert_eq!(report.counts["top_card"], count(0, 0, 1));
    let under = "SELECT p.number FROM issue i JOIN issue p ON p.id = i.parent_id
                 WHERE i.number = 41";
    assert_eq!(number(&store, under).await, 100_000);
    let next = "SELECT next_issue_number FROM project WHERE key = 'DEMO'";
    assert_eq!(number(&store, next).await, 42);
    assert_sound(&store).await;
    store.close().await;
}

#[test]
fn bad_bundles_are_refused_with_the_reason() {
    let refused = |change: &dyn Fn(&mut serde_json::Value), why: &str| {
        let mut value: serde_json::Value = serde_json::from_str(SAMPLE).unwrap();
        change(&mut value);
        let err = import::parse(&value.to_string()).unwrap_err().to_string();
        assert!(err.contains(why), "expected {why:?} in {err:?}");
    };
    refused(&|v| v["format"] = json!("other"), "format must be");
    refused(&|v| v["version"] = json!(2), "version 2 is not supported");
    refused(&|v| v["surprise"] = json!(1), "unknown field");
    refused(&|v| v["issues"][0]["number"] = json!(3), "appears twice");
    refused(&|v| v["issues"][0]["column"] = json!("c9"), "column c9");
    refused(&|v| v["links"][0]["to"] = json!(99), "issue 99");
    refused(
        &|v| v["comments"][0]["reply_to"] = json!("m9"),
        "comment m9",
    );
    refused(&|v| v["issues"][2]["parent"] = json!(12), "form a loop");
    refused(
        &|v| v["documents"][1]["parent"] = json!("d2"),
        "form a loop",
    );
    assert!(import::parse("{").is_err());
}

#[tokio::test]
async fn a_populated_database_migrates_and_backups_count_the_sources() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let old =
        Store::open_with_migrations(&path, &OpenOptions::default(), &MIGRATIONS[..36]).unwrap();
    old.write(|tx| {
        tx.execute_batch(
            "INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner');
             INSERT INTO project (id, key, name, created) VALUES (1, 'AA', 'Old', 10);",
        )?;
        Ok(())
    })
    .await
    .unwrap();
    old.close().await;

    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    run(&store, 10_000, sample(), Options::default())
        .await
        .unwrap();
    let sources = number(&store, "SELECT COUNT(*) FROM import_source").await;
    // Everything but the project and document links: 3+2+2+1+3+2+4+2.
    assert_eq!(sources, 19);
    let (backup, manifest) = snapshot::take(&path, &dir.path().join("backups")).unwrap();
    assert_eq!(manifest.tables.get("import_source"), Some(&19));
    snapshot::verify(&backup).unwrap();
    store.close().await;
}
