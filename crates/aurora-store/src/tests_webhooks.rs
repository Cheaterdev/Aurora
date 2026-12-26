//! Webhooks: URLs and addresses, the manifest of rules, the consumer's
//! exactly-once delivery rows, retries and the failure count, the delivery log,
//! retention, replay and backups.

use crate::auth::{Principal, Role, Scope};
use crate::events::{self, Event, EventFilter};
use crate::extensions::{self, Manifest};
use crate::invariants;
use crate::projects::Rejection;
use crate::replay;
use crate::snapshot;
use crate::tests_support::issues::{self, NewIssue};
use crate::tests_support::projects;
use crate::webhooks::{
    self, NewWebhook, Retry, Tried, TryOutcome, UrlPolicy, WebhookPatch, WithSecret,
};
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

fn agent() -> Principal {
    Principal {
        user_id: 3,
        role: Role::Agent,
        scope: Scope::Write,
    }
}

fn rejection(err: StoreError) -> Rejection {
    match err {
        StoreError::Rejected(r) => r,
        other => panic!("expected a rejection, got {other}"),
    }
}

struct World {
    store: Store,
    dir: tempfile::TempDir,
}

async fn world() -> World {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("test.db")).unwrap();
    store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                     (1, 'owner', 'human', 'owner'),
                     (2, 'member', 'human', 'member'),
                     (3, 'robot', 'agent', 'agent');",
            )?;
            projects::create_project(tx, 1, "TRK", "Tracker", None)?;
            projects::create_issue_type(tx, 1, "TRK", "Task")?;
            projects::create_project(tx, 1, "OTH", "Other", None)?;
            projects::create_issue_type(tx, 1, "OTH", "Task")?;
            Ok(())
        })
        .await
        .unwrap();
    World { dir, store }
}

fn new_hook(name: &str, kinds: &[&str]) -> NewWebhook {
    NewWebhook {
        name: name.into(),
        url: "https://hooks.example.com/aurora?token=abc".into(),
        kinds: kinds.iter().map(ToString::to_string).collect(),
        enabled: None,
    }
}

async fn create(w: &World, project: &'static str, hook: NewWebhook) -> WithSecret {
    w.store
        .write(move |tx| webhooks::create(tx, 10, &owner(), project, hook, &UrlPolicy::default()))
        .await
        .unwrap()
}

async fn make_issue(w: &World, project: &'static str, title: &'static str, now: i64) {
    w.store
        .write(move |tx| {
            issues::create_issue(
                tx,
                now,
                project,
                NewIssue {
                    title: title.into(),
                    ..NewIssue::default()
                },
            )?;
            Ok(())
        })
        .await
        .unwrap();
}

async fn step_all(w: &World, now: i64) -> usize {
    let mut passes = 0;
    loop {
        let more = w
            .store
            .write(move |tx| webhooks::step(tx, now))
            .await
            .unwrap();
        if !more {
            return passes;
        }
        passes += 1;
    }
}

async fn all_events(store: &Store) -> Vec<Event> {
    store
        .read(|c| events::read_events(c, 0, Some(500), &EventFilter::default()))
        .await
        .unwrap()
}

async fn count(store: &Store, sql: &'static str) -> i64 {
    store
        .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
        .await
        .unwrap()
}

async fn claim(w: &World, now: i64) -> Vec<webhooks::Due> {
    w.store
        .write(move |tx| webhooks::claim_due(tx, now, 100, 60_000, 24 * 3_600_000))
        .await
        .unwrap()
}

fn failed(status: Option<u16>) -> Tried {
    Tried {
        outcome: TryOutcome::Failed,
        status,
        duration_ms: 5,
        response: "no".into(),
        error: "boom".into(),
        permanent: false,
    }
}

fn delivered() -> Tried {
    Tried {
        outcome: TryOutcome::Ok,
        status: Some(200),
        duration_ms: 5,
        response: "ok".into(),
        error: String::new(),
        permanent: false,
    }
}

