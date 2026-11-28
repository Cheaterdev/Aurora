//! Extensions: manifest rules, registration, the key, the event feed and its
//! cursor, the lifecycle, replay and backups.

use crate::auth::{self, Principal, Role, Scope};
use crate::events::{self, Event, EventFilter, Start};
use crate::extensions::{self, Manifest};
use crate::invariants;
use crate::projects::Rejection;
use crate::replay;
use crate::snapshot;
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::projects;
use crate::{Store, StoreError};

fn owner() -> Principal {
    Principal {
        user_id: 1,
        role: Role::Owner,
        scope: Scope::Write,
    }
}

fn member() -> Principal {
    Principal {
        user_id: 2,
        role: Role::Member,
        scope: Scope::Write,
    }
}

fn rejection(err: StoreError) -> Rejection {
    match err {
        StoreError::Rejected(r) => r,
        other => panic!("expected a rejection, got {other}"),
    }
}

fn manifest(name: &str, permissions: &[&str]) -> Manifest {
    Manifest {
        name: name.into(),
        version: "1.0.0".into(),
        api_version: 1,
        description: "A test extension.".into(),
        permissions: permissions.iter().map(ToString::to_string).collect(),
        subscribes: None,
    }
}

struct World {
    dir: tempfile::TempDir,
    store: Store,
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                     (1, 'owner', 'human', 'owner'),
                     (2, 'member', 'human', 'member');",
            )?;
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_issue_type(tx, 1, "TRK", "Task")?;
            Ok(())
        })
        .await
        .unwrap();
    World { dir, store }
}

async fn register(w: &World, m: Manifest) -> extensions::NewExtension {
    w.store
        .write(move |tx| extensions::register(tx, 10, &owner(), &m, Start::Beginning))
        .await
        .unwrap()
}

async fn all_events(store: &Store) -> Vec<Event> {
    store
        .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
}

async fn checks_green(store: &Store) {
    let report = store.read(|c| Ok(invariants::check(c))).await.unwrap();
    assert!(report.ok(), "{:#?}", report.failed());
}

async fn replay_agrees(store: &Store) {
    let log = all_events(store).await;
    let from_log = replay::replay(&log).unwrap();
    let from_tables = store.read(replay::table_snapshot).await.unwrap();
    assert_eq!(replay::diff(&from_log, &from_tables), Vec::<String>::new());
}

async fn grant(w: &World, user_id: i64) -> extensions::Grant {
    w.store
        .read(move |c| extensions::grant_of(c, user_id))
        .await
        .unwrap()
        .expect("an extension")
}

#[test]
fn manifests_are_checked_and_normalised() {
    let ok = manifest(
        "sample-thanks",
        &["issues.read", "events.read", "issues.read"],
    );
    let checked = extensions::validate_manifest(&ok).unwrap();
    assert_eq!(checked.permissions, ["events.read", "issues.read"]);

    for bad in [
        "",
        "Upper",
        "1abc",
        "with space",
        "under_score",
        "trail-",
        "dou--ble",
        &"a".repeat(41),
    ] {
        let err = extensions::validate_manifest(&manifest(bad, &[])).unwrap_err();
        assert!(matches!(rejection(err), Rejection::Invalid(_)), "{bad:?}");
    }
    for bad in ["", "1", "1.2", "1.2.x", "v1.2.3", "1.2.3 beta", "1..3"] {
        let mut m = manifest("ext", &[]);
        m.version = bad.into();
        assert!(extensions::validate_manifest(&m).is_err(), "{bad:?}");
    }
    for good in ["0.1.0", "1.2.3-beta.1", "10.20.30+build.5"] {
        let mut m = manifest("ext", &[]);
        m.version = good.into();
        assert!(extensions::validate_manifest(&m).is_ok(), "{good:?}");
    }

    let mut m = manifest("ext", &[]);
    m.api_version = 2;
    let Rejection::Invalid(why) = rejection(extensions::validate_manifest(&m).unwrap_err()) else {
        panic!("invalid");
    };
    assert!(why.contains("api_version 2") && why.contains('1'), "{why}");

    let err = extensions::validate_manifest(&manifest("ext", &["issues.read", "issues.nuke"]))
        .unwrap_err();
    let Rejection::Invalid(why) = rejection(err) else {
        panic!("invalid");
    };
    assert!(
        why.contains("issues.nuke") && why.contains("events.read"),
        "{why}"
    );
}

