//! A team's base over REST: stored, read, approved and dropped.

use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::team_base::{self, NewBase};
use aurora_store::teams::Named;
use aurora_store::{Store, StoreError};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use crate::common;

const AGENT_KEY: &str = "aur_agent_key_for_tests_only_not_a_secret";
const SESSION: &str = "session-that-must-stay-private";
const BASE: &str = "/projects/TRK/teams/bot/base";

struct Server {
    addr: std::net::SocketAddr,
    store: Store,
    stop: Option<oneshot::Sender<()>>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.store.close_blocking();
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
    }
}

impl Server {
    async fn open(path: &std::path::Path) -> Server {
        let store = Store::open(path).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::spawn(aurora::serve(
            listener,
            store.clone(),
            async {
                let _ = stopped.await;
            },
            aurora::ShutdownHooks::new(),
        ));
        Server {
            addr,
            store,
            stop: Some(stop),
        }
    }

    async fn api(&self, key: &str, method: &str, path: &str, body: Value) -> (u16, Value) {
        let body = if body.is_null() {
            String::new()
        } else {
            body.to_string()
        };
        let request = format!(
            "{method} /api/v1{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
             Authorization: Bearer {key}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).await.unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        (
            status,
            serde_json::from_str(body.trim()).unwrap_or(Value::Null),
        )
    }

    async fn ok(&self, key: &str, method: &str, path: &str, body: Value) -> Value {
        let (status, reply) = self.api(key, method, path, body).await;
        assert!(
            (200..300).contains(&status),
            "{method} {path}: {status} {reply}"
        );
        assert!(!reply.to_string().contains(SESSION), "{reply}");
        reply
    }

    /// Stores a base as a build would: the engine taken, then the result.
    async fn build(&self, session: &'static str, map: &'static str) -> Result<i64, StoreError> {
        let owner = Principal {
            user_id: 1,
            role: Role::Owner,
            scope: Scope::Write,
        };
        self.store
            .write(move |tx| {
                let team = Named::Name("bot".into());
                let new = NewBase {
                    session_ref: session.into(),
                    map: map.into(),
                    commit: Some("abc123".into()),
                    standing_mark: "mark".into(),
                    tokens: 12_000,
                    computer: "desk".into(),
                    worker_id: None,
                    folder: "/work/trk".into(),
                    engine: team_base::engine(tx, "TRK", &team)?,
                };
                let bases = team_base::store(tx, 5, &owner, "TRK", &team, new)?;
                Ok(bases.waiting.or(bases.in_use).map_or(0, |base| base.id))
            })
            .await
    }