async fn record(
    w: &World,
    now: i64,
    delivery: i64,
    tried: Tried,
    retry: &Retry,
) -> webhooks::Settled {
    let retry = retry.clone();
    w.store
        .write(move |tx| webhooks::record_attempt(tx, now, delivery, &tried, &retry, 0.0))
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

// ---- URLs and addresses ----

#[test]
fn urls_are_taken_apart_and_bad_ones_refused() {
    let u = webhooks::parse_url("https://Hooks.Example.com:8443/a/b?x=1").unwrap();
    assert_eq!(
        (u.https, u.host.as_str(), u.port, u.path_and_query.as_str()),
        (true, "hooks.example.com", 8443, "/a/b?x=1")
    );
    let u = webhooks::parse_url("http://127.0.0.1:9000").unwrap();
    assert_eq!(
        (u.https, u.port, u.path_and_query.as_str()),
        (false, 9000, "/")
    );
    let u = webhooks::parse_url("https://[::1]/x").unwrap();
    assert_eq!((u.host.as_str(), u.port), ("::1", 443));
    let u = webhooks::parse_url("https://example.com?a=b").unwrap();
    assert_eq!(u.path_and_query, "/?a=b");

    for bad in [
        "",
        "ftp://example.com/",
        "https://user:pw@example.com/",
        "https://user@example.com/",
        "https://example.com/#frag",
        "https://exa mple.com/",
        "https:///path",
        "https://example.com:0/",
        "https://example.com:99999/",
        "https://exämple.com/",
        "https://-bad-.com/",
        "https://a..b/",
        "https://[::1/x",
        "https://[nope]/x",
        "example.com",
    ] {
        assert!(
            webhooks::parse_url(bad).is_err(),
            "{bad:?} should be refused"
        );
    }
    let long = format!("https://example.com/{}", "a".repeat(2100));
    assert!(webhooks::parse_url(&long).is_err());
}

#[test]
fn plain_http_is_only_for_localhost_unless_the_owner_allows_it() {
    let strict = UrlPolicy::default();
    assert!(webhooks::check_url("https://example.com/", &strict).is_ok());
    // Addresses every try would refuse are refused when saved, with the reason.
    for url in [
        "http://localhost:3000/",
        "https://app.localhost/",
        "http://127.0.0.1/",
        "http://[::1]/",
        "https://10.0.0.5/",
        "https://169.254.169.254/",
    ] {
        let err = webhooks::check_url(url, &strict).unwrap_err();
        assert!(err.to_string().contains("--webhook-allow-host"), "{url}");
    }
    let local = UrlPolicy {
        allow_insecure: false,
        allow_hosts: vec!["localhost".into(), "127.0.0.1".into()],
    };
    assert!(webhooks::check_url("http://localhost:3000/", &local).is_ok());
    assert!(webhooks::check_url("http://127.0.0.1/", &local).is_ok());
    assert!(webhooks::check_url("http://example.com/", &strict).is_err());
    assert!(webhooks::check_url("http://10.0.0.5/", &strict).is_err());
    let hosted = UrlPolicy {
        allow_insecure: false,
        allow_hosts: vec!["hooks.internal".into()],
    };
    assert!(webhooks::check_url("http://hooks.internal/x", &hosted).is_ok());
    assert!(webhooks::check_url("http://HOOKS.internal/x", &hosted).is_ok());
    assert!(webhooks::check_url("http://example.com/", &hosted).is_err());
    let loose = UrlPolicy {
        allow_insecure: true,
        allow_hosts: vec![],
    };
    assert!(webhooks::check_url("http://example.com/", &loose).is_ok());
}

#[test]
fn addresses_that_must_not_be_reached_are_named() {
    use std::net::IpAddr;
    for blocked in [
        "127.0.0.1",
        "127.8.8.8",
        "0.0.0.0",
        "10.1.2.3",
        "172.16.0.1",
        "172.31.255.255",
        "192.168.1.1",
        "169.254.169.254",
        "100.64.0.1",
        "224.0.0.1",
        "255.255.255.255",
        "240.0.0.1",
        "192.0.2.1",
        "::1",
        "::",
        "fd00:ec2::254",
        "fc00::1",
        "fe80::1",
        "ff02::1",
        "::ffff:10.0.0.1",
        "::ffff:127.0.0.1",
        "::ffff:169.254.169.254",
        "64:ff9b::a00:1",
        "2001:db8::1",
    ] {
        let ip: IpAddr = blocked.parse().unwrap();
        assert!(webhooks::blocked_address(ip).is_some(), "{blocked}");
    }
    for fine in [
        "8.8.8.8",
        "1.1.1.1",
        "172.32.0.1",
        "100.128.0.1",
        "2606:4700::1111",
        "::ffff:8.8.8.8",
    ] {
        let ip: IpAddr = fine.parse().unwrap();
        assert_eq!(webhooks::blocked_address(ip), None, "{fine}");
    }
}

#[test]
fn the_backoff_follows_the_schedule_and_stays_within_the_jitter() {
    let retry = Retry::default();
    let expected = [
        10_000, 30_000, 120_000, 600_000, 3_600_000, 21_600_000, 21_600_000,
    ];
    for (i, base) in expected.iter().enumerate() {
        let n = u32::try_from(i + 1).unwrap();
        assert_eq!(retry.delay_ms(n, 0.0), *base);
        assert_eq!(retry.delay_ms(n, 1.0), base + base / 5);
        assert_eq!(retry.delay_ms(n, -1.0), base - base / 5);
        assert_eq!(retry.delay_ms(n, 50.0), retry.delay_ms(n, 1.0), "clamped");
    }
}

// ---- the webhook itself ----

#[tokio::test]
async fn a_webhook_is_created_with_a_secret_shown_once_and_a_cursor() {
    let w = world().await;
    let made = create(
        &w,
        "TRK",
        new_hook("deploys", &["issue.*", "comment.created"]),
    )
    .await;
    assert!(made.secret.starts_with("whsec_") && made.secret.len() == 6 + 64);
    assert_eq!(made.webhook.kinds, ["comment.created", "issue.*"]);
    assert!(made.webhook.enabled);
    let id = made.webhook.id;

    let json = serde_json::to_string(&made).unwrap();
    assert!(json.contains(&made.secret), "shown once, in the answer");
    assert!(
        format!("{made:?}").contains("[redacted]") && !format!("{made:?}").contains(&made.secret)
    );

    let secret = made.secret.clone();
    let read = w
        .store
        .read(move |c| {
            let one = webhooks::get(c, &owner(), "TRK", id)?;
            let all = webhooks::list(c, &owner(), "TRK")?;
            Ok(serde_json::to_string(&(one, all))?)
        })
        .await
        .unwrap();
    assert!(!read.contains(&secret), "never in a read");

    let log = serde_json::to_string(&all_events(&w.store).await).unwrap();
    assert!(!log.contains(&secret), "never in an event");
    assert!(
        !log.contains("token=abc"),
        "the URL's query stays out of the log"
    );
    assert!(log.contains("hooks.example.com"));

    let cursor = w
        .store
        .read(move |c| events::get_cursor(c, &webhooks::cursor_name(id)))
        .await
        .unwrap();
    assert_eq!(cursor.name, format!("webhook.{id}"));
    checks_green(&w.store).await;
    replay_agrees(&w.store).await;
}

#[tokio::test]
async fn bad_webhooks_are_refused_with_a_reason() {
    let w = world().await;
    let policy = UrlPolicy::default();
    let try_create = |hook: NewWebhook| {
        let store = w.store.clone();
        let policy = policy.clone();
        async move {
            store
                .write(move |tx| webhooks::create(tx, 10, &owner(), "TRK", hook, &policy))
                .await
                .unwrap_err()
        }
    };
    for kinds in [
        vec!["nonsense"],
        vec!["user.created"],
        vec!["key.created"],
        vec!["webhook.ping"],
        vec!["automation.*"],
    ] {
        let err = try_create(new_hook("a", &kinds)).await;
        assert!(matches!(rejection(err), Rejection::Invalid(_)), "{kinds:?}");
    }
    let mut hook = new_hook("", &["issue.*"]);
    assert!(matches!(
        rejection(try_create(hook.clone()).await),
        Rejection::Invalid(_)
    ));
    hook.name = "ok".into();
    hook.url = "http://example.com/".into();
    assert!(matches!(
        rejection(try_create(hook.clone()).await),
        Rejection::Invalid(_)
    ));

    create(&w, "TRK", new_hook("same", &["issue.*"])).await;
    let err = try_create(new_hook("SAME", &["issue.*"])).await;
    assert!(matches!(rejection(err), Rejection::Conflict(_)));
    // The same name in another project is fine.
    create(&w, "OTH", new_hook("same", &["issue.*"])).await;
    assert_eq!(count(&w.store, "SELECT COUNT(*) FROM webhook").await, 2);
}

#[tokio::test]
async fn the_owner_manages_members_read_and_agents_are_refused() {
    let w = world().await;
    let made = create(&w, "TRK", new_hook("deploys", &["issue.*"])).await;
    let id = made.webhook.id;
    let policy = UrlPolicy::default();

    let member_read = w
        .store
        .read(move |c| {
            webhooks::list(c, &member(), "TRK")?;
            webhooks::get(c, &member(), "TRK", id)?;
            webhooks::list_deliveries(c, &member(), "TRK", id, None, None, None)?;
            Ok(())
        })
        .await;
    assert!(member_read.is_ok());

    let err = w
        .store
        .write(move |tx| {
            webhooks::create(
                tx,
                11,
                &member(),
                "TRK",
                new_hook("x", &["issue.*"]),
                &policy,
            )
        })
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Forbidden(_)));
    for attempt in 0..4 {
        let err = w
            .store
            .write(move |tx| match attempt {
                0 => webhooks::set_enabled(tx, 11, &member(), "TRK", id, false).map(|_| ()),
                1 => webhooks::delete(tx, 11, &member(), "TRK", id),
                2 => webhooks::rotate_secret(tx, 11, &member(), "TRK", id).map(|_| ()),
                _ => webhooks::ping(tx, 11, &member(), "TRK", id).map(|_| ()),
            })
            .await
            .unwrap_err();
        assert!(
            matches!(rejection(err), Rejection::Forbidden(_)),
            "{attempt}"
        );
    }

    let agent_read = w
        .store
        .read(move |c| webhooks::list(c, &agent(), "TRK").map(|_| ()))
        .await
        .unwrap_err();
    assert!(matches!(rejection(agent_read), Rejection::Forbidden(_)));
    let agent_write = w
        .store
        .write(move |tx| webhooks::set_enabled(tx, 11, &agent(), "TRK", id, false).map(|_| ()))
        .await
        .unwrap_err();
    assert!(matches!(rejection(agent_write), Rejection::Forbidden(_)));
    assert_eq!(count(&w.store, "SELECT enabled FROM webhook").await, 1);
}

