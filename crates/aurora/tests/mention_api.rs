//! The names the pages suggest after `@`: who may ask, and who is listed.

use aurora_store::{Store, auth, comments, now_millis};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const PASSWORD: &str = "correct horse battery staple";
const CSRF: &str = "X-Requested-With: aurora";

struct Server {
    addr: std::net::SocketAddr,
    store: Store,
    _dir: tempfile::TempDir,
    _stop: oneshot::Sender<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.store.close_blocking();
    }
}

impl Server {
    async fn start() -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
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
            _dir: dir,
            _stop: stop,
        }
    }

    /// Status, head and body; `auth` is one header line or empty.
    async fn send(
        &self,
        method: &str,
        path: &str,
        auth: &str,
        body: Option<Value>,
    ) -> (u16, String, String) {
        let body = body.map(|b| b.to_string()).unwrap_or_default();
        let auth = if auth.is_empty() {
            String::new()
        } else {
            format!("{auth}\r\n")
        };
        let mut stream = TcpStream::connect(self.addr).await.unwrap();
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{auth}\
             Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).await.unwrap();
        let status = raw.split(' ').nth(1).unwrap().parse().unwrap();
        let (head, text) = raw.split_once("\r\n\r\n").unwrap();
        (status, head.to_string(), text.to_string())
    }

    async fn made(&self, path: &str, auth: &str, body: Value) -> Value {
        let (status, _, text) = self.send("POST", path, auth, Some(body)).await;
        assert!((200..300).contains(&status), "{path}: {status} {text}");
        serde_json::from_str(text.trim()).unwrap_or(Value::Null)
    }

    async fn names(&self, auth: &str, query: &str) -> Vec<(String, String)> {
        let path = format!("/api/v1/projects/AAA/mention-candidates{query}");
        let (status, _, text) = self.send("GET", &path, auth, None).await;
        assert_eq!(status, 200, "{text}");
        let list: Value = serde_json::from_str(text.trim()).unwrap();
        list.as_array()
            .unwrap()
            .iter()
            .map(|c| {
                // Nothing but the name and the kind.
                assert_eq!(c.as_object().unwrap().len(), 2, "{c}");
                (
                    c["name"].as_str().unwrap().to_string(),
                    c["kind"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }
}

/// The owner's session as `Cookie:` and CSRF header lines.
async fn owner_session(server: &Server) -> String {
    let account = json!({"name": "Ada", "password": PASSWORD});
    server.made("/api/v1/setup", "", account.clone()).await;
    let (status, head, text) = server
        .send("POST", "/api/v1/auth/sign-in", "", Some(account))
        .await;
    assert_eq!(status, 200, "{text}");
    let cookie = head
        .lines()
        .find_map(|l| {
            let (name, value) = l.split_once(':')?;
            name.eq_ignore_ascii_case("set-cookie")
                .then(|| value.trim().split(';').next().unwrap().to_string())
        })
        .unwrap();
    format!("Cookie: {cookie}\r\n{CSRF}")
}

async fn agent(server: &Server, owner: &str, name: &str, extra: Value) -> Value {
    let mut body = json!({"name": name, "command": "agent", "projects": ["AAA"]});
    for (key, value) in extra.as_object().unwrap() {
        body[key] = value.clone();
    }
    server.made("/api/v1/agents", owner, body).await
}

async fn key_for(server: &Server, owner: &str, user_id: Option<i64>) -> String {
    let mut body = json!({"name": "k"});
    if let Some(id) = user_id {
        body["user_id"] = json!(id);
    }
    let made = server.made("/api/v1/keys", owner, body).await;
    format!("Authorization: Bearer {}", made["key"].as_str().unwrap())
}

#[tokio::test]
async fn only_a_signed_in_person_gets_the_names() {
    let server = Server::start().await;
    let owner = owner_session(&server).await;
    for key in ["AAA", "BBB"] {
        let project = json!({"key": key, "name": key});
        server.made("/api/v1/projects", &owner, project).await;
    }
    let robot = agent(&server, &owner, "robot", json!({})).await;
    let path = "/api/v1/projects/AAA/mention-candidates";

    let (status, _, _) = server.send("GET", path, "", None).await;
    assert_eq!(status, 401);
    // Not even the owner's own key, let alone an agent's.
    for user in [None, robot["user_id"].as_i64()] {
        let key = key_for(&server, &owner, user).await;
        let (status, _, text) = server.send("GET", path, &key, None).await;
        assert_eq!(status, 403, "{text}");
        assert!(!text.contains("robot"), "{text}");
    }

    server
        .store
        .write(|tx| {
            tx.execute(
                "INSERT INTO user (id, name, kind, role) VALUES (50, 'ann', 'human', 'member')",
                [],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    let session = server
        .store
        .write(|tx| auth::open_session(tx, now_millis(), 50))
        .await
        .unwrap();
    let cookie_name = owner["Cookie: ".len()..].split('=').next().unwrap();
    let member = format!("Cookie: {cookie_name}={}", session.token.as_str());
    assert_eq!(server.names(&member, "").await.len(), 3);

    let (status, _, _) = server
        .send(
            "GET",
            "/api/v1/projects/NOPE/mention-candidates",
            &owner,
            None,
        )
        .await;
    assert_eq!(status, 404);
}

#[tokio::test]
async fn the_list_promises_only_mentions_that_work() {
    let server = Server::start().await;
    let owner = owner_session(&server).await;
    for key in ["AAA", "BBB"] {
        let project = json!({"key": key, "name": key});
        server.made("/api/v1/projects", &owner, project).await;
    }
    agent(&server, &owner, "robot", json!({})).await;
    agent(&server, &owner, "robot-off", json!({"enabled": false})).await;
    agent(&server, &owner, "robot-deaf", json!({"on_mention": false})).await;
    agent(
        &server,
        &owner,
        "robot-elsewhere",
        json!({"projects": ["BBB"]}),
    )
    .await;
    agent(&server, &owner, "robot-nowhere", json!({"projects": []})).await;
    server
        .store
        .write(|tx| {
            tx.execute_batch(
                "INSERT INTO user (id, name, kind, role) VALUES
                    (50, 'Rob.Smith', 'human', 'member'),
                    (51, 'rob jones', 'human', 'member'),
                    (52, 'rob(x)', 'human', 'member'),
                    (53, 'unregistered-rob', 'agent', 'agent');
                 INSERT INTO user (id, name, kind, role, disabled) VALUES
                    (54, 'rob-gone', 'human', 'member', 1);",
            )?;
            Ok(())
        })
        .await
        .unwrap();

    let pair = |name: &str, kind: &str| (name.to_string(), kind.to_string());
    let found = server.names(&owner, "?q=ROB").await;
    assert_eq!(
        found,
        [pair("Rob.Smith", "human"), pair("robot", "agent")],
        "disabled, unmentionable and inexpressible names are left out"
    );
    for (name, _) in &found {
        let text = format!("@{name} hello");
        assert_eq!(comments::mention_ranges(&text, &[name]).len(), 1, "{name}");
    }
    // A match inside a name comes after those starting with the words.
    assert_eq!(
        server.names(&owner, "?q=a").await,
        [pair("Ada", "human")],
        "any case"
    );
    assert_eq!(
        server.names(&owner, "?q=smith").await,
        [pair("Rob.Smith", "human")]
    );
    assert!(server.names(&owner, "?q=zzz").await.is_empty());

    server
        .store
        .write(|tx| {
            for n in 0..30 {
                tx.execute(
                    "INSERT INTO user (name, kind, role) VALUES (?1, 'human', 'member')",
                    [format!("many{n:02}")],
                )?;
            }
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        server.names(&owner, "?q=many").await.len(),
        comments::MAX_CANDIDATES
    );
}

#[tokio::test]
async fn only_fields_that_post_comments_ask_for_suggestions() {
    let server = Server::start().await;
    let owner = owner_session(&server).await;
    let project = json!({"key": "AAA", "name": "AAA"});
    server.made("/api/v1/projects", &owner, project).await;
    let kind = json!({"name": "Task"});
    server
        .made("/api/v1/projects/AAA/issue-types", &owner, kind)
        .await;
    server
        .made("/api/v1/projects/AAA/issues", &owner, json!({"title": "t"}))
        .await;
    let (status, _, page) = server.send("GET", "/p/AAA/1", &owner, None).await;
    assert_eq!(status, 200);
    for area in page.split("<textarea").skip(1) {
        let tag = area.split('>').next().unwrap();
        assert_eq!(
            tag.contains("data-mention"),
            tag.contains("name=\"body\""),
            "{tag}"
        );
    }
    assert!(page.contains("data-mention"));
}