#[test]
fn subscriptions_must_be_kinds_the_extension_may_read() {
    let with = |subscribes: &[&str], permissions: &[&str]| {
        let mut m = manifest("ext", permissions);
        m.subscribes = Some(subscribes.iter().map(ToString::to_string).collect());
        extensions::validate_manifest(&m)
    };
    assert!(
        with(
            &["issue.moved", "comment.*"],
            &["events.read", "issues.read", "comments.read"]
        )
        .is_ok()
    );
    // Not a kind extensions are ever sent.
    assert!(with(&["key.created"], &["events.read", "issues.read"]).is_err());
    assert!(with(&["user.*"], &["events.read", "issues.read"]).is_err());
    // Malformed.
    assert!(with(&["issue"], &["events.read", "issues.read"]).is_err());
    assert!(with(&["Issue.moved"], &["events.read", "issues.read"]).is_err());
    // Readable kind, but the permission is missing.
    assert!(with(&["comment.created"], &["events.read", "issues.read"]).is_err());
    assert!(
        with(&["issue.moved"], &["issues.read"]).is_err(),
        "needs events.read"
    );
    // A kind that does not exist.
    assert!(with(&["issue.bogus"], &["events.read", "issues.read"]).is_err());
}

#[tokio::test]
async fn registration_creates_the_record_user_key_cursor_and_event_together() {
    let w = world().await;
    let made = register(
        &w,
        manifest("sample-thanks", &["events.read", "issues.read"]),
    )
    .await;
    assert!(made.key.starts_with(auth::KEY_PREFIX));
    assert_eq!(made.extension.name, "sample-thanks");
    assert!(made.extension.enabled);
    assert_eq!(made.cursor.last_event_id, 0, "Start::Beginning");

    // The key works and acts as the extension, a distinct kind of actor.
    let key = made.key.clone();
    let found = w
        .store
        .read(move |c| auth::authenticate_key(c, 20, &key))
        .await
        .unwrap()
        .expect("the key authenticates");
    assert_eq!(found.principal.user_id, made.extension.user_id);
    assert_eq!(found.principal.role, Role::Agent);
    let uid = made.extension.user_id;
    let user = w.store.read(move |c| auth::get_user(c, uid)).await.unwrap();
    assert_eq!(user.kind, "extension");
    assert_eq!(user.name, "sample-thanks");

    // Only a hash is stored; nothing in the tables or the log holds the key.
    let key = made.key.clone();
    let hash = w
        .store
        .read(move |c| {
            Ok(c.query_row(
                "SELECT key_hash FROM api_key WHERE user_id = ?1",
                [uid],
                |r| r.get::<_, String>(0),
            )?)
        })
        .await
        .unwrap();
    assert_eq!(hash, auth::sha256_hex(&key));
    assert_ne!(hash, key);
    let log = serde_json::to_string(&all_events(&w.store).await).unwrap();
    assert!(!log.contains(&key), "the key must not be in any event");
    assert!(!log.contains(&key[4..]), "nor its secret part");
    let shown = serde_json::to_string(&made.extension).unwrap();
    assert!(!shown.contains(&key));
    assert!(!format!("{made:?}").contains(&key), "Debug hides the key");

    // The event names the extension and is by the owner.
    let registered: Vec<Event> = all_events(&w.store)
        .await
        .into_iter()
        .filter(|e| e.kind == "extension.registered")
        .collect();
    assert_eq!(registered.len(), 1);
    assert_eq!(registered[0].actor, Some(1));
    assert_eq!(registered[0].payload["name"], "sample-thanks");
    assert_eq!(
        registered[0].payload["permissions"],
        serde_json::json!(["events.read", "issues.read"])
    );

    checks_green(&w.store).await;
    replay_agrees(&w.store).await;
}