#[tokio::test]
async fn an_extension_may_manage_webhooks_when_the_gate_lets_it() {
    let w = world().await;
    let ext = w
        .store
        .write(|tx| {
            extensions::register(
                tx,
                20,
                &owner(),
                &Manifest {
                    name: "hooker".into(),
                    version: "1.0.0".into(),
                    api_version: 1,
                    description: String::new(),
                    permissions: vec!["webhooks.manage".into()],
                    subscribes: None,
                },
                events::Start::Latest,
            )
        })
        .await
        .unwrap();
    let actor = Principal {
        user_id: ext.extension.user_id,
        role: Role::Agent,
        scope: Scope::Write,
    };
    let made = w
        .store
        .write(move |tx| {
            webhooks::create(
                tx,
                21,
                &actor,
                "TRK",
                new_hook("by-extension", &["issue.*"]),
                &UrlPolicy::default(),
            )
        })
        .await
        .unwrap();
    assert_eq!(made.webhook.created_by, ext.extension.user_id);
}

#[tokio::test]
async fn update_enable_rotate_and_delete_write_events_and_keep_replay_in_step() {
    let w = world().await;
    let made = create(&w, "TRK", new_hook("deploys", &["issue.*"])).await;
    let id = made.webhook.id;
    let first_secret = made.secret.clone();
    let policy = UrlPolicy::default();

    let updated = w
        .store
        .write(move |tx| {
            webhooks::update(
                tx,
                30,
                &owner(),
                "TRK",
                id,
                WebhookPatch {
                    name: Some("releases".into()),
                    url: Some("https://other.example.org/x".into()),
                    kinds: Some(vec!["issue.moved".into()]),
                },
                &policy,
            )
        })
        .await
        .unwrap();
    assert_eq!(
        (updated.name.as_str(), updated.kinds.clone()),
        ("releases", vec!["issue.moved".to_string()])
    );
    let events_before = all_events(&w.store).await.len();
    let same = w
        .store
        .write(move |tx| {
            webhooks::update(
                tx,
                31,
                &owner(),
                "TRK",
                id,
                WebhookPatch::default(),
                &UrlPolicy::default(),
            )
        })
        .await
        .unwrap();
    assert_eq!(same, updated);
    assert_eq!(
        all_events(&w.store).await.len(),
        events_before,
        "no change, no event"
    );

    let off = w
        .store
        .write(move |tx| webhooks::set_enabled(tx, 32, &owner(), "TRK", id, false))
        .await
        .unwrap();
    assert!(!off.enabled);
    w.store
        .write(move |tx| webhooks::set_enabled(tx, 33, &owner(), "TRK", id, false))
        .await
        .unwrap();
    let rotated = w
        .store
        .write(move |tx| webhooks::rotate_secret(tx, 34, &owner(), "TRK", id))
        .await
        .unwrap();
    assert_ne!(rotated.secret, first_secret);
    replay_agrees(&w.store).await;

    w.store
        .write(move |tx| webhooks::delete(tx, 35, &owner(), "TRK", id))
        .await
        .unwrap();
    assert_eq!(count(&w.store, "SELECT COUNT(*) FROM webhook").await, 0);
    assert_eq!(
        count(&w.store, "SELECT COUNT(*) FROM webhook_secret").await,
        0
    );
    assert_eq!(
        count(
            &w.store,
            "SELECT COUNT(*) FROM consumer_cursor WHERE name LIKE 'webhook.%'"
        )
        .await,
        0
    );
    let kinds: Vec<String> = all_events(&w.store)
        .await
        .into_iter()
        .map(|e| e.kind)
        .filter(|k| k.starts_with("webhook."))
        .collect();
    assert_eq!(
        kinds,
        [
            "webhook.created",
            "webhook.updated",
            "webhook.disabled",
            "webhook.secret_rotated",
            "webhook.deleted"
        ]
    );
    let log = serde_json::to_string(&all_events(&w.store).await).unwrap();
    assert!(!log.contains(&first_secret) && !log.contains(&rotated.secret));
    replay_agrees(&w.store).await;
    checks_green(&w.store).await;
}

