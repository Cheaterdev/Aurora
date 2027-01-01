//! The Settings page: one address per tab, owner only except API keys, the
//! Network tab that saves or clears the public address while the server
//! runs, and the keys page that moved into its tab.

use std::net::SocketAddr;

use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::{OpenOptions, Store, auth, now_millis};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const TABS: [(&str, &str); 9] = [
    ("network", "Network"),
    ("access", "Access"),
    ("users", "Users"),
    ("keys", "API keys"),
    ("teams", "Teams"),
    ("workers", "Workers"),
    ("artifacts", "Artifacts"),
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

impl Drop for Server {
    fn drop(&mut self) {
        // The server task still holds the store; its folder goes next.
        self.store.close_blocking();
    }
}

impl Server {
    async fn start() -> Server {
        Server::start_with(None).await
    }

    async fn start_with(flag: Option<&str>) -> Server {
        Server::start_secure(flag, aurora::Security::default()).await
    }

    async fn start_secure(flag: Option<&str>, security: aurora::Security) -> Server {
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
        tokio::spawn(aurora::serve_secure(
            listener,
            store.clone(),
            std::future::pending(),
            aurora::ShutdownHooks::new(),
            None,
            security,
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

/// One value of a tab, with its name and its note.
fn fact<'a>(body: &'a str, id: &str) -> &'a str {
    let start = body.find(&format!("id=\"{id}\"")).expect(id);
    &body[start..start + body[start..].find("</div>").unwrap()]
}

/// Whether the list of sections links `tab`, as the shown one or another.
fn listed(body: &str, tab: &str, name: &str, current: bool) -> bool {
    let mark = if current {
        " aria-current=\"page\""
    } else {
        ""
    };
    body.split(&format!("href=\"/settings/{tab}\"{mark}>"))
        .skip(1)
        .filter_map(|rest| rest.split("</a>").next())
        .any(|entry| entry.contains(&format!("<span>{name}</span>")))
}

#[tokio::test]
async fn settings_opens_on_the_teams_and_every_section_has_an_address() {
    let server = Server::start().await;
    let owner = server.owner.clone();
    let index = server.get("/settings", &owner).await;
    assert_eq!(index.status, 303, "{}", index.body);
    assert!(index.head.contains("location: /settings/teams#sections"));

    for (tab, name) in TABS {
        let page = server.get(&format!("/settings/{tab}"), &owner).await;
        assert_eq!(page.status, 200, "{tab}: {}", page.body);
        assert!(page.head.contains("cache-control: no-store"));
        // The list links every section; this one is marked current.
        assert!(listed(&page.body, tab, name, true), "{tab}");
        for (other, other_name) in TABS.iter().filter(|(t, _)| *t != tab) {
            assert!(
                listed(&page.body, other, other_name, false),
                "{tab}: {other} is not current"
            );
        }
        assert_eq!(text_of(&page.body, "settings-tab-heading"), name);
        // The sidebar's Settings entry is current on every tab.
        assert!(
            page.body
                .contains("href=\"/settings\" aria-current=\"page\"")
        );
        // Every tab has its content.
        assert!(
            !page.body.contains("This section is not here yet."),
            "{tab}"
        );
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
    assert!(page.body.contains("set at start-up"));
    assert!(page.body.contains("<code>127.0.0.1</code>"));
    assert!(
        page.body
            .contains(&format!("<code>{}</code>", server.addr.port()))
    );
    for (id, flag) in [
        ("start-tls", "--tls-cert, --tls-key"),
        ("start-proxy", "--trust-proxy"),
    ] {
        assert!(fact(&page.body, id).contains(">Off<"), "{id}");
        assert!(
            tag_of(&page.body, id).contains(&format!("title=\"{flag}\"")),
            "{id}"
        );
    }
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
    let workers = server.get("/settings/workers", &owner).await;
    assert!(!workers.body.contains("Set the public address first"));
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
        format!(r".\aurora-worker.exe setup http://tracker.example:8787 {code} --allow-http")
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
    let workers = server.get("/settings/workers", &owner).await;
    assert!(workers.body.contains("Set the public address first"));
    assert!(workers.body.contains("href=\"/settings/network\""));
}

#[tokio::test]
async fn the_owner_says_how_long_threads_are_kept_and_clears_it() {
    let server = Server::start().await;
    let owner = server.owner.clone();
    let page = server.get("/settings/artifacts", &owner).await;
    assert!(tag_of(&page.body, "thread-keep-days").contains("value=\"\""));

    let path = "/settings/artifacts/threads";
    let refused = server
        .post(path, &owner, "request_id=form-thr-0001&keep_days=0")
        .await;
    assert_eq!(refused.status, 422, "{}", refused.body);
    assert!(refused.body.contains("from 1 to 3650"));

    let saved = server
        .post(path, &owner, "request_id=form-thr-0002&keep_days=30")
        .await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let page = server.get("/settings/artifacts?done=threads", &owner).await;
    assert!(page.body.contains("Old threads are removed"));
    assert!(tag_of(&page.body, "thread-keep-days").contains("value=\"30\""));

    let cleared = server
        .post(path, &owner, "request_id=form-thr-0003&keep_days=")
        .await;
    assert_eq!(cleared.status, 303, "{}", cleared.body);
    let page = server.get("/settings/artifacts", &owner).await;
    assert!(tag_of(&page.body, "thread-keep-days").contains("value=\"\""));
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
    // The browser is left on the form's address; opening it shows the tab.
    let opened = server
        .get("/settings/network/public-address", &server.owner)
        .await;
    assert_eq!(opened.status, 303, "{}", opened.body);
    assert!(opened.head.contains("location: /settings/network\r\n"));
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
async fn a_member_sees_only_the_keys_and_appearance_tabs() {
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
    // The sidebar entry leads a member to their keys; the bar holds their
    // own tabs only.
    assert!(
        keys.body
            .contains("href=\"/settings\" aria-current=\"page\"")
    );
    assert!(listed(&keys.body, "keys", "API keys", true));
    assert!(listed(&keys.body, "appearance", "Appearance", false));
    assert!(listed(&keys.body, "mcp", "MCP", false));
    let appearance = server.get("/settings/appearance", &member).await;
    assert_eq!(appearance.status, 200, "{}", appearance.body);
    for (tab, _) in TABS
        .iter()
        .filter(|(t, _)| !["keys", "agents", "teams", "mcp", "appearance"].contains(t))
    {
        assert!(
            !keys.body.contains(&format!("href=\"/settings/{tab}\"")),
            "{tab}"
        );
    }
    assert!(!keys.body.contains("href=\"/settings/workers\""));
}

/// Agents are teams and Workers moved into Settings: the old page addresses
/// lead to the tabs, an agent's contexts open inside Settings, a member is
/// shown no link that would be refused, and the worker program's addresses
/// still answer.
#[tokio::test]
async fn teams_and_workers_are_tabs_and_their_old_addresses_lead_there() {
    let server = Server::start().await;
    let owner = server.owner.clone();
    for (old, new) in [
        ("/agents", "/settings/teams"),
        ("/settings/agents", "/settings/teams"),
        ("/workers", "/settings/workers"),
        ("/workers?done=saved", "/settings/workers?done=saved"),
        ("/workers?done=elsewhere", "/settings/workers"),
    ] {
        let resp = server.get(old, &owner).await;
        assert_eq!(resp.status, 303, "{old}");
        let location = format!("location: {new}");
        assert!(resp.head.lines().any(|line| line == location), "{old}");
    }

    // The sidebar no longer lists them; Settings is current on both tabs.
    for tab in ["teams", "workers"] {
        let page = server.get(&format!("/settings/{tab}"), &owner).await;
        assert_eq!(page.status, 200, "{tab}: {}", page.body);
        let rail = page.body.split_once("aria-label=\"Main\"").unwrap().1;
        let rail = rail.split_once("</nav>").unwrap().0;
        assert!(!rail.contains("href=\"/agents\""), "{tab}");
        assert!(!rail.contains("href=\"/workers\""), "{tab}");
        assert!(rail.contains("href=\"/settings\" aria-current=\"page\""));
    }
    let workers = server.get("/settings/workers", &owner).await;
    assert!(workers.body.contains("action=\"/workers/pairing-codes\""));
    assert!(workers.body.contains("data-dialog=\"add-worker\""));

    // An agent's old page leads to its team; its contexts keep their address,
    // inside Settings with the Teams tab marked.
    let (id, user) = server
        .store
        .write(move |tx| {
            let new = aurora_store::agents::NewAgent {
                name: Some("bot".into()),
                command: "claude".into(),
                ..Default::default()
            };
            let made = aurora_store::agents::create_agent(tx, now_millis(), &OWNER, new)?;
            Ok((made.id, made.user_id))
        })
        .await
        .unwrap();
    let old = server.get(&format!("/agents/{id}"), &owner).await;
    assert_eq!(old.status, 303, "{}", old.body);
    let team = format!("/settings/teams?team={user}");
    let location = format!("location: {team}");
    assert!(
        old.head.lines().any(|line| line == location),
        "{}",
        old.head
    );
    let page = server.get(&team, &owner).await;
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(listed(&page.body, "teams", "Teams", true));
    assert!(page.body.contains("id=\"settings-tab-heading\""));
    assert!(!page.body.contains("href=\"/agents\""));

    // A member opens Teams and is never offered Workers, which stays the owner's.
    let member = server.member().await;
    let teams = server.get("/settings/teams", &member).await;
    assert_eq!(teams.status, 200, "{}", teams.body);
    assert!(!teams.body.contains("href=\"/settings/workers\""));
    assert!(!teams.body.contains("href=\"/settings/network\""));
    assert_eq!(server.get("/settings/workers", &member).await.status, 403);
    let detail = server.get(&team, &member).await;
    assert_eq!(detail.status, 200, "{}", detail.body);
    assert!(!detail.body.contains("href=\"/settings/workers\""));

    // The worker program's addresses are untouched: pairing with a wrong code
    // answers as it always has, not "not found".
    let pair = send(
        server.addr,
        "POST",
        "/api/v1/worker/pair",
        &[("Content-Type", "application/json")],
        r#"{"code":"ABCD-EFGH","name":"OFFICE-PC","version":"0.1.0"}"#,
    )
    .await;
    assert_eq!(pair.status, 401, "{}", pair.body);
    assert!(
        pair.body.contains("unknown, used or expired"),
        "{}",
        pair.body
    );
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
    assert_eq!(server.number("SELECT COUNT(*) FROM api_key").await, 1);
}

#[tokio::test]
async fn the_users_tab_lists_every_user_without_secrets() {
    let server = Server::start().await;
    let _member = server.member().await;
    let secret = server
        .store
        .write(|tx| {
            let agent = auth::create_agent_user(tx, now_millis(), &OWNER, "helper")?;
            tx.execute("UPDATE user SET disabled = 1 WHERE id = ?1", [agent.id])?;
            Ok(auth::create_key(tx, now_millis(), &OWNER, 1, "laptop", Scope::Write)?.key)
        })
        .await
        .unwrap();
    let page = server.get("/settings/users", &server.owner).await;
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.head.contains("cache-control: no-store"));
    assert!(!page.body.contains("This section is not here yet."));
    let table = &page.body[page.body.find("id=\"users-table\"").unwrap()..];
    let table = &table[..table.find("</ul>").unwrap()];
    assert_eq!(table.matches("<li ").count(), 3);
    for (name, line, keys, state) in [
        ("owner", "Person · Owner", ">1 key<", "Active"),
        ("member", "Person · Member", "no keys", "Active"),
        ("helper", "Agent user", "no keys", "Disabled"),
    ] {
        let row = &table[table.find(&format!("<span>{name}</span>")).expect(name)..];
        let row = &row[..row.find("</li>").unwrap()];
        assert!(row.contains(&format!(">{line}</span>")), "{name}: {row}");
        assert!(row.contains(keys), "{name}: {row}");
        assert!(row.contains(&format!(">{state}</span>")), "{name}: {row}");
    }
    assert!(table.contains("(you)"));
    assert!(!page.body.contains(secret.as_str()));
    assert!(!page.body.contains("password_hash"));
    // Only what the API does: no role or switch-off controls.
    assert!(!page.body.contains("name=\"role\""));
    assert!(page.body.contains("action=\"/settings/users/agents\""));
}

#[tokio::test]
async fn the_owner_adds_an_agent_user_once_per_request_id() {
    let server = Server::start().await;
    let body = "name=ci-bot&request_id=form-usr-0501";
    let made = server
        .post("/settings/users/agents", &server.owner, body)
        .await;
    assert_eq!(made.status, 303, "{}", made.body);
    assert!(made.head.contains("location: /settings/users?done=agent"));
    let again = server
        .post("/settings/users/agents", &server.owner, body)
        .await;
    assert_eq!(again.status, 303, "{}", again.body);
    assert_eq!(
        server
            .number("SELECT COUNT(*) FROM user WHERE name = 'ci-bot' AND kind = 'agent'")
            .await,
        1
    );
    let page = server
        .get("/settings/users?done=agent", &server.owner)
        .await;
    assert!(page.body.contains("The agent user was created."));
    assert!(page.body.contains("<span>ci-bot</span>"));

    // The same name again, under a new request id: the reason under the field.
    let taken = server
        .post(
            "/settings/users/agents",
            &server.owner,
            "name=ci-bot&request_id=form-usr-0502",
        )
        .await;
    assert_eq!(taken.status, 409, "{}", taken.body);
    assert!(taken.body.contains("id=\"agent-user-name-error\""));
    assert!(taken.body.contains("A user named ci-bot already exists"));
    let input = tag_of(&taken.body, "agent-user-name");
    assert!(input.contains("value=\"ci-bot\""), "{input}");
    assert!(input.contains("aria-invalid=\"true\""), "{input}");

    let blank = server
        .post(
            "/settings/users/agents",
            &server.owner,
            "name=+&request_id=form-usr-0503",
        )
        .await;
    assert_eq!(blank.status, 422, "{}", blank.body);
    assert!(blank.body.contains("id=\"agent-user-name-error\""));
}

#[tokio::test]
async fn only_the_owner_may_add_a_user() {
    let server = Server::start().await;
    let member = server.member().await;
    let resp = server
        .post(
            "/settings/users/agents",
            &member,
            "name=sneaky&request_id=form-usr-0601",
        )
        .await;
    assert_eq!(resp.status, 403, "{}", resp.body);
    assert_eq!(
        server
            .number("SELECT COUNT(*) FROM user WHERE name = 'sneaky'")
            .await,
        0
    );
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

/// The address and the check's verdict, after pressing "Check connection".
async fn check(server: &Server) -> Resp {
    let resp = server.post("/settings/mcp/check", &server.owner, "").await;
    assert_eq!(resp.status, 200, "{}", resp.body);
    resp
}

#[tokio::test]
async fn the_mcp_tab_without_a_public_address_shows_the_path_and_no_key() {
    let server = Server::start().await;
    // A key that exists must never appear on the tab.
    let secret = server
        .store
        .write(move |tx| {
            Ok(auth::create_key(tx, now_millis(), &OWNER, 1, "laptop", Scope::Write)?.key)
        })
        .await
        .unwrap();
    let page = server.get("/settings/mcp", &server.owner).await;
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(!page.body.contains(&secret));
    assert!(!page.body.contains("This section is not here yet."));
    // Without a public address the script puts the browser's own one here.
    assert!(page.body.contains("data-mcp-browser-origin"));
    let endpoint = text_of(&page.body, "mcp-endpoint");
    assert_eq!(endpoint, "http://localhost/mcp");
    assert!(page.body.contains("id=\"mcp-tab-no-address\""));
    assert!(page.body.contains("href=\"/settings/network\""));
    assert!(page.body.contains("href=\"/settings/keys\""));
    assert!(
        page.body
            .contains("data-action=\"copy-text\" data-copy=\"mcp-endpoint\"")
    );
    assert!(page.body.contains("data-dialog=\"mcp-other\""));
    // The tools the endpoint offers, marked by what they do.
    let tools = page.body.split("id=\"mcp-tab-tools\"").nth(1).unwrap();
    assert!(tools.contains(">list_projects</code>"));
    assert!(tools.contains("data-access=\"read\""));
    assert!(tools.contains("data-access=\"write\""));
    // The check goes to this server's listen address.
    assert!(
        page.body
            .contains(&format!("without a key to http://{}/mcp\"", server.addr))
    );
    assert!(!page.body.contains("id=\"mcp-check-result\""));
    assert!(page.body.contains("action=\"/settings/mcp/check\""));
}

#[tokio::test]
async fn the_mcp_tab_with_a_public_address_shows_the_full_address() {
    let server = Server::start().await;
    let public = format!("http://{}", server.addr);
    let saved = server
        .post(
            "/settings/network/public-address",
            &server.owner,
            &format!(
                "request_id=form-net-0501&action=save&public_url={}",
                public.replace(':', "%3A").replace('/', "%2F")
            ),
        )
        .await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let page = server.get("/settings/mcp", &server.owner).await;
    let endpoint = format!("{public}/mcp");
    assert_eq!(text_of(&page.body, "mcp-endpoint"), endpoint);
    assert!(!page.body.contains("id=\"mcp-tab-no-address\""));
    assert!(page.body.contains(&format!("data-mcp-setup=\"{public}\"")));
    assert!(!page.body.contains("data-mcp-browser-origin"));
    assert!(page.body.contains("data-copy=\"mcp-endpoint\""));

    // The check reaches this running server's endpoint at that address.
    let checked = check(&server).await;
    let result = tag_of(&checked.body, "mcp-check-result");
    assert!(result.contains("data-result=\"ok\""), "{}", checked.body);
    assert!(checked.body.contains("The MCP endpoint answered."));
}

#[tokio::test]
async fn the_check_reaches_the_listen_address_without_a_public_address() {
    let server = Server::start().await;
    let checked = check(&server).await;
    let result = tag_of(&checked.body, "mcp-check-result");
    assert!(result.contains("data-result=\"ok\""), "{}", checked.body);
}

#[tokio::test]
async fn the_check_reports_a_failure_in_plain_words() {
    let server = Server::start().await;
    // A port nothing listens on any more.
    let closed = TcpListener::bind("127.0.0.1:0")
        .await
        .unwrap()
        .local_addr()
        .unwrap();
    let saved = server
        .post(
            "/settings/network/public-address",
            &server.owner,
            &format!(
                "request_id=form-net-0601&action=save&public_url=http%3A%2F%2F127.0.0.1%3A{}",
                closed.port()
            ),
        )
        .await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let checked = check(&server).await;
    let result = tag_of(&checked.body, "mcp-check-result");
    assert!(
        result.contains("data-result=\"failed\""),
        "{}",
        checked.body
    );
    assert!(result.contains("role=\"alert\""));
    assert!(checked.body.contains("Could not connect to"));
    assert!(checked.body.contains(&format!(
        "<code>http://127.0.0.1:{}/mcp</code>",
        closed.port()
    )));

    // An address that answers, but is not an MCP endpoint, fails too.
    let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let other_addr = other.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = other.accept().await {
            let mut buf = [0u8; 2048];
            let _ = stream.read(&mut buf).await;
            let _ = stream
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
        }
    });
    let saved = server
        .post(
            "/settings/network/public-address",
            &server.owner,
            &format!(
                "request_id=form-net-0602&action=save&public_url=http%3A%2F%2F127.0.0.1%3A{}",
                other_addr.port()
            ),
        )
        .await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    let checked = check(&server).await;
    assert!(
        tag_of(&checked.body, "mcp-check-result").contains("data-result=\"failed\""),
        "{}",
        checked.body
    );
    assert!(checked.body.contains("HTTP 404"));
}

#[tokio::test]
async fn only_the_owner_may_run_the_check() {
    let server = Server::start().await;
    let member = server.member().await;
    // A member sets up their own clients on the tab but gets no check form.
    let page = server.get("/settings/mcp", &member).await;
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(!page.body.contains("action=\"/settings/mcp/check\""));
    assert!(page.body.contains("data-dialog=\"mcp-other\""));
    assert!(page.body.contains("data-action=\"copy-mcp-line\""));
    assert!(!page.body.contains("connect-mcp-client"));
    let posted = server.post("/settings/mcp/check", &member, "").await;
    assert_eq!(posted.status, 403, "{}", posted.body);
    assert!(!posted.body.contains("mcp-check-result"));
}

#[tokio::test]
async fn the_access_tab_shows_the_sign_in_rules_and_limits_with_their_flags() {
    let security = aurora::Security {
        settings: aurora::shield::Settings {
            limits: aurora::shield::Limits {
                signin_per_user: 3,
                signin_per_address: 0,
                api_per_key: 900,
                api_per_address: 50,
            },
            ..aurora::shield::Settings::default()
        },
        ..aurora::Security::default()
    };
    let server = Server::start_secure(None, security).await;
    let page = server.get("/settings/access", &server.owner).await;
    assert_eq!(page.status, 200, "{}", page.body);
    let body = &page.body;
    assert!(body.contains("set at start-up"));
    for (id, value, note, flag) in [
        (
            "limit-signin-user",
            ">3<",
            "in 15 minutes",
            "--signin-failures-per-user",
        ),
        (
            "limit-signin-address",
            ">Off<",
            "",
            "--signin-failures-per-address",
        ),
        ("limit-api-key", ">900<", "a minute", "--api-rate-per-key"),
        (
            "limit-api-address",
            ">50<",
            "a minute",
            "--api-rate-per-address",
        ),
        ("access-hsts", ">Off<", "", "--tls-cert, --tls-key"),
    ] {
        let fact = fact(body, id);
        assert!(fact.contains(value), "{id}: {fact}");
        assert!(fact.contains(note), "{id}: {fact}");
        assert!(fact.contains(&format!("title=\"{flag}\"")), "{id}: {fact}");
        // The How it works dialog lists every flag.
        assert!(body.contains(&format!("<code>{flag}</code>")), "{flag}");
    }
    assert!(fact(body, "access-session").contains("After 30 days"));
    assert!(body.contains("at least 10 characters"));
    // Plain http without TLS: the cookie is not Secure.
    assert!(fact(body, "access-secure-cookies").contains(">Off<"));
    // Nothing here can be changed, and nothing secret is shown.
    assert!(!body.contains("<form method=\"post\" action=\"/settings/access"));
    assert!(!body.contains("aur_"));
    assert!(!body.contains("password_hash"));

    // An https public address saved on the Network tab makes the cookie
    // Secure at once.
    let saved = server
        .post(
            "/settings/network/public-address",
            &server.owner,
            "request_id=form-net-1501&action=save&public_url=https%3A%2F%2Ftracker.example",
        )
        .await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    // The cookie's name changes with it; the same session goes under the new one.
    let token = server.owner.split_once('=').unwrap().1;
    let secure = format!("{}={token}", aurora::shield::session_cookie_name(true));
    let page = server.get("/settings/access", &secure).await;
    assert_eq!(page.status, 200, "{}", page.body);
    let cookie = fact(&page.body, "access-secure-cookies");
    assert!(cookie.contains(">On<"), "{cookie}");
}

/// The value of the checked radio of a group.
fn checked_value<'a>(body: &'a str, name: &str) -> &'a str {
    body.split("<input ")
        .map(|input| input.split('>').next().unwrap())
        .find(|input| input.contains(&format!("name=\"{name}\"")) && input.contains("checked"))
        .and_then(|input| input.split_once("value=\""))
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(value, _)| value)
        .unwrap_or_else(|| panic!("no {name} is checked"))
}