#[tokio::test]
async fn only_the_owner_registers_and_names_are_unique() {
    let w = world().await;
    let err = w
        .store
        .write(|tx| extensions::register(tx, 10, &member(), &manifest("ext", &[]), Start::Latest))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Forbidden(_)));
    register(&w, manifest("ext", &[])).await;
    let err = w
        .store
        .write(|tx| extensions::register(tx, 11, &owner(), &manifest("ext", &[]), Start::Latest))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));
    // A person with the same name is in the way as well.
    let err = w
        .store
        .write(|tx| extensions::register(tx, 12, &owner(), &manifest("owner", &[]), Start::Latest))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));
    // Nothing half done is left behind by the refusals.
    let counts = w
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT (SELECT COUNT(*) FROM extension), (SELECT COUNT(*) FROM api_key),
                        (SELECT COUNT(*) FROM consumer_cursor)",
                [],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )?)
        })
        .await
        .unwrap();
    assert_eq!(counts, (1, 1, 1));
    // An agent or an extension cannot even look.
    let agent = Principal {
        user_id: 9,
        role: Role::Agent,
        scope: Scope::Write,
    };
    let err = w
        .store
        .read(move |c| extensions::list_extensions(c, &agent))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Forbidden(_)));
    let listed = w
        .store
        .read(|c| extensions::list_extensions(c, &member()))
        .await
        .unwrap();
    assert_eq!(listed.len(), 1);
}

/// Creates an issue, a comment-free move and a key event, so the log holds
/// kinds an extension may read and kinds it may not.
async fn mixed_log(w: &World) {
    w.store
        .write(|tx| {
            issues::create_issue(
                tx,
                20,
                "TRK",
                NewIssue {
                    title: "one".into(),
                    ..NewIssue::default()
                },
            )?;
            auth::create_key(tx, 21, &owner(), 1, "personal", Scope::Read)?;
            Ok(())
        })
        .await
        .unwrap();
}

#[tokio::test]
async fn events_arrive_in_a_stable_envelope_and_only_the_readable_ones() {
    let w = world().await;
    let made = register(&w, manifest("reader", &["events.read", "issues.read"])).await;
    mixed_log(&w).await;
    let g = grant(&w, made.extension.user_id).await;

    let delivery = w
        .store
        .read({
            let g = g.clone();
            move |c| extensions::deliver(c, &g, None, None)
        })
        .await
        .unwrap();
    assert_eq!(delivery.api_version, 1);
    let kinds: Vec<&str> = delivery.events.iter().map(|e| e.kind.as_str()).collect();
    // The project and the type were created before registration with Start::Beginning.
    assert!(kinds.contains(&"issue.created"), "{kinds:?}");
    assert!(kinds.contains(&"project.created"), "{kinds:?}");
    for hidden in ["key.created", "user.created", "extension.registered"] {
        assert!(
            !kinds.contains(&hidden),
            "{hidden} must not be delivered: {kinds:?}"
        );
    }
    let issue = delivery
        .events
        .iter()
        .find(|e| e.kind == "issue.created")
        .unwrap();
    assert_eq!(issue.api_version, 1);
    assert_eq!(issue.project.as_deref(), Some("TRK"));
    assert_eq!(issue.subject.kind, "issue");
    assert_eq!(issue.time, 20);
    let actor = issue.actor.as_ref().expect("an actor");
    assert!(!actor.name.is_empty() && actor.kind == "human");
    let as_json = serde_json::to_value(issue).unwrap();
    for field in [
        "id",
        "kind",
        "time",
        "actor",
        "subject",
        "payload",
        "api_version",
    ] {
        assert!(as_json.get(field).is_some(), "envelope field {field}");
    }
    // The last event of the log is a key event the extension is not sent; `through` still passes it.
    let newest = w.store.read(events::latest_event_id).await.unwrap();
    assert_eq!(delivery.through, newest);
    assert!(!delivery.more);
}

#[tokio::test]
async fn permissions_and_subscriptions_decide_which_kinds_are_delivered() {
    let w = world().await;
    // Without issues.read nothing about issues is sent, even with events.read.
    let none = register(&w, manifest("blind", &["events.read"])).await;
    let mut narrow = manifest("narrow", &["events.read", "issues.read"]);
    narrow.subscribes = Some(vec!["issue.created".into()]);
    let narrow = register(&w, narrow).await;
    // issues.read without events.read: no feed at all.
    let silent = register(&w, manifest("silent", &["issues.read"])).await;
    mixed_log(&w).await;

    for (ext, expected) in [(&none, 0), (&silent, 0)] {
        let g = grant(&w, ext.extension.user_id).await;
        let d = w
            .store
            .read(move |c| extensions::deliver(c, &g, None, None))
            .await
            .unwrap();
        assert_eq!(d.events.len(), expected, "{}", ext.extension.name);
        assert!(d.through > 0, "hidden events are still passed over");
    }
    let g = grant(&w, narrow.extension.user_id).await;
    let d = w
        .store
        .read(move |c| extensions::deliver(c, &g, None, None))
        .await
        .unwrap();
    assert!(!d.events.is_empty());
    assert!(d.events.iter().all(|e| e.kind == "issue.created"));
}