#[tokio::test]
async fn the_consumer_endpoints_cannot_delete_a_webhook_cursor() {
    let w = world().await;
    let made = create(&w, "TRK", new_hook("deploys", &["issue.*"])).await;
    let name = webhooks::cursor_name(made.webhook.id);
    let err = w
        .store
        .write(move |tx| events::delete_consumer(tx, &name))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Conflict(_)));
}

// ---- the consumer: exactly-once delivery rows ----

#[tokio::test]
async fn each_matching_event_of_the_project_gets_one_delivery_row() {
    let w = world().await;
    let made = create(&w, "TRK", new_hook("issues", &["issue.created"])).await;
    make_issue(&w, "TRK", "one", 100).await;
    make_issue(&w, "TRK", "two", 101).await;
    make_issue(&w, "OTH", "elsewhere", 102).await;
    w.store
        .write(|tx| {
            crate::auth::create_key(tx, 103, &owner(), 1, "personal", Scope::Read)?;
            Ok(())
        })
        .await
        .unwrap();
    step_all(&w, 110).await;
    let rows: Vec<(String, i64)> = w
        .store
        .read(|c| {
            let mut stmt = c.prepare("SELECT kind, attempts FROM webhook_delivery ORDER BY id")?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
        .unwrap();
    assert_eq!(
        rows,
        [
            ("issue.created".to_string(), 0),
            ("issue.created".to_string(), 0)
        ]
    );

    // The cursor is at the end of the log.
    let id = made.webhook.id;
    let cursor = w
        .store
        .read(move |c| events::get_cursor(c, &webhooks::cursor_name(id)))
        .await
        .unwrap();
    let latest = w.store.read(events::latest_event_id).await.unwrap();
    assert_eq!(cursor.last_event_id, latest);
    assert_eq!(step_all(&w, 111).await, 0, "nothing more to do");
}

#[tokio::test]
async fn a_replayed_pass_creates_no_second_row() {
    let w = world().await;
    let made = create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    make_issue(&w, "TRK", "one", 100).await;
    make_issue(&w, "TRK", "two", 101).await;
    step_all(&w, 110).await;
    let before = count(&w.store, "SELECT COUNT(*) FROM webhook_delivery").await;
    assert_eq!(before, 2);

    // As after a crash between the rows and the cursor in two writes: the cursor
    // goes back and the same events are looked at again.
    let id = made.webhook.id;
    w.store
        .write(move |tx| {
            tx.execute(
                "UPDATE consumer_cursor SET last_event_id = 0 WHERE name = ?1",
                [webhooks::cursor_name(id)],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    assert!(step_all(&w, 120).await >= 1);
    assert_eq!(
        count(&w.store, "SELECT COUNT(*) FROM webhook_delivery").await,
        before
    );
}

#[tokio::test]
async fn a_switched_off_webhook_creates_nothing_and_does_not_replay_history_when_turned_on() {
    let w = world().await;
    let made = create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    let id = made.webhook.id;
    w.store
        .write(move |tx| webhooks::set_enabled(tx, 50, &owner(), "TRK", id, false))
        .await
        .unwrap();
    make_issue(&w, "TRK", "while off", 100).await;
    step_all(&w, 110).await;
    assert_eq!(
        count(&w.store, "SELECT COUNT(*) FROM webhook_delivery").await,
        0
    );

    make_issue(&w, "TRK", "just before on", 111).await;
    w.store
        .write(move |tx| webhooks::set_enabled(tx, 120, &owner(), "TRK", id, true))
        .await
        .unwrap();
    step_all(&w, 121).await;
    assert_eq!(
        count(&w.store, "SELECT COUNT(*) FROM webhook_delivery").await,
        0,
        "what happened while it was off is not sent"
    );
    make_issue(&w, "TRK", "after on", 130).await;
    step_all(&w, 131).await;
    assert_eq!(
        count(&w.store, "SELECT COUNT(*) FROM webhook_delivery").await,
        1
    );
}

#[tokio::test]
async fn a_new_webhook_starts_at_the_end_of_the_log() {
    let w = world().await;
    make_issue(&w, "TRK", "old", 100).await;
    create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    step_all(&w, 110).await;
    assert_eq!(
        count(&w.store, "SELECT COUNT(*) FROM webhook_delivery").await,
        0
    );
}

// ---- sending: claim, record, retry ----

async fn one_pending(w: &World) -> (i64, webhooks::Due) {
    make_issue(w, "TRK", "one", 100).await;
    step_all(w, 110).await;
    let due = claim(w, 110).await;
    assert_eq!(due.len(), 1);
    (due[0].delivery_id, due[0].clone())
}

#[tokio::test]
async fn a_claimed_delivery_is_leased_and_a_lost_one_comes_back() {
    let w = world().await;
    let made = create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    let (delivery, due) = one_pending(&w).await;
    assert_eq!((due.attempt, due.webhook_id), (1, made.webhook.id));
    assert_eq!(due.secret, made.secret);
    assert!(!format!("{due:?}").contains(&made.secret));
    assert!(
        claim(&w, 111).await.is_empty(),
        "leased: not handed out twice"
    );
    let again = claim(&w, 110 + 60_001).await;
    assert_eq!(
        again.iter().map(|d| d.delivery_id).collect::<Vec<_>>(),
        [delivery],
        "the sender died: it is claimed again after the lease"
    );
}

#[tokio::test]
async fn a_success_settles_the_delivery_and_clears_the_failure_count() {
    let w = world().await;
    let made = create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    let (delivery, _) = one_pending(&w).await;
    let retry = Retry::default();
    let settled = record(&w, 200, delivery, failed(Some(500)), &retry).await;
    assert_eq!(settled.state, "pending");
    let id = made.webhook.id;
    let got = w
        .store
        .read(move |c| webhooks::get(c, &owner(), "TRK", id))
        .await
        .unwrap();
    assert_eq!(got.consecutive_failures, 1);
    let settled = record(&w, 300, delivery, delivered(), &retry).await;
    assert_eq!(settled.state, "delivered");
    let got = w
        .store
        .read(move |c| webhooks::get(c, &owner(), "TRK", id))
        .await
        .unwrap();
    assert_eq!((got.consecutive_failures, got.pending), (0, 0));

    let detail = w
        .store
        .read(move |c| webhooks::get_delivery(c, &owner(), "TRK", id, delivery))
        .await
        .unwrap();
    assert_eq!(detail.delivery.state, "delivered");
    assert_eq!(detail.delivery.attempts, 2);
    assert_eq!(
        detail
            .attempt_log
            .iter()
            .map(|a| (a.attempt, a.outcome.as_str(), a.status))
            .collect::<Vec<_>>(),
        [(1, "failed", Some(500)), (2, "ok", Some(200))]
    );
    // A late result for a settled delivery changes nothing.
    let late = record(&w, 400, delivery, failed(Some(500)), &retry).await;
    assert_eq!(late.state, "delivered");
    assert_eq!(
        count(&w.store, "SELECT COUNT(*) FROM webhook_attempt").await,
        2
    );
}

#[tokio::test]
async fn failures_retry_with_backoff_and_stop_after_the_last_try() {
    let w = world().await;
    create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    let (delivery, _) = one_pending(&w).await;
    let retry = Retry::default();
    let mut now = 1_000;
    let waits = [10_000, 30_000, 120_000, 600_000, 3_600_000, 21_600_000];
    for (i, wait) in waits.iter().enumerate() {
        let settled = record(&w, now, delivery, failed(Some(503)), &retry).await;
        assert_eq!(settled.state, "pending", "try {}", i + 1);
        assert_eq!(settled.next_attempt, Some(now + wait), "try {}", i + 1);
        assert!(claim(&w, now + wait - 1).await.is_empty(), "not due early");
        let due = claim(&w, now + wait).await;
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].attempt, i64::try_from(i + 2).unwrap());
        now += wait;
    }
    let last = record(&w, now, delivery, failed(Some(503)), &retry).await;
    assert_eq!(last.state, "failed", "the seventh try is the last");
    assert_eq!(last.next_attempt, None);
    assert!(claim(&w, now + 10_000_000).await.is_empty());
    assert_eq!(
        count(&w.store, "SELECT COUNT(*) FROM webhook_attempt").await,
        7
    );
}

#[tokio::test]
async fn gone_stops_at_once_and_a_delivery_is_given_up_after_its_time_limit() {
    let w = world().await;
    create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    let (delivery, _) = one_pending(&w).await;
    let retry = Retry::default();
    let gone = record(&w, 200, delivery, failed(Some(410)), &retry).await;
    assert_eq!(gone.state, "failed");
    assert_eq!(
        count(&w.store, "SELECT enabled FROM webhook").await,
        1,
        "410 disables nothing"
    );

    // A second delivery whose next try would fall past the limit.
    make_issue(&w, "TRK", "two", 300).await;
    step_all(&w, 310).await;
    let due = claim(&w, 310).await;
    let second = due[0].delivery_id;
    let short = Retry {
        max_age_ms: 5_000,
        ..Retry::default()
    };
    let settled = record(&w, 311, second, failed(None), &short).await;
    assert_eq!(settled.state, "failed", "10 s later is past the 5 s limit");
}

#[tokio::test]
async fn a_delivery_that_waited_too_long_is_given_up_with_a_logged_reason() {
    let w = world().await;
    let made = create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    let (delivery, _) = one_pending(&w).await;
    let id = made.webhook.id;
    w.store
        .write(move |tx| webhooks::set_enabled(tx, 120, &owner(), "TRK", id, false))
        .await
        .unwrap();
    let day = 24 * 3_600_000;
    let due = w
        .store
        .write(move |tx| webhooks::claim_due(tx, 110 + day + 1, 10, 60_000, day))
        .await
        .unwrap();
    assert!(due.is_empty());
    let detail = w
        .store
        .read(move |c| webhooks::get_delivery(c, &owner(), "TRK", id, delivery))
        .await
        .unwrap();
    assert_eq!(detail.delivery.state, "failed");
    assert!(detail.attempt_log[0].error.contains("gave up"));
}

#[tokio::test]
async fn many_failures_in_a_row_switch_the_webhook_off_with_an_event() {
    let w = world().await;
    let made = create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    let (delivery, _) = one_pending(&w).await;
    let retry = Retry {
        disable_after: 3,
        max_attempts: 100,
        ..Retry::default()
    };
    assert!(
        !record(&w, 200, delivery, failed(None), &retry)
            .await
            .auto_disabled
    );
    assert!(
        !record(&w, 300, delivery, failed(None), &retry)
            .await
            .auto_disabled
    );
    let third = record(&w, 400, delivery, failed(None), &retry).await;
    assert!(third.auto_disabled);
    let id = made.webhook.id;
    let got = w
        .store
        .read(move |c| webhooks::get(c, &owner(), "TRK", id))
        .await
        .unwrap();
    assert!(!got.enabled);
    assert!(
        got.disabled_reason
            .unwrap()
            .contains("3 failed tries in a row")
    );
    let kinds: Vec<String> = all_events(&w.store)
        .await
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert!(kinds.contains(&"webhook.auto_disabled".to_string()));
    let off_event = all_events(&w.store)
        .await
        .into_iter()
        .find(|e| e.kind == "webhook.auto_disabled")
        .unwrap();
    assert_eq!(off_event.actor, None);
    replay_agrees(&w.store).await;
    checks_green(&w.store).await;

    // Its pending delivery waits; the webhook is off so nothing is handed out.
    assert!(claim(&w, 10_000_000).await.is_empty());
    // Turning it on clears the count and the reason.
    let on = w
        .store
        .write(move |tx| webhooks::set_enabled(tx, 500, &owner(), "TRK", id, true))
        .await
        .unwrap();
    assert_eq!(
        (on.enabled, on.consecutive_failures, on.disabled_reason),
        (true, 0, None)
    );
}

#[tokio::test]
async fn a_success_in_between_keeps_the_failure_count_from_adding_up() {
    let w = world().await;
    create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    let retry = Retry {
        disable_after: 3,
        ..Retry::default()
    };
    for round in 0..3_i64 {
        make_issue(&w, "TRK", "x", 100 + round).await;
        step_all(&w, 110 + round).await;
    }
    let due = claim(&w, 200).await;
    assert_eq!(due.len(), 3);
    let ids: Vec<i64> = due.iter().map(|d| d.delivery_id).collect();
    record(&w, 201, ids[0], failed(None), &retry).await;
    record(&w, 202, ids[1], failed(None), &retry).await;
    record(&w, 203, ids[2], delivered(), &retry).await;
    record(&w, 204, ids[0], failed(None), &retry).await;
    assert_eq!(count(&w.store, "SELECT enabled FROM webhook").await, 1);
    assert_eq!(
        count(&w.store, "SELECT consecutive_failures FROM webhook").await,
        1
    );
}

#[tokio::test]
async fn a_redelivery_makes_a_new_try_of_the_same_delivery_with_a_fresh_budget() {
    let w = world().await;
    let made = create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    let id = made.webhook.id;
    let (delivery, _) = one_pending(&w).await;
    let retry = Retry {
        max_attempts: 1,
        ..Retry::default()
    };
    assert_eq!(
        record(&w, 200, delivery, failed(Some(500)), &retry)
            .await
            .state,
        "failed"
    );

    let err = w
        .store
        .write(move |tx| webhooks::redeliver(tx, 300, &member(), "TRK", id, delivery))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Forbidden(_)));
    let again = w
        .store
        .write(move |tx| webhooks::redeliver(tx, 300, &owner(), "TRK", id, delivery))
        .await
        .unwrap();
    assert_eq!(
        (again.id, again.state.as_str(), again.finished),
        (delivery, "pending", None)
    );
    let err = w
        .store
        .write(move |tx| webhooks::redeliver(tx, 301, &owner(), "TRK", id, delivery))
        .await
        .unwrap_err();
    assert!(
        matches!(rejection(err), Rejection::Conflict(_)),
        "still waiting"
    );

    let due = claim(&w, 300).await;
    assert_eq!((due[0].delivery_id, due[0].attempt), (delivery, 2));
    assert_eq!(
        record(&w, 301, delivery, delivered(), &retry).await.state,
        "delivered"
    );
    let err = w
        .store
        .write(move |tx| webhooks::redeliver(tx, 302, &owner(), "TRK", id + 100, delivery))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::NotFound(_)));
}

