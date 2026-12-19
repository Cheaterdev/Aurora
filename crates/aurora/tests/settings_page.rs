//! The Settings page: one address per tab, owner only except API keys, the
//! Network tab that saves or clears the public address while the server
//! runs, and the keys page that moved into its tab.

use std::net::SocketAddr;

use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::{OpenOptions, Store, auth, now_millis};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const TABS: [(&str, &str); 6] = [
    ("network", "Network"),
    ("access", "Access"),
    ("users", "Users"),
    ("keys", "API keys"),
    ("mcp", "MCP"),
    ("appearance", "Appearance"),
];

const OWNER: Principal = Principal {
    user_id: 1,
    role: Role::Owner,
    scope: Scope::Write,
};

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

impl Server {
    async fn start() -> Server {
        Server::start_with(None).await
    }

    async fn start_with(flag: Option<&str>) -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_with(
            dir.path().join("test.db"),
            &OpenOptions {
                public_url: flag.map(str::to_string),
                ..OpenOptions::default()
            },
        )
        .unwrap();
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

    /// A member (user 7) with a session.
    async fn member(&self) -> String {
        let token = self
            .store
            .write(move |tx| {
                tx.execute(
                    "INSERT INTO user (id, name, kind, role) VALUES (7, 'member', 'human', 'member')",
                    [],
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
    let start = body.find(&format!("id=\"{id}\"")).expect(id);
    let after = body[start..].split_once('>').unwrap().1;
    after.split_once('<').unwrap().0
}

/// The opening tag of the element with this id.
fn tag_of<'a>(body: &'a str, id: &str) -> &'a str {
    let at = body.find(&format!("id=\"{id}\"")).expect(id);
    let start = body[..at].rfind('<').unwrap();
    let end = at + body[at..].find('>').unwrap();
    &body[start..=end]
}

#[tokio::test]
async fn settings_opens_on_the_network_tab_and_every_tab_has_an_address() {
    let server = Server::start().await;
    let owner = server.owner.clone();
    let index = server.get("/settings", &owner).await;
    assert_eq!(index.status, 303, "{}", index.body);
    assert!(index.head.contains("location: /settings/network"));

    for (tab, name) in TABS {
        let page = server.get(&format!("/settings/{tab}"), &owner).await;
        assert_eq!(page.status, 200, "{tab}: {}", page.body);
        assert!(page.head.contains("cache-control: no-store"));
        // The tab bar links every tab; this one is marked current.
        assert!(
            page.body.contains(&format!(
                "href=\"/settings/{tab}\" aria-current=\"page\">{name}</a>"
            )),
            "{tab}"
        );
        for (other, other_name) in TABS.iter().filter(|(t, _)| *t != tab) {
            assert!(
                page.body
                    .contains(&format!("href=\"/settings/{other}\">{other_name}</a>")),
                "{tab}: {other} is not current"
            );
        }
        assert_eq!(text_of(&page.body, "settings-tab-heading"), name);
        // The sidebar's Settings entry is current on every tab.
        assert!(
            page.body
                .contains("href=\"/settings\" aria-current=\"page\"")
        );
        if tab != "network" && tab != "keys" {
            assert!(page.body.contains("This section is not here yet."), "{tab}");
            assert!(!page.body.contains("name=\"public_url\""));
        }
    }
    let keys = server.get("/settings/keys", &owner).await;
    assert!(keys.body.contains("id=\"list-page\""));
    assert!(keys.body.contains("action=\"/keys\""));
    assert!(!keys.body.contains("This section is not here yet."));

    let missing = server.get("/settings/nothing", &owner).await;
    assert_eq!(missing.status, 404);
}

#[tokio::test]
async fn the_network_tab_shows_no_address_and_the_start_up_values() {
    let server = Server::start().await;
    let page = server.get("/settings/network", &server.owner).await;
    assert_eq!(page.status, 200, "{}", page.body);
    let source = tag_of(&page.body, "public-url-source");
    assert!(source.contains("data-source=\"none\""), "{source}");
    let input = tag_of(&page.body, "public-url");
    assert!(input.contains("value=\"\""), "{input}");
    assert!(!input.contains("disabled"), "{input}");
    assert!(page.body.contains("value=\"save\""));
    // Nothing is stored, so there is nothing to clear.
    assert!(!page.body.contains("value=\"clear\""));
    assert!(page.body.contains("Set at start-up"));
    assert!(page.body.contains("<code>127.0.0.1</code>"));
    assert!(
        page.body
            .contains(&format!("<code>{}</code>", server.addr.port()))
    );
    assert!(page.body.contains("<dt>TLS</dt><dd>Off"));
    assert!(page.body.contains("<dt>Trust proxy</dt><dd>Off"));
    assert!(page.body.contains("signs everyone out"));
}

#[tokio::test]
async fn the_owner_saves_the_address_and_the_pairing_command_uses_it_at_once() {
    let server = Server::start().await;
    let owner = server.owner.clone();
    let saved = server
        .post(
            "/settings/network/public-address",
            &owner,
            "request_id=form-net-0001&action=save&public_url=http%3A%2F%2Ftracker.example%3A8787%2F",
        )
        .await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    assert!(
        saved
            .head
            .contains("location: /settings/network?done=saved")
    );
    assert_eq!(
        server.store.public_url().as_deref(),
        Some("http://tracker.example:8787")
    );

    let page = server.get("/settings/network?done=saved", &owner).await;
    assert!(page.body.contains("The public address was saved."));
    assert!(tag_of(&page.body, "public-url").contains("value=\"http://tracker.example:8787\""));
    assert!(tag_of(&page.body, "public-url-source").contains("data-source=\"stored\""));
    assert!(page.body.contains("value=\"clear\""));

    // The Workers page and its pairing command follow without a restart.
    let workers = server.get("/workers", &owner).await;
    assert!(!workers.body.contains("No public address is set"));
    let made = server
        .post(
            "/workers/pairing-codes",
            &owner,
            "request_id=form-pair-0001",
        )
        .await;
    assert_eq!(made.status, 200, "{}", made.body);
    let code = text_of(&made.body, "pairing-code").to_string();
    assert_eq!(
        text_of(&made.body, "pairing-command"),
        format!("aurora-worker pair http://tracker.example:8787 {code}")
    );

    // The same form again changes nothing more.
    let events = "SELECT COUNT(*) FROM event WHERE kind = 'setting.changed'";
    assert_eq!(server.number(events).await, 1);
    let again = server
        .post(
            "/settings/network/public-address",
            &owner,
            "request_id=form-net-0001&action=save&public_url=http%3A%2F%2Ftracker.example%3A8787%2F",
        )
        .await;
    assert_eq!(again.status, 303, "{}", again.body);
    assert_eq!(server.number(events).await, 1);

    // Clearing it brings the notice back, with its link to this tab.
    let cleared = server
        .post(
            "/settings/network/public-address",
            &owner,
            "request_id=form-net-0002&action=clear&public_url=http%3A%2F%2Ftracker.example%3A8787",
        )
        .await;
    assert_eq!(cleared.status, 303, "{}", cleared.body);
    assert!(
        cleared
            .head
            .contains("location: /settings/network?done=cleared")
    );
    assert_eq!(server.store.public_url(), None);
    assert_eq!(server.number(events).await, 2);
    let workers = server.get("/workers", &owner).await;
    assert!(workers.body.contains("No public address is set"));
    assert!(workers.body.contains("href=\"/settings/network\""));
}

#[tokio::test]
async fn a_bad_address_is_refused_with_the_reason_under_the_field() {
    let server = Server::start().await;
    let page = server
        .post(
            "/settings/network/public-address",
            &server.owner,
            "request_id=form-net-0101&action=save&public_url=ftp%3A%2F%2Fnope",
        )
        .await;
    assert_eq!(page.status, 422, "{}", page.body);
    let error = text_of(&page.body, "public-url-error");
    assert!(error.starts_with("The public address "), "{error}");
    let input = tag_of(&page.body, "public-url");
    assert!(input.contains("value=\"ftp://nope\""), "{input}");
    assert!(input.contains("aria-invalid=\"true\""), "{input}");
    assert!(input.contains("public-url-error"), "{input}");
    assert_eq!(server.store.public_url(), None);
    assert_eq!(
        server
            .number("SELECT COUNT(*) FROM event WHERE kind = 'setting.changed'")
            .await,
        0
    );
}

#[tokio::test]
async fn an_address_from_the_start_flag_is_locked_with_the_reason() {
    let server = Server::start_with(Some("http://flag.example")).await;
    server
        .store
        .set_public_url(OWNER, Some("http://saved.example".into()), None)
        .await
        .unwrap();
    let page = server.get("/settings/network", &server.owner).await;
    assert_eq!(page.status, 200, "{}", page.body);
    let input = tag_of(&page.body, "public-url");
    assert!(input.contains("value=\"http://flag.example\""), "{input}");
    assert!(input.contains("disabled"), "{input}");
    assert!(tag_of(&page.body, "public-url-source").contains("data-source=\"flag\""));
    assert!(page.body.contains("Set when the server started"));
    assert!(page.body.contains("<code>--public-url</code>"));
    assert!(page.body.contains("<code>http://saved.example</code>"));
    assert!(!page.body.contains("value=\"save\""));
}

#[tokio::test]
async fn a_member_sees_only_the_keys_tab() {
    let server = Server::start().await;
    let member = server.member().await;
    for path in ["/settings/network", "/settings/access", "/settings/users"] {
        let page = server.get(path, &member).await;
        assert_eq!(page.status, 403, "{path}: {}", page.body);
        assert!(
            page.body
                .contains("only the owner can change server settings")
        );
        // The normal refusal page keeps the person's frame.
        assert!(page.body.contains("aria-label=\"Main\""), "{path}");
    }
    let posted = server
        .post(
            "/settings/network/public-address",
            &member,
            "request_id=form-net-0201&action=save&public_url=http%3A%2F%2Fevil.example",
        )
        .await;
    assert_eq!(posted.status, 403, "{}", posted.body);
    assert_eq!(server.store.public_url(), None);

    let index = server.get("/settings", &member).await;
    assert_eq!(index.status, 303);
    assert!(index.head.contains("location: /settings/keys"));
    let keys = server.get("/settings/keys", &member).await;
    assert_eq!(keys.status, 200, "{}", keys.body);
    // The sidebar entry leads a member to their keys; the bar holds only that tab.
    assert!(
        keys.body
            .contains("href=\"/settings\" aria-current=\"page\"")
    );
    assert!(
        keys.body
            .contains("href=\"/settings/keys\" aria-current=\"page\">API keys</a>")
    );
    for (tab, _) in TABS.iter().filter(|(t, _)| *t != "keys") {
        assert!(
            !keys.body.contains(&format!("href=\"/settings/{tab}\"")),
            "{tab}"
        );
    }
    assert!(!keys.body.contains("href=\"/workers\""));
}

#[tokio::test]
async fn the_old_keys_address_leads_to_the_tab_and_its_forms_still_work() {
    let server = Server::start().await;
    let owner = server.owner.clone();
    for (old, new) in [
        ("/keys", "/settings/keys"),
        ("/keys?done=revoked", "/settings/keys?done=revoked"),
        ("/keys?done=elsewhere", "/settings/keys"),
    ] {
        let resp = server.get(old, &owner).await;
        assert_eq!(resp.status, 303, "{old}");
        let location = format!("location: {new}");
        assert!(resp.head.lines().any(|line| line == location), "{old}");
    }
    let page = server.get("/settings/keys", &owner).await;
    assert!(!page.body.contains("href=\"/keys\""));
    assert!(page.body.contains("action=\"/keys/agents\""));

    // The forms on the tab keep their addresses and come back to the tab.
    let made = server
        .post(
            "/keys",
            &owner,
            "user_id=1&name=laptop&scope=write&request_id=form-key-0401",
        )
        .await;
    assert_eq!(made.status, 200, "{}", made.body);
    assert!(made.body.contains("id=\"fresh-key\""));
    assert!(
        made.body
            .contains("href=\"/settings/keys\" aria-current=\"page\"")
    );
    let rotated = server
        .post("/keys/1/rotate", &owner, "request_id=form-rot-0401")
        .await;
    assert_eq!(rotated.status, 200, "{}", rotated.body);
    assert!(rotated.body.contains("id=\"fresh-key\""));
    let revoked = server
        .post("/keys/1/revoke", &owner, "request_id=form-rev-0401")
        .await;
    assert_eq!(revoked.status, 303);
    assert!(
        revoked
            .head
            .contains("location: /settings/keys?done=revoked")
    );
    let agent = server
        .post(
            "/keys/agents",
            &owner,
            "name=helper&request_id=form-agt-0401",
        )
        .await;
    assert_eq!(agent.status, 303);
    assert!(agent.head.contains("location: /settings/keys?done=agent"));
    assert_eq!(server.number("SELECT COUNT(*) FROM api_key").await, 1);
}

#[tokio::test]
async fn a_post_from_another_site_is_refused() {
    let server = Server::start().await;
    let resp = send(
        server.addr,
        "POST",
        "/settings/network/public-address",
        &[
            ("Cookie", &server.owner),
            ("Origin", "http://evil.example"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        "request_id=form-net-0301&action=save&public_url=http%3A%2F%2Fevil.example",
    )
    .await;
    assert_eq!(resp.status, 403, "{}", resp.body);
    assert_eq!(server.store.public_url(), None);
}