#[tokio::test]
async fn the_cursor_moves_only_on_ack_and_delivery_repeats_until_then() {
    let w = world().await;
    let made = register(&w, manifest("reader", &["events.read", "issues.read"])).await;
    mixed_log(&w).await;
    let g = grant(&w, made.extension.user_id).await;

    let poll = |limit: Option<i64>, after: Option<i64>| {
        let g = g.clone();
        let store = w.store.clone();
        async move {
            store
                .read(move |c| extensions::deliver(c, &g, after, limit))
                .await
                .unwrap()
        }
    };
    let first = poll(Some(1), None).await;
    assert_eq!(first.events.len(), 1);
    assert!(first.more);
    // At-least-once: polling again without an ack gives the same events.
    let again = poll(Some(1), None).await;
    assert_eq!(first.events[0].id, again.events[0].id);
    assert_eq!(again.cursor.last_event_id, 0);

    // Acknowledging moves the cursor; the next page starts after it.
    let g2 = g.clone();
    let through = first.through;
    let cursor = w
        .store
        .write(move |tx| extensions::ack(tx, 30, &g2, through))
        .await
        .unwrap();
    assert_eq!(cursor.last_event_id, through);
    let next = poll(Some(1), None).await;
    assert!(next.events[0].id > first.events[0].id);
    // `after` reads from anywhere without touching the stored cursor.
    let replay_all = poll(None, Some(0)).await;
    assert_eq!(replay_all.events[0].id, first.events[0].id);
    assert_eq!(poll(Some(1), None).await.cursor.last_event_id, through);

    // Acknowledging backwards changes nothing; beyond the log is refused.
    let g3 = g.clone();
    let cursor = w
        .store
        .write(move |tx| extensions::ack(tx, 31, &g3, 0))
        .await
        .unwrap();
    assert_eq!(cursor.last_event_id, through);
    let g4 = g.clone();
    let err = w
        .store
        .write(move |tx| extensions::ack(tx, 32, &g4, 1_000_000))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Invalid(_)));

    // Drain with acks until nothing is left.
    loop {
        let page = poll(Some(2), None).await;
        let up_to = page.through;
        let g5 = g.clone();
        w.store
            .write(move |tx| extensions::ack(tx, 40, &g5, up_to))
            .await
            .unwrap();
        if !page.more {
            break;
        }
    }
    let done = poll(None, None).await;
    assert!(done.events.is_empty() && !done.more);
}

#[tokio::test]
async fn the_cursor_survives_a_restart() {
    let w = world().await;
    let made = register(&w, manifest("reader", &["events.read", "issues.read"])).await;
    mixed_log(&w).await;
    let g = grant(&w, made.extension.user_id).await;
    let newest = w.store.read(events::latest_event_id).await.unwrap();
    let g2 = g.clone();
    w.store
        .write(move |tx| extensions::ack(tx, 30, &g2, newest))
        .await
        .unwrap();
    let path = w.dir.path().join("test.db");
    w.store.close().await;
    let reopened = Store::open(&path).unwrap();
    let d = reopened
        .read(move |c| extensions::deliver(c, &g, None, None))
        .await
        .unwrap();
    assert_eq!(d.cursor.last_event_id, newest);
    assert!(d.events.is_empty());
}

#[tokio::test]
async fn a_run_of_unreadable_events_does_not_stall_the_cursor() {
    let w = world().await;
    let made = register(&w, manifest("reader", &["events.read", "comments.read"])).await;
    // More hidden events than one scan batch holds.
    w.store
        .write(|tx| {
            for n in 0..(events::MAX_LIMIT + 10) {
                auth::create_key(tx, 50, &owner(), 1, &format!("k{n}"), Scope::Read)?;
            }
            Ok(())
        })
        .await
        .unwrap();
    let g = grant(&w, made.extension.user_id).await;
    let d = w
        .store
        .read(move |c| extensions::deliver(c, &g, None, None))
        .await
        .unwrap();
    assert!(d.events.is_empty());
    assert!(
        d.through >= events::MAX_LIMIT,
        "it looked past a whole batch: {}",
        d.through
    );
}