#[tokio::test]
async fn a_ping_is_sent_even_when_the_webhook_is_off_and_is_not_a_subscribed_event() {
    let w = world().await;
    let made = create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    let id = made.webhook.id;
    w.store
        .write(move |tx| webhooks::set_enabled(tx, 50, &owner(), "TRK", id, false))
        .await
        .unwrap();
    let pinged = w
        .store
        .write(move |tx| webhooks::ping(tx, 60, &owner(), "TRK", id))
        .await
        .unwrap();
    assert_eq!(pinged.kind, "webhook.ping");
    step_all(&w, 61).await;
    assert_eq!(
        count(&w.store, "SELECT COUNT(*) FROM webhook_delivery").await,
        1,
        "the stepping consumer adds nothing for the ping event"
    );
    let due = claim(&w, 61).await;
    assert_eq!(due.len(), 1);
    let body = w
        .store
        .read(move |c| webhooks::body_for(c, due[0].event_id))
        .await
        .unwrap()
        .unwrap();
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(json["kind"], "webhook.ping");
    assert_eq!(json["api_version"], 1);
    assert_eq!(json["subject"]["kind"], "webhook");
    assert_eq!(json["actor"]["name"], "owner");
    assert_eq!(json["project"], "TRK");

    // Switched on, an event delivery is sent but a normal one is not claimed while off.
    make_issue(&w, "TRK", "x", 70).await;
    step_all(&w, 71).await;
    assert_eq!(
        count(&w.store, "SELECT COUNT(*) FROM webhook_delivery").await,
        1
    );
}