#[tokio::test]
async fn the_appearance_tab_saves_a_person_s_own_theme_once_per_request_id() {
    let server = Server::start().await;
    let member = server.member().await;
    let tab = server.get("/settings/appearance", &member).await;
    assert_eq!(tab.status, 200, "{}", tab.body);
    assert!(tab.head.contains("cache-control: no-store"));
    assert_eq!(text_of(&tab.body, "settings-tab-heading"), "Appearance");
    assert!(listed(&tab.body, "appearance", "Appearance", true));
    // The existing theme form, sent back to this tab; one h1, the page's.
    assert!(
        tab.body
            .contains("<form method=\"post\" action=\"/appearance\"")
    );
    assert!(!tab.body.contains("name=\"back\""));
    assert_eq!(tab.body.matches("<h1").count(), 1);
    for theme in ["auto", "light", "dark", "aurora"] {
        assert!(
            tab.body.contains(&format!("id=\"theme-{theme}\"")),
            "{theme}"
        );
    }
    assert_eq!(checked_value(&tab.body, "theme"), "auto");

    let events = "SELECT COUNT(*) FROM event WHERE kind = 'user.preference_changed'";
    let form = "theme=dark&accent=sky&back=settings&request_id=form-look-1501";
    let saved = server.post("/appearance", &member, form).await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    assert!(
        saved
            .head
            .contains("location: /settings/appearance?done=saved"),
        "{}",
        saved.head
    );
    assert!(
        saved.head.contains("set-cookie: aurora_theme=dark"),
        "{}",
        saved.head
    );
    assert_eq!(server.number(events).await, 1);
    // The same form again writes nothing more.
    let again = server.post("/appearance", &member, form).await;
    assert_eq!(again.status, 303, "{}", again.body);
    assert_eq!(server.number(events).await, 1);

    let after = server.get("/settings/appearance?done=saved", &member).await;
    assert!(after.body.contains("Your appearance was saved."));
    assert_eq!(checked_value(&after.body, "theme"), "dark");
    assert_eq!(checked_value(&after.body, "accent"), "sky");
    assert!(after.body.contains("data-theme=\"dark\""));
    // Stored in the database, so a restart keeps it; the owner's is untouched.
    let (member_theme, owner_theme) = server
        .store
        .read(|c| {
            Ok((
                aurora_store::preferences::theme(c, 7)?,
                aurora_store::preferences::theme(c, 1)?,
            ))
        })
        .await
        .unwrap();
    assert_eq!(member_theme.as_str(), "dark");
    assert_eq!(owner_theme.as_str(), "auto");

    // A choice that is not one is said on the tab, and nothing is written.
    let bad = server
        .post(
            "/appearance",
            &member,
            "theme=neon&back=settings&request_id=form-look-1502",
        )
        .await;
    assert_eq!(bad.status, 422, "{}", bad.body);
    assert_eq!(text_of(&bad.body, "settings-tab-heading"), "Appearance");
    assert!(bad.body.contains("theme must be one of"));
    assert_eq!(server.number(events).await, 1);

    // A form without `back`, as the old page sent, also comes back to the tab.
    let page_form = "theme=light&request_id=form-look-1503";
    let from_page = server.post("/appearance", &member, page_form).await;
    assert!(
        from_page
            .head
            .contains("location: /settings/appearance?done=saved")
    );
}