#[tokio::test]
async fn disabling_stops_the_key_keeps_the_cursor_and_enabling_restores_it() {
    let w = world().await;
    let made = register(&w, manifest("ext", &["events.read", "issues.read"])).await;
    let id = made.extension.id;
    let key = made.key.clone();
    let authenticates = |store: Store, key: String| async move {
        store
            .read(move |c| auth::authenticate_key(c, 20, &key))
            .await
            .unwrap()
            .is_some()
    };
    assert!(authenticates(w.store.clone(), key.clone()).await);

    let off = w
        .store
        .write(move |tx| extensions::set_enabled(tx, 60, &owner(), id, false))
        .await
        .unwrap();
    assert!(!off.enabled);
    assert!(
        !authenticates(w.store.clone(), key.clone()).await,
        "a disabled extension's key finds nothing"
    );
    let cursor = w
        .store
        .read(|c| events::get_cursor(c, "extension.ext"))
        .await
        .unwrap();
    assert_eq!(cursor.last_event_id, 0, "the cursor is kept");

    // Repeating changes nothing and writes no second event.
    w.store
        .write(move |tx| extensions::set_enabled(tx, 61, &owner(), id, false))
        .await
        .unwrap();
    let on = w
        .store
        .write(move |tx| extensions::set_enabled(tx, 62, &owner(), id, true))
        .await
        .unwrap();
    assert!(on.enabled);
    assert!(authenticates(w.store.clone(), key).await);
    let kinds: Vec<String> = all_events(&w.store)
        .await
        .into_iter()
        .map(|e| e.kind)
        .filter(|k| k.starts_with("extension."))
        .collect();
    assert_eq!(
        kinds,
        [
            "extension.registered",
            "extension.disabled",
            "extension.enabled"
        ]
    );
    let err = w
        .store
        .write(move |tx| extensions::set_enabled(tx, 63, &member(), id, false))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Forbidden(_)));
    checks_green(&w.store).await;
    replay_agrees(&w.store).await;
}

#[tokio::test]
async fn updating_the_manifest_needs_a_new_version_and_records_it() {
    let w = world().await;
    let made = register(
        &w,
        manifest("ext", &["events.read", "issues.read", "issues.write"]),
    )
    .await;
    let id = made.extension.id;

    let mut next = manifest("ext", &["events.read", "issues.read"]);
    next.version = "1.1.0".into();
    let n = next.clone();
    let updated = w
        .store
        .write(move |tx| extensions::update_manifest(tx, 70, &owner(), id, &n))
        .await
        .unwrap();
    assert_eq!(updated.version, "1.1.0");
    assert_eq!(updated.permissions, ["events.read", "issues.read"]);
    assert_eq!(
        updated.user_id, made.extension.user_id,
        "same user, same key"
    );
    let g = grant(&w, made.extension.user_id).await;
    assert!(!g.may("issues.write"), "narrower permissions apply at once");

    let event = all_events(&w.store)
        .await
        .into_iter()
        .find(|e| e.kind == "extension.updated")
        .expect("an update event");
    assert_eq!(event.payload["version"], "1.1.0");
    assert_eq!(event.payload["previous_version"], "1.0.0");

    // Same version: refused. Renamed: refused.
    let n = next.clone();
    let err = w
        .store
        .write(move |tx| extensions::update_manifest(tx, 71, &owner(), id, &n))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));
    let mut renamed = next;
    renamed.version = "2.0.0".into();
    renamed.name = "other".into();
    let err = w
        .store
        .write(move |tx| extensions::update_manifest(tx, 72, &owner(), id, &renamed))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Invalid(_)));
    checks_green(&w.store).await;
    replay_agrees(&w.store).await;
}