#[tokio::test]
async fn the_body_is_the_extension_envelope_of_the_event() {
    let w = world().await;
    create(&w, "TRK", new_hook("issues", &["issue.created"])).await;
    let (_, due) = one_pending(&w).await;
    let event_id = due.event_id;
    let body = w
        .store
        .read(move |c| webhooks::body_for(c, event_id))
        .await
        .unwrap()
        .unwrap();
    let json: serde_json::Value = serde_json::from_str(&body).unwrap();
    for field in [
        "id",
        "kind",
        "time",
        "actor",
        "subject",
        "project",
        "payload",
        "api_version",
    ] {
        assert!(json.get(field).is_some(), "{field} in {body}");
    }
    assert_eq!(json["kind"], "issue.created");
    assert_eq!(json["id"], event_id);
    assert!(
        w.store
            .read(|c| webhooks::body_for(c, 99_999))
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn the_delivery_log_pages_and_filters_by_state() {
    let w = world().await;
    let made = create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    let id = made.webhook.id;
    for n in 0..5 {
        make_issue(&w, "TRK", "x", 100 + n).await;
    }
    step_all(&w, 110).await;
    let due = claim(&w, 110).await;
    let retry = Retry::default();
    record(&w, 120, due[0].delivery_id, delivered(), &retry).await;
    record(&w, 121, due[1].delivery_id, failed(Some(410)), &retry).await;

    let list = |state: Option<&'static str>, before: Option<i64>, limit: Option<i64>| {
        let store = w.store.clone();
        async move {
            store
                .read(move |c| {
                    webhooks::list_deliveries(c, &member(), "TRK", id, state, before, limit)
                })
                .await
                .unwrap()
        }
    };
    assert_eq!(list(None, None, None).await.len(), 5);
    assert_eq!(list(Some("delivered"), None, None).await.len(), 1);
    assert_eq!(list(Some("failed"), None, None).await.len(), 1);
    assert_eq!(list(Some("pending"), None, None).await.len(), 3);
    let first = list(None, None, Some(2)).await;
    assert_eq!(first.len(), 2);
    assert!(first[0].id > first[1].id, "newest first");
    let next = list(None, Some(first[1].id), Some(10)).await;
    assert_eq!(next.len(), 3);
    assert!(next.iter().all(|d| d.id < first[1].id));
    let err = w
        .store
        .read(move |c| webhooks::list_deliveries(c, &member(), "TRK", id, Some("odd"), None, None))
        .await
        .unwrap_err();
    assert!(matches!(rejection(err), Rejection::Invalid(_)));
    let summary = first.last().unwrap();
    assert!(summary.last.is_none() || summary.attempts > 0);
}

// ---- retention, backups, answers kept short ----

#[tokio::test]
async fn long_responses_and_errors_are_cut_in_the_log() {
    let w = world().await;
    create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    let (delivery, _) = one_pending(&w).await;
    let long = Tried {
        outcome: TryOutcome::Failed,
        status: Some(500),
        duration_ms: 1,
        response: "é".repeat(5000),
        error: "x".repeat(2000),
        permanent: false,
    };
    record(&w, 200, delivery, long, &Retry::default()).await;
    let (response, error) = w
        .store
        .read(|c| {
            Ok(c.query_row(
                "SELECT length(CAST(response AS BLOB)), length(error) FROM webhook_attempt",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )?)
        })
        .await
        .unwrap();
    assert!(response <= 4096 && response > 4000, "{response}");
    assert_eq!(error, 500);
}

#[tokio::test]
async fn pruning_removes_old_settled_deliveries_and_their_tries_only() {
    let w = world().await;
    let made = create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    let id = made.webhook.id;
    for n in 0..3 {
        make_issue(&w, "TRK", "x", 100 + n).await;
    }
    step_all(&w, 110).await;
    let due = claim(&w, 110).await;
    let retry = Retry::default();
    record(&w, 1_000, due[0].delivery_id, delivered(), &retry).await;
    record(&w, 9_000, due[1].delivery_id, delivered(), &retry).await;
    // due[2] stays pending.

    let removed = w
        .store
        .write(|tx| webhooks::prune_log(tx, 5_000, 100))
        .await
        .unwrap();
    assert_eq!(removed, 1);
    assert_eq!(
        count(&w.store, "SELECT COUNT(*) FROM webhook_delivery").await,
        2
    );
    assert_eq!(
        count(&w.store, "SELECT COUNT(*) FROM webhook_attempt").await,
        1
    );
    let removed = w
        .store
        .write(|tx| webhooks::prune_log(tx, i64::MAX, 100))
        .await
        .unwrap();
    assert_eq!(removed, 1, "the pending one is never removed");
    let pending = w
        .store
        .read(move |c| webhooks::get(c, &owner(), "TRK", id))
        .await
        .unwrap()
        .pending;
    assert_eq!(pending, 1);
}

#[tokio::test]
async fn a_backup_counts_the_webhook_tables() {
    let w = world().await;
    create(&w, "TRK", new_hook("issues", &["issue.*"])).await;
    let (delivery, _) = one_pending(&w).await;
    record(&w, 200, delivery, delivered(), &Retry::default()).await;
    let backups = w.dir.path().join("backups");
    let (path, manifest) = snapshot::take(&w.dir.path().join("test.db"), &backups).unwrap();
    for (table, rows) in [
        ("webhook", 1),
        ("webhook_secret", 1),
        ("webhook_delivery", 1),
        ("webhook_attempt", 1),
    ] {
        assert_eq!(manifest.tables.get(table), Some(&rows), "{table}");
    }
    snapshot::verify(&path).unwrap();
}

#[tokio::test]
async fn a_database_with_data_migrates_to_the_webhook_tables() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    {
        let mut conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")
            .unwrap();
        let before = &crate::migrations::MIGRATIONS[..30];
        crate::migrations::migrate(&mut conn, before, 0).unwrap();
        conn.execute_batch(
            "INSERT INTO user (id, name, kind, role) VALUES (1, 'owner', 'human', 'owner');",
        )
        .unwrap();
    }
    let store = Store::open(&path).unwrap();
    assert_eq!(store.schema_version(), crate::latest_version());
    assert_eq!(count(&store, "SELECT COUNT(*) FROM webhook").await, 0);
    // The person and their own team.
    assert_eq!(count(&store, "SELECT COUNT(*) FROM user").await, 2);
}
