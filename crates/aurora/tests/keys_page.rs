//! The keys page: who may use it, that a secret is in one answer and nowhere
//! else, rotating and revoking, and the connect instructions.

use std::net::SocketAddr;

use aurora_store::{Store, auth, now_millis};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const AGENT_KEY: &str = "aur_keys_page_agent_not_a_secret";

struct Resp {
    status: u16,
    head: String,
    body: String,
}

async fn send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Resp {
    let mut text = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    for (k, v) in headers {
        text.push_str(&format!("{k}: {v}\r\n"));
    }
    text.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(text.as_bytes()).await.unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).await.unwrap();
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    Resp {
        status: head.split(' ').nth(1).unwrap().parse().unwrap(),
        head: head.to_ascii_lowercase(),
        body: body.to_string(),
    }
}

struct Server {
    addr: SocketAddr,
    store: Store,
    owner: String,
    _dir: tempfile::TempDir,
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
        tokio::spawn(aurora::serve(
            listener,
            store.clone(),
            std::future::pending(),
            aurora::ShutdownHooks::new(),
        ));
        let resp = send(
            addr,
            "POST",
            "/setup",
            &[("Content-Type", "application/x-www-form-urlencoded")],
            "name=owner&password=Correct-Horse-Battery-9",
        )
        .await;
        assert_eq!(resp.status, 303, "{}", resp.body);
        let owner = resp
            .head
            .lines()
            .find_map(|line| line.strip_prefix("set-cookie: "))
            .and_then(|value| value.split(';').next())
            .unwrap()
            .to_string();
        Server {
            addr,
            store,
            owner,
            _dir: dir,
        }
    }

    async fn get(&self, path: &str, cookie: &str) -> Resp {
        send(self.addr, "GET", path, &[("Cookie", cookie)], "").await
    }

    /// A form post; the values used here need no escaping.
    async fn post(&self, path: &str, cookie: &str, body: &str) -> Resp {
        send(
            self.addr,
            "POST",
            path,
            &[
                ("Cookie", cookie),
                ("Origin", "http://localhost"),
                ("Content-Type", "application/x-www-form-urlencoded"),
            ],
            body,
        )
        .await
    }

    async fn number(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }

    /// Every text value of every table, to look for a secret in.
    async fn everything_stored(&self) -> String {
        self.store
            .read(|c| {
                let mut names = c.prepare(
                    "SELECT name FROM sqlite_master WHERE type = 'table'
                       AND sql NOT LIKE 'CREATE VIRTUAL%'",
                )?;
                let names = names
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
                let mut out = String::new();
                for name in names {
                    let mut rows = c.prepare(&format!("SELECT * FROM \"{name}\""))?;
                    let columns = rows.column_count();
                    let mut rows = rows.query([])?;
                    while let Some(row) = rows.next()? {
                        for at in 0..columns {
                            let value = row.get_ref(at)?;
                            if let Ok(bytes) = value.as_bytes() {
                                out.push_str(&String::from_utf8_lossy(bytes));
                                out.push('\n');
                            }
                        }
                    }
                }
                Ok(out)
            })
            .await
            .unwrap()
    }

    /// A member (user 7) with a session, and an agent user (8) with a write key.
    async fn member_and_agent(&self) -> String {
        let hash = format!("{:x}", Sha256::digest(AGENT_KEY.as_bytes()));
        let token = self
            .store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO user (id, name, kind, role)
                     VALUES (7, 'member', 'human', 'member'), (8, 'bot', 'agent', 'agent')",
                    [],
                )?;
                tx.execute(
                    "INSERT INTO api_key (user_id, name, prefix, key_hash, scope, created)
                     VALUES (8, 'botkey', 'aur_keys', ?1, 'write', 1)",
                    [hash],
                )?;
                Ok(auth::open_session(tx, now_millis(), 7)?.token)
            })
            .await
            .unwrap();
        let name = self.owner.split('=').next().unwrap();
        format!("{name}={token}")
    }
}

/// The text of the element with this id.
fn text_of<'a>(body: &'a str, id: &str) -> &'a str {
    let after = body.split_once(&format!("id=\"{id}\">")).expect(id).1;
    after.split_once('<').unwrap().0
}

#[tokio::test]
async fn a_secret_is_shown_once_and_stored_nowhere() {
    let server = Server::start().await;
    let owner = server.owner.clone();
    let form = "user_id=1&name=laptop&scope=read&request_id=form-key-0001";

    let made = server.post("/keys", &owner, form).await;
    assert_eq!(made.status, 200, "{}", made.body);
    assert!(made.head.contains("cache-control: no-store"));
    let secret = text_of(&made.body, "fresh-key").to_string();
    assert!(secret.starts_with("aur_") && secret.len() > 20);

    let command = text_of(&made.body, "connect-command");
    assert!(command.starts_with("claude mcp add --transport http aurora http://localhost/mcp "));
    assert!(command.contains(&secret));
    assert!(text_of(&made.body, "connect-json").contains("http://localhost/mcp"));
    assert!(text_of(&made.body, "connect-write").contains("Out-File -NoClobber"));
    assert!(made.body.contains("need none of this"));

    // The same form again makes nothing and shows nothing.
    let again = server.post("/keys", &owner, form).await;
    assert_eq!(again.status, 303);
    assert!(
        again
            .head
            .contains("location: /settings/keys?done=repeated")
    );
    assert!(!again.head.contains(&secret) && !again.body.contains(&secret));
    assert_eq!(server.number("SELECT COUNT(*) FROM api_key").await, 1);

    let listed = server.get("/settings/keys?done=repeated", &owner).await;
    assert_eq!(listed.status, 200);
    assert!(listed.body.contains("laptop") && listed.body.contains(&secret[..8]));
    assert!(!listed.body.contains(&secret));
    assert!(!listed.body.contains("fresh-key"));

    let stored = server.everything_stored().await;
    assert!(stored.contains("laptop"));
    assert!(!stored.contains(&secret));
    assert_eq!(
        server
            .number("SELECT COUNT(*) FROM api_key WHERE scope = 'read'")
            .await,
        1
    );
}