#[tokio::test]
async fn rotating_replaces_the_key_and_keeps_the_extension() {
    let w = world().await;
    let made = register(&w, manifest("ext", &["events.read"])).await;
    let id = made.extension.id;
    let fresh = w
        .store
        .write(move |tx| extensions::rotate_key(tx, 80, &owner(), id))
        .await
        .unwrap();
    assert_ne!(fresh.key, made.key);
    let (old, new) = (made.key.clone(), fresh.key.clone());
    let (old_works, new_works) = w
        .store
        .read(move |c| {
            Ok((
                auth::authenticate_key(c, 90, &old)?.is_some(),
                auth::authenticate_key(c, 90, &new)?.is_some(),
            ))
        })
        .await
        .unwrap();
    assert!(!old_works && new_works);
}

#[tokio::test]
async fn deleting_revokes_the_key_removes_the_cursor_and_frees_the_name() {
    let w = world().await;
    let made = register(&w, manifest("ext", &["events.read", "issues.read"])).await;
    let id = made.extension.id;
    w.store
        .write(move |tx| extensions::delete(tx, 90, &owner(), id))
        .await
        .unwrap();

    let key = made.key.clone();
    let works = w
        .store
        .read(move |c| Ok(auth::authenticate_key(c, 91, &key)?.is_some()))
        .await
        .unwrap();
    assert!(!works);
    let err = w
        .store
        .read(|c| events::get_cursor(c, "extension.ext"))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::NotFound(_)));
    let err = w
        .store
        .read(move |c| extensions::get_extension(c, id))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::NotFound(_)));
    // Past events keep their actor; the name can be registered again.
    let again = register(&w, manifest("ext", &["events.read"])).await;
    assert_ne!(again.extension.user_id, made.extension.user_id);
    let kinds: Vec<String> = all_events(&w.store)
        .await
        .into_iter()
        .map(|e| e.kind)
        .filter(|k| k.starts_with("extension."))
        .collect();
    assert_eq!(
        kinds,
        [
            "extension.registered",
            "extension.deleted",
            "extension.registered"
        ]
    );
    checks_green(&w.store).await;
    replay_agrees(&w.store).await;
}

#[tokio::test]
async fn an_extensions_cursor_cannot_be_deleted_as_a_plain_consumer() {
    let w = world().await;
    register(&w, manifest("ext", &["events.read"])).await;
    let err = w
        .store
        .write(|tx| events::delete_consumer(tx, "extension.ext"))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));
    assert!(
        w.store
            .read(|c| events::get_cursor(c, "extension.ext"))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn what_an_extension_does_is_recorded_under_its_own_name() {
    let w = world().await;
    let made = register(&w, manifest("ext", &["events.read", "issues.write"])).await;
    let actor = Principal {
        user_id: made.extension.user_id,
        role: Role::Agent,
        scope: Scope::Write,
    };
    w.store
        .write(move |tx| {
            crate::issues::create_issue(
                tx,
                100,
                &actor,
                "TRK",
                NewIssue {
                    title: "from the extension".into(),
                    ..NewIssue::default()
                },
            )
        })
        .await
        .unwrap();
    let uid = made.extension.user_id;
    let events: Vec<Event> = all_events(&w.store)
        .await
        .into_iter()
        .filter(|e| e.kind == "issue.created")
        .collect();
    assert_eq!(events[0].actor, Some(uid));
    let (name, kind) = w
        .store
        .read(move |c| {
            let user = auth::get_user(c, uid)?;
            Ok((user.name, user.kind))
        })
        .await
        .unwrap();
    assert_eq!((name.as_str(), kind.as_str()), ("ext", "extension"));
}

#[tokio::test]
async fn a_backup_counts_the_extension_table() {
    let w = world().await;
    register(&w, manifest("ext", &["events.read"])).await;
    let backups = w.dir.path().join("backups");
    let (path, manifest) = snapshot::take(&w.dir.path().join("test.db"), &backups).unwrap();
    assert_eq!(manifest.tables.get("extension"), Some(&1));
    assert_eq!(manifest.schema_version, crate::latest_version());
    snapshot::verify(&path).unwrap();
}

#[test]
fn every_permission_in_the_catalogue_is_documented() {
    let docs = include_str!("../../../docs/extensions.md");
    for (name, _) in extensions::PERMISSIONS {
        assert!(
            docs.contains(&format!("`{name}`")),
            "docs/extensions.md lacks {name}"
        );
    }
}