    async fn events(&self) -> Vec<(String, String)> {
        self.store
            .read(|c| {
                Ok(
                    c.prepare(
                        "SELECT kind, payload_json FROM event WHERE kind LIKE 'team.base_%'",
                    )?
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect::<Result<_, _>>()?,
                )
            })
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn a_person_reads_the_message_a_base_is_built_from() {
    let dir = tempfile::tempdir().unwrap();
    let s = Server::open(&dir.path().join("test.db")).await;
    let owner = common::owner_key(&s.store).await;
    s.ok(
        &owner,
        "POST",
        "/projects",
        json!({"key": "TRK", "name": "Tracker"}),
    )
    .await;
    let mut areas = Vec::new();
    for (name, owns, path) in [
        ("web", "the pages", "crates/web/src/lib.rs"),
        ("store", "the data file", "crates/store"),
        ("docs", "the manual", "docs"),
    ] {
        let area = s
            .ok(
                &owner,
                "POST",
                "/projects/TRK/contexts",
                json!({"name": name, "owns": owns, "paths": [path]}),
            )
            .await;
        areas.push(area["id"].clone());
    }
    for (name, owned) in [("bot", &areas[..2]), ("scout", &areas[..0])] {
        s.ok(
            &owner,
            "POST",
            "/teams",
            json!({"sort": "agent", "name": name, "command": "claude",
                   "projects": ["TRK"], "areas": owned}),
        )
        .await;
    }

    let path = format!("{BASE}/message");
    let first = s.ok(&owner, "GET", &path, Value::Null).await;
    let text = first["text"].as_str().unwrap();
    for part in [
        "### store\nIt owns: the data file\nIts folders: crates/store",
        "### web\nIt owns: the pages\nIts folders: crates/web/src",
        "## Other areas of this project\n- docs: the manual",
        "## How to work",
        "## Look around",
        "30000 tokens",
        "Never list files.",
    ] {
        assert!(text.contains(part), "{part}: {text}");
    }
    for card_step in ["move_issue", "add_comment", "lib.rs", "## Project rules"] {
        assert!(!text.contains(card_step), "{card_step}: {text}");
    }
    assert_eq!(first["token_cap"], 30_000);
    assert_eq!(s.ok(&owner, "GET", &path, Value::Null).await, first);

    let none = s
        .ok(
            &owner,
            "GET",
            "/projects/TRK/teams/scout/base/message",
            Value::Null,
        )
        .await;
    let text = none["text"].as_str().unwrap();
    assert!(
        text.contains("Your team owns no area of this project."),
        "{text}"
    );
    for part in ["- docs: the manual", "- store: the data file", "- web: "] {
        assert!(text.contains(part), "{part}: {text}");
    }

    s.ok(
        &owner,
        "PATCH",
        "/projects/TRK",
        json!({"rules": "Write tests first."}),
    )
    .await;
    let ruled = s.ok(&owner, "GET", &path, Value::Null).await;
    assert!(
        ruled["text"]
            .as_str()
            .unwrap()
            .contains("## Project rules\nWrite tests first.")
    );
    assert_ne!(ruled["mark"], first["mark"]);

    let web = format!("/projects/TRK/contexts/{}", areas[0]);
    s.ok(
        &owner,
        "PUT",
        &web,
        json!({"name": "web", "owns": "the website"}),
    )
    .await;
    let reworded = s.ok(&owner, "GET", &path, Value::Null).await;
    assert_ne!(reworded["mark"], ruled["mark"]);
}

#[tokio::test]
async fn a_base_is_stored_approved_replaced_and_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("test.db");
    let s = Server::open(&path).await;
    let owner = common::owner_key(&s.store).await;
    s.ok(
        &owner,
        "POST",
        "/projects",
        json!({"key": "TRK", "name": "Tracker"}),
    )
    .await;
    let area = s
        .ok(
            &owner,
            "POST",
            "/projects/TRK/contexts",
            json!({"name": "web"}),
        )
        .await;
    let bot = s
        .ok(
            &owner,
            "POST",
            "/teams",
            json!({"sort": "agent", "name": "bot", "command": "claude",
                   "projects": ["TRK"], "areas": [area["id"]]}),
        )
        .await;
    s.ok(
        &owner,
        "POST",
        "/teams",
        json!({"sort": "human", "name": "designers"}),
    )
    .await;
    let bot_user = bot["user_id"].as_i64().unwrap();
    s.store
        .write(move |tx| {
            tx.execute(
                "INSERT INTO api_key (user_id, name, prefix, key_hash, scope, created)
                 VALUES (?1, 'tests', 'aur_agen', ?2, 'write', 1)",
                aurora_store::rusqlite::params![
                    bot_user,
                    format!("{:x}", Sha256::digest(AGENT_KEY.as_bytes()))
                ],
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let empty = s.ok(&owner, "GET", BASE, Value::Null).await;
    assert_eq!(empty["in_use"], Value::Null);
    assert_eq!(empty["waiting"], Value::Null);
    let (status, _) = s
        .api(
            &owner,
            "GET",
            "/projects/TRK/teams/designers/base",
            Value::Null,
        )
        .await;
    assert_eq!(status, 422);

    let first = s.build(SESSION, "first map").await.unwrap();
    assert_eq!(s.build(SESSION, "first map").await.unwrap(), first);
    let read = s.ok(&owner, "GET", BASE, Value::Null).await;
    assert_eq!(read["waiting"]["map"], "first map");
    assert_eq!(read["waiting"]["tokens"], 12_000);
    assert_eq!(read["waiting"]["unusable"], Value::Null);
    assert_eq!(read["in_use"], Value::Null);

    for (method, path, body) in [
        ("GET", BASE.to_string(), Value::Null),
        ("GET", format!("{BASE}/message"), Value::Null),
        ("POST", format!("{BASE}/approve"), json!({"id": first})),
        ("DELETE", format!("{BASE}/{first}"), Value::Null),
    ] {
        let (status, reply) = s.api(AGENT_KEY, method, &path, body).await;
        assert_eq!(status, 403, "{method} {path}: {reply}");
    }

    let approve = format!("{BASE}/approve");
    for _ in 0..2 {
        let approved = s.ok(&owner, "POST", &approve, json!({"id": first})).await;
        assert_eq!(approved["in_use"]["id"], first);
        assert_eq!(approved["in_use"]["approved_by"]["user_id"], 1);
        assert_eq!(approved["waiting"], Value::Null);
    }

    let second = s.build("second-session", "second map").await.unwrap();
    let third = s.build("third-session", "third map").await.unwrap();
    let read = s.ok(&owner, "GET", BASE, Value::Null).await;
    assert_eq!(read["in_use"]["id"], first);
    assert_eq!(read["waiting"]["id"], third);
    let (status, _) = s.api(&owner, "POST", &approve, json!({"id": second})).await;
    assert_eq!(status, 409);

    drop(s);
    let s = Server::open(&path).await;
    let after = s.ok(&owner, "GET", BASE, Value::Null).await;
    assert_eq!(after, read);

    // A changed engine, in the registry or on the team's area.
    let agent = format!("/agents/{}", bot["agent_id"]);
    s.ok(&owner, "PATCH", &agent, json!({"args": ["--verbose"]}))
        .await;
    let link = format!(
        "/projects/TRK/contexts/{}/agents/{}",
        area["id"], bot["agent_id"]
    );
    s.ok(&owner, "PUT", &link, json!({"effort": "low"})).await;
    let changed = s.ok(&owner, "GET", BASE, Value::Null).await;
    for slot in ["in_use", "waiting"] {
        let why = changed[slot]["unusable"].as_str().unwrap();
        assert!(why.contains("(arguments, effort)"), "{why}");
    }
    let (status, _) = s.api(&owner, "POST", &approve, json!({"id": third})).await;
    assert_eq!(status, 409);

    let waiting = format!("{BASE}/{third}");
    for _ in 0..2 {
        let dropped = s.ok(&owner, "DELETE", &waiting, Value::Null).await;
        assert_eq!(dropped["waiting"], Value::Null);
        assert_eq!(dropped["in_use"]["id"], first);
    }
    let dropped = s
        .ok(&owner, "DELETE", &format!("{BASE}/{first}"), Value::Null)
        .await;
    assert_eq!(dropped["in_use"], Value::Null);

    let events = s.events().await;
    let kinds: Vec<&str> = events.iter().map(|(kind, _)| kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "team.base_stored",
            "team.base_approved",
            "team.base_stored",
            "team.base_stored",
            "team.base_dropped",
            "team.base_dropped",
        ]
    );
    for (_, payload) in &events {
        assert!(!payload.contains("session"), "{payload}");
    }

    // An agent deleted with a base leaves none behind.
    s.build("last-session", "last map").await.unwrap();
    s.ok(&owner, "PATCH", "/teams/bot", json!({"areas": []}))
        .await;
    s.ok(&owner, "DELETE", &agent, Value::Null).await;
    assert_eq!(s.events().await.len(), 8);
}