#[tokio::test]
async fn rotate_and_revoke_change_which_secret_works() {
    let server = Server::start().await;
    let owner = server.owner.clone();
    let made = server
        .post(
            "/keys",
            &owner,
            "user_id=1&name=ci&scope=write&request_id=form-key-0002",
        )
        .await;
    let first = text_of(&made.body, "fresh-key").to_string();
    let works = async |secret: &str| {
        let bearer = format!("Bearer {secret}");
        send(
            server.addr,
            "GET",
            "/api/v1/auth/me",
            &[("Authorization", &bearer)],
            "",
        )
        .await
        .status
    };
    assert_eq!(works(&first).await, 200);

    let rotate = "request_id=form-rotate-0001";
    let rotated = server.post("/keys/1/rotate", &owner, rotate).await;
    assert_eq!(rotated.status, 200, "{}", rotated.body);
    let second = text_of(&rotated.body, "fresh-key").to_string();
    assert_ne!(first, second);
    assert_eq!(works(&first).await, 401);
    assert_eq!(works(&second).await, 200);

    // Sending it again must not replace the secret that was just copied.
    let again = server.post("/keys/1/rotate", &owner, rotate).await;
    assert_eq!(again.status, 303);
    assert_eq!(works(&second).await, 200);
    assert!(!server.everything_stored().await.contains(&second));

    let revoked = server
        .post("/keys/1/revoke", &owner, "request_id=form-revoke-0001")
        .await;
    assert_eq!(revoked.status, 303);
    assert_eq!(works(&second).await, 401);
    let listed = server.get("/settings/keys", &owner).await;
    assert!(listed.body.contains("data-revoked=\"true\""));
    assert!(!listed.body.contains("/keys/1/rotate"));

    let late = server
        .post("/keys/1/rotate", &owner, "request_id=form-rotate-0002")
        .await;
    assert_eq!(late.status, 409);
    assert!(!late.body.contains("fresh-key"));
}

#[tokio::test]
async fn members_manage_their_own_keys_and_agents_have_no_page() {
    let server = Server::start().await;
    let owner = server.owner.clone();
    let member = server.member_and_agent().await;
    server
        .post(
            "/keys",
            &owner,
            "user_id=1&name=ownerkey&scope=write&request_id=form-key-0003",
        )
        .await;

    let page = server.get("/settings/keys", &member).await;
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(!page.body.contains("ownerkey") && !page.body.contains("botkey"));
    assert!(!page.body.contains("href=\"/settings/users\""));

    for (path, body) in [
        (
            "/keys",
            "user_id=1&name=x&scope=write&request_id=form-no-0001",
        ),
        (
            "/keys",
            "user_id=8&name=x&scope=write&request_id=form-no-0002",
        ),
        ("/keys/2/rotate", "request_id=form-no-0003"),
        ("/keys/1/revoke", "request_id=form-no-0004"),
        (
            "/settings/users/agents",
            "name=sneaky&request_id=form-no-0005",
        ),
    ] {
        let resp = server.post(path, &member, body).await;
        assert_eq!(resp.status, 403, "{path}");
        assert!(!resp.body.contains("fresh-key"), "{path}");
    }
    assert_eq!(server.number("SELECT COUNT(*) FROM api_key").await, 2);
    // Owner and their own team, member and agent (the last two inserted directly).
    assert_eq!(server.number("SELECT COUNT(*) FROM user").await, 4);

    let own = server
        .post(
            "/keys",
            &member,
            "user_id=7&name=mine&scope=write&request_id=form-key-0004",
        )
        .await;
    assert_eq!(own.status, 200, "{}", own.body);
    assert!(own.body.contains("fresh-key"));

    let all = server.get("/settings/keys", &owner).await;
    for name in ["ownerkey", "botkey", "mine"] {
        assert!(all.body.contains(name), "{name}");
    }
    let agent = server
        .post(
            "/settings/users/agents",
            &owner,
            "name=helper&request_id=form-agent-01",
        )
        .await;
    assert_eq!(agent.status, 303);
    assert_eq!(
        server
            .number("SELECT COUNT(*) FROM user WHERE name = 'helper' AND role = 'agent'")
            .await,
        1
    );

    // An agent's key gets neither the page nor the forms.
    let bearer = format!("Bearer {AGENT_KEY}");
    let read = send(
        server.addr,
        "GET",
        "/settings/keys",
        &[("Authorization", &bearer)],
        "",
    )
    .await;
    assert_eq!(read.status, 403);
    assert!(!read.body.contains("botkey"));
    let write = send(
        server.addr,
        "POST",
        "/keys",
        &[
            ("Authorization", &bearer),
            ("Origin", "http://localhost"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        "user_id=8&name=more&scope=write&request_id=form-no-0006",
    )
    .await;
    assert_eq!(write.status, 403);

    // Another site's form, and nobody signed in.
    let foreign = send(
        server.addr,
        "POST",
        "/keys",
        &[
            ("Cookie", &owner),
            ("Origin", "http://elsewhere.example"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        "user_id=1&name=forged&scope=write&request_id=form-no-0007",
    )
    .await;
    assert_eq!(foreign.status, 403);
    assert_eq!(
        send(server.addr, "GET", "/settings/keys", &[], "")
            .await
            .status,
        303
    );
    assert_eq!(server.number("SELECT COUNT(*) FROM api_key").await, 3);
}
