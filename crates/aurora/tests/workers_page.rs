//! The Workers page: who may see it, each state a worker can be in, the
//! pairing code shown once, the settings form (repeat-safe) and revoking.

use std::net::SocketAddr;

use aurora_store::auth::{Principal, Role, Scope};
use aurora_store::workers::{self, PairRequest, Settings, SignedIn, Tool, ToolStatus};
use aurora_store::{Store, auth, now_millis, remote_runs};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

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
        self.store.close_blocking();
    }
}

impl Server {
    async fn start() -> Server {
        Server::start_as(false).await
    }

    /// `running`: with a runner, as in the real server.
    async fn start_as(running: bool) -> Server {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("test.db")).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let runner = if running {
            let config = aurora::runner::RunnerConfig::for_server(&store, addr, Default::default());
            Some(aurora::Runner::start(store.clone(), config).await.unwrap())
        } else {
            None
        };
        tokio::spawn(aurora::serve_with(
            listener,
            store.clone(),
            std::future::pending(),
            aurora::ShutdownHooks::new(),
            runner,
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

    /// An API call with the owner's session.
    async fn api(&self, method: &str, path: &str, body: &str) -> Resp {
        let headers = [
            ("Cookie", self.owner.as_str()),
            ("Origin", "http://localhost"),
            ("Content-Type", "application/json"),
            ("X-Requested-With", "aurora"),
        ];
        send(self.addr, method, &format!("/api/v1{path}"), &headers, body).await
    }

    async fn number(&self, sql: &'static str) -> i64 {
        self.store
            .read(move |c| Ok(c.query_row(sql, [], |r| r.get(0))?))
            .await
            .unwrap()
    }

    /// A worker paired through the store, with one found and one missing tool.
    async fn worker(&self, name: &'static str) -> i64 {
        self.store
            .write(move |tx| {
                let now = now_millis();
                let code = workers::create_pairing_code(tx, now, &OWNER)?.code;
                let paired = workers::pair(
                    tx,
                    now,
                    &PairRequest {
                        code: &code,
                        name,
                        version: "0.1.0",
                        address: Some("10.0.0.5"),
                    },
                )?;
                let tool = |name: &str, status| Tool {
                    name: name.into(),
                    version: "1.2.3".into(),
                    path: format!("C:\\tools\\{name}.exe"),
                    status,
                    signed_in: SignedIn::Unknown,
                };
                workers::record_tools(
                    tx,
                    now,
                    paired.worker.id,
                    &[
                        tool("claude", ToolStatus::Ok),
                        tool("codex", ToolStatus::Missing),
                    ],
                )?;
                Ok(paired.worker.id)
            })
            .await
            .unwrap()
    }

    async fn seen(&self, id: i64, at: i64) {
        self.store
            .write(move |tx| {
                remote_runs::heartbeat(tx, at, id, Some("10.0.0.9"), &[])?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn pause(&self, id: i64) {
        self.store
            .write(move |tx| {
                let settings = Settings {
                    enabled: false,
                    ..Settings::default()
                };
                workers::update_settings(tx, now_millis(), &OWNER, id, None, &settings)?;
                Ok(())
            })
            .await
            .unwrap();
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

/// The command shown when the server has no worker program beside it.
fn setup_line(address: &str, code: &str) -> String {
    format!(r".\aurora-worker.exe setup {address} {code}")
}

/// The text of the element with this id.
fn text_of<'a>(body: &'a str, id: &str) -> &'a str {
    let after = body.split_once(&format!("id=\"{id}\">")).expect(id).1;
    after.split_once('<').unwrap().0
}

/// The markup of one worker's row.
fn row(body: &str, id: i64) -> &str {
    let start = body
        .find(&format!("id=\"worker-{id}\""))
        .unwrap_or_else(|| panic!("no row for worker {id}"));
    let rest = &body[start..];
    &rest[..rest.find("</li>").unwrap()]
}

/// The markup of the dialog with this id.
fn dialog<'a>(body: &'a str, id: &str) -> &'a str {
    let rest = body.split_once(&format!("id=\"{id}\"")).expect(id).1;
    &rest[..rest.find("</dialog>").unwrap()]
}

#[tokio::test]
async fn the_planning_chat_offers_a_tool_a_connected_computer_has() {
    let server = Server::start().await;
    server.worker("DESK").await;
    let project = r#"{"key":"AA","name":"A"}"#;
    server.api("POST", "/projects", project).await;
    server
        .api("POST", "/projects/AA/issue-types", r#"{"name":"Task"}"#)
        .await;
    server
        .api("POST", "/projects/AA/issues", r#"{"title":"one"}"#)
        .await;
    let made = server
        .api("POST", "/projects/AA/issues/1/chats", r#"{"agent":0}"#)
        .await;
    assert_eq!(made.status, 201, "{}", made.body);
    let chat = server.number("SELECT id FROM card_chat").await;
    let planner = server.number("SELECT agent_id FROM card_chat").await;
    let gone = r#"{"command":"no-such-program-here"}"#;
    server
        .api("PATCH", &format!("/agents/{planner}"), gone)
        .await;

    let fragment = format!("/p/AA/1/chats/{chat}");
    let shown = server.get(&fragment, &server.owner).await;
    assert!(shown.body.contains("No AI tool chosen"), "{}", shown.body);
    assert!(
        shown.body.contains("Claude Code, Opus on DESK"),
        "{}",
        shown.body
    );

    let tool = format!("/chats/{chat}/tool");
    let unknown = r#"{"choice":"worker/codex/opus"}"#;
    let refused = server.api("POST", &tool, unknown).await;
    assert_eq!(refused.status, 422, "{}", refused.body);
    let picked = r#"{"choice":"worker/claude/opus"}"#;
    let chosen = server.api("POST", &tool, picked).await;
    assert_eq!(chosen.status, 200, "{}", chosen.body);
    // The card is no idea, so choosing starts no planning.
    let runs = "SELECT COUNT(*) FROM run";
    assert_eq!(server.number(runs).await, 0);
    let set = server
        .number(
            "SELECT COUNT(*) FROM agent WHERE placement = 'worker' AND tool = 'claude'
             AND model = 'opus' AND command = 'claude' AND args LIKE '%opus%'",
        )
        .await;
    assert_eq!(set, 1);
    let shown = server.get(&fragment, &server.owner).await;
    assert!(!shown.body.contains("No AI tool chosen"), "{}", shown.body);
}

#[tokio::test]
async fn the_planning_of_a_new_idea_waits_for_a_tool_and_then_starts() {
    let server = Server::start_as(true).await;
    server.worker("DESK").await;
    let project = r#"{"key":"AA","name":"A"}"#;
    server.api("POST", "/projects", project).await;
    server
        .api("POST", "/projects/AA/issue-types", r#"{"name":"Task"}"#)
        .await;
    server
        .api("POST", "/projects/AA/issues", r#"{"title":"one"}"#)
        .await;
    // The planner is made on a card that is no idea, and loses its program.
    let chats = "/projects/AA/issues/1/chats";
    server.api("POST", chats, r#"{"agent":0}"#).await;
    let chat = server.number("SELECT id FROM card_chat").await;
    let planner = server.number("SELECT agent_id FROM card_chat").await;
    let gone = r#"{"command":"no-such-program-here"}"#;
    server
        .api("PATCH", &format!("/agents/{planner}"), gone)
        .await;
    server
        .api(
            "POST",
            "/projects/AA/columns",
            r#"{"name":"Idea","state_type":"idea"}"#,
        )
        .await;
    let column = server
        .number("SELECT id FROM \"column\" WHERE state_type = 'idea'")
        .await;
    let moved = format!(r#"{{"column_id":{column}}}"#);
    server
        .api("POST", "/projects/AA/issues/1/move", &moved)
        .await;

    let runs = "SELECT COUNT(*) FROM run";
    let opened = server.api("POST", chats, r#"{"agent":0}"#).await;
    assert_eq!(opened.status, 201, "{}", opened.body);
    assert_eq!(server.number(runs).await, 0);

    let fragment = format!("/p/AA/1/chats/{chat}");
    let shown = server.get(&fragment, &server.owner).await;
    assert!(shown.body.contains("No AI tool chosen"), "{}", shown.body);
    let tool = format!("/chats/{chat}/tool");
    let picked = r#"{"choice":"worker/claude/opus"}"#;
    let chosen = server.api("POST", &tool, picked).await;
    assert_eq!(chosen.status, 200, "{}", chosen.body);
    assert_eq!(server.number(runs).await, 1);
    server.api("POST", chats, r#"{"agent":0}"#).await;
    assert_eq!(server.number(runs).await, 1);
    let messages = "SELECT COUNT(*) FROM chat_message";
    assert_eq!(server.number(messages).await, 1);
}

#[tokio::test]
async fn no_workers_yet() {
    let server = Server::start().await;
    let page = server.get("/settings/workers", &server.owner).await;
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("No workers yet"));
    assert!(page.body.contains("Set the public address first"));
    assert!(page.body.contains("data-dialog=\"add-worker\""));
    assert!(!page.body.contains("pairing-ready"));
    // The owner's Settings tab bar holds the page, with the tab marked current.
    assert!(
        page.body
            .contains("href=\"/settings/workers\" aria-current=\"page\"")
    );
}

#[tokio::test]
async fn online_offline_and_paused_workers() {
    let server = Server::start().await;
    let online = server.worker("ONLINE-PC").await;
    let offline = server.worker("OFFLINE-PC").await;
    let paused = server.worker("PAUSED-PC").await;
    let now = now_millis();
    server.seen(online, now).await;
    server.seen(offline, now - 5 * 60 * 1000).await;
    server.seen(paused, now).await;
    server.pause(paused).await;

    let page = server.get("/settings/workers", &server.owner).await;
    assert_eq!(page.status, 200, "{}", page.body);
    let details = |id: i64| dialog(&page.body, &format!("worker-window-{id}"));
    let switch = "role=\"switch\" name=\"state\" value=\"enabled\"";

    let on = row(&page.body, online);
    assert!(on.contains("data-state=\"online\""));
    assert!(on.contains("ONLINE-PC") && on.contains("Online"));
    assert!(on.contains("just now"));
    assert!(on.contains("1.2.3"));
    assert!(on.contains("missing"), "a missing tool is marked: {on}");
    let on = details(online);
    assert!(on.contains("10.0.0.9"), "the last address: {on}");
    assert!(on.contains("C:\\tools\\claude.exe"));
    assert!(on.contains("Runs now") && on.contains("0 of 1 place used"));
    assert!(on.contains("Paired, version 0.1.0"));
    assert!(on.contains(&format!("{switch} checked")));

    let off = row(&page.body, offline);
    assert!(off.contains("data-state=\"offline\""));
    assert!(off.contains("5 minutes ago"));

    assert!(row(&page.body, paused).contains("data-state=\"paused\""));
    let stopped = details(paused);
    assert!(stopped.contains("Still connected"));
    let changed = stopped.find("Changed whether it takes runs").unwrap();
    // The history is newest first.
    assert!(changed < stopped.find("Paired, version").unwrap());
    // The paused worker's switch is off, and "paused" is what the form sends.
    assert!(stopped.contains(switch) && !stopped.contains(&format!("{switch} checked")));
    assert!(stopped.contains("type=\"hidden\" name=\"state\" value=\"paused\""));
}

#[tokio::test]
async fn a_pairing_code_is_shown_once() {
    let server = Server::start().await;
    let owner = server.owner.clone();
    let form = "request_id=form-pair-0001";
    let made = server.post("/workers/pairing-codes", &owner, form).await;
    assert_eq!(made.status, 200, "{}", made.body);
    assert!(made.head.contains("cache-control: no-store"));
    let code = text_of(&made.body, "pairing-code").to_string();
    assert_eq!(code.len(), 9, "{code}");
    assert_eq!(
        text_of(&made.body, "pairing-command"),
        setup_line("http://localhost", &code)
    );
    assert!(made.body.contains("data-copy=\"pairing-command\""));
    assert!(made.body.contains("pairing-ready") && made.body.contains("data-open-on-load"));
    assert!(
        made.body.contains("works once, for 10 minutes."),
        "{}",
        dialog(&made.body, "pairing-ready")
    );

    // The browser can be left on the form's address; opening it shows the tab.
    let opened = server.get("/workers/pairing-codes", &owner).await;
    assert_eq!(opened.status, 303, "{}", opened.body);
    assert!(opened.head.contains("location: /settings/workers\r\n"));

    let again = server.post("/workers/pairing-codes", &owner, form).await;
    assert_eq!(again.status, 303);
    assert!(
        again
            .head
            .contains("location: /settings/workers?done=repeated")
    );
    assert!(!again.body.contains(&code));
    assert_eq!(server.number("SELECT COUNT(*) FROM pairing_codes").await, 1);
    let listed = server.get("/settings/workers?done=repeated", &owner).await;
    assert!(listed.body.contains("shown only once"));
    assert!(!listed.body.contains(&code));
}

#[tokio::test]
async fn the_pairing_command_follows_the_stored_public_address_without_a_restart() {
    let server = Server::start().await;
    let owner = server.owner.clone();
    let command = |body: &str| text_of(body, "pairing-command").to_string();

    server
        .store
        .set_public_url(OWNER, Some("http://tracker.example:8787/".into()), None)
        .await
        .unwrap();
    let page = server.get("/settings/workers", &owner).await;
    assert!(!page.body.contains("Set the public address first"));
    let made = server
        .post(
            "/workers/pairing-codes",
            &owner,
            "request_id=form-pair-0101",
        )
        .await;
    assert_eq!(made.status, 200, "{}", made.body);
    let code = text_of(&made.body, "pairing-code").to_string();
    assert_eq!(
        command(&made.body),
        setup_line("http://tracker.example:8787", &code) + " --allow-http"
    );

    server
        .store
        .set_public_url(OWNER, None, None)
        .await
        .unwrap();
    let page = server.get("/settings/workers", &owner).await;
    assert!(page.body.contains("Set the public address first"));
    let made = server
        .post(
            "/workers/pairing-codes",
            &owner,
            "request_id=form-pair-0102",
        )
        .await;
    let code = text_of(&made.body, "pairing-code").to_string();
    assert_eq!(command(&made.body), setup_line("http://localhost", &code));
}

#[tokio::test]
async fn settings_are_saved_once_and_refusals_keep_the_form_open() {
    let server = Server::start().await;
    let owner = server.owner.clone();
    let id = server.worker("OFFICE-PC").await;
    let path = format!("/workers/{id}/settings");
    let form = "request_id=form-set-0001&version=1&state=enabled&max_runs=3\
                &state=paused&tool_runs.name=claude&tool_runs.value=1&tool_runs.name=codex\
                &tool_runs.value=&agents_scope=any&projects_scope=any&work_dir=D%3A%5Cw\
                &custom_tools.name=make&custom_tools.value=make+--version&lease_secs=600";
    let saved = server.post(&path, &owner, form).await;
    assert_eq!(saved.status, 303, "{}", saved.body);
    assert!(saved.head.contains(&format!(
        "location: /settings/workers?done=saved#worker-{id}"
    )));
    let again = server.post(&path, &owner, form).await;
    assert_eq!(again.status, 303);
    assert_eq!(
        server
            .number("SELECT COUNT(*) FROM event WHERE kind = 'worker.settings_changed'")
            .await,
        1
    );
    let page = server.get("/settings/workers?done=saved", &owner).await;
    let mine = dialog(&page.body, &format!("worker-window-{id}"));
    assert!(mine.contains("value=\"3\""));
    assert!(mine.contains("role=\"switch\" name=\"state\" value=\"enabled\" checked"));
    assert!(mine.contains("aria-label=\"Runs at once with claude\" value=\"1\""));
    assert!(mine.contains("value=\"make --version\""));
    assert!(mine.contains("D:\\w"));

    let bad = form
        .replace("form-set-0001", "form-set-0002")
        .replace("max_runs=3", "max_runs=many");
    let refused = server.post(&path, &owner, &bad).await;
    assert_eq!(refused.status, 422, "{}", refused.body);
    assert!(refused.body.contains("Runs at once must be a whole number"));
    let window = dialog(&refused.body, &format!("worker-window-{id}"));
    assert!(window[..window.find('>').unwrap()].contains("data-open-on-load"));
}

#[tokio::test]
async fn revoking_asks_first_and_ends_the_worker() {
    let server = Server::start().await;
    let owner = server.owner.clone();
    let id = server.worker("OLD-PC").await;
    let page = server.get("/settings/workers", &owner).await;
    assert!(page.body.contains(&format!("id=\"revoke-worker-{id}\"")));
    assert!(page.body.contains("This cannot be undone."));

    let path = format!("/workers/{id}/revoke");
    let done = server.post(&path, &owner, "request_id=form-rev-0001").await;
    assert_eq!(done.status, 303, "{}", done.body);
    assert!(
        done.head
            .contains("location: /settings/workers?done=revoked")
    );
    let repeated = server.post(&path, &owner, "request_id=form-rev-0001").await;
    assert_eq!(repeated.status, 303);

    let page = server.get("/settings/workers?done=revoked", &owner).await;
    assert!(page.body.contains("The worker was revoked."));
    assert!(page.body.contains("No workers yet"));
    assert!(page.body.contains("1 revoked worker"));
    assert!(!page.body.contains(&format!("id=\"worker-{id}\"")));
}

#[tokio::test]
async fn only_the_owner_sees_the_page() {
    let server = Server::start().await;
    let member = server.member().await;
    let page = server.get("/settings/workers", &member).await;
    assert_eq!(page.status, 403, "{}", page.body);
    let keys = server.get("/settings/keys", &member).await;
    assert_eq!(keys.status, 200);
    assert!(!keys.body.contains("href=\"/settings/workers\""));
    for path in ["/workers/pairing-codes", "/workers/1/revoke"] {
        let resp = server.post(path, &member, "request_id=form-x-0001").await;
        assert_eq!(resp.status, 403, "{path}: {}", resp.body);
    }
    assert_eq!(server.number("SELECT COUNT(*) FROM pairing_codes").await, 0);
}

const DOWNLOAD: &str = "/settings/workers/aurora-worker.exe";

/// A second server on the same store that offers `program`.
async fn offering(server: &Server, program: std::path::PathBuf) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(aurora::serve_secure(
        listener,
        server.store.clone(),
        std::future::pending(),
        aurora::ShutdownHooks::new(),
        None,
        aurora::Security {
            worker_program: Some(program),
            ..aurora::Security::default()
        },
    ));
    addr
}

#[tokio::test]
async fn the_owner_downloads_the_worker_and_only_that_file() {
    let server = Server::start().await;
    let folder = tempfile::tempdir().unwrap();
    let program = folder.path().join("aurora-worker.exe");
    std::fs::write(&program, "MZ the worker").unwrap();
    std::fs::write(folder.path().join("secret.txt"), "not for download").unwrap();
    let addr = offering(&server, program.clone()).await;
    let get = |path: String, cookie: String| async move {
        send(addr, "GET", &path, &[("Cookie", &cookie)], "").await
    };
    let owner = server.owner.clone();

    let file = get(DOWNLOAD.into(), owner.clone()).await;
    assert_eq!(file.status, 200, "{}", file.body);
    assert_eq!(file.body, "MZ the worker");
    assert!(
        file.head
            .contains("content-disposition: attachment; filename=\"aurora-worker.exe\"")
    );

    let page = get("/settings/workers".into(), owner.clone()).await;
    assert!(page.body.contains(&format!("href=\"{DOWNLOAD}\"")));
    assert!(!page.body.contains("data-worker-program=\"missing\""));
    let made = send(
        addr,
        "POST",
        "/workers/pairing-codes",
        &[
            ("Cookie", &owner),
            ("Origin", "http://localhost"),
            ("Content-Type", "application/x-www-form-urlencoded"),
        ],
        "request_id=form-pair-0201",
    )
    .await;
    let code = text_of(&made.body, "pairing-code");
    assert_eq!(
        text_of(&made.body, "pairing-command"),
        format!(
            r"&amp; &quot;$HOME\Downloads\aurora-worker.exe&quot; setup http://localhost {code}"
        )
    );
    assert!(made.body.contains("unsigned program"));

    let member = server.member().await;
    let refused = get(DOWNLOAD.into(), member).await;
    assert_eq!(refused.status, 403);
    assert!(!refused.body.contains("MZ the worker"));
    let anonymous = get(DOWNLOAD.into(), String::new()).await;
    assert_eq!(anonymous.status, 303);
    assert!(!anonymous.body.contains("MZ the worker"));

    for other in [
        "/settings/workers/secret.txt",
        "/settings/workers/aurora-worker.exe/../secret.txt",
        "/settings/workers/..%2Fsecret.txt",
    ] {
        let resp = get(other.into(), owner.clone()).await;
        assert_eq!(resp.status, 404, "{other}");
        assert!(!resp.body.contains("not for download"));
    }
    let named = get(format!("{DOWNLOAD}?file=secret.txt"), owner.clone()).await;
    assert_eq!(named.body, "MZ the worker");

    // Taken away again: the page says so and offers no button.
    std::fs::remove_file(&program).unwrap();
    assert_eq!(get(DOWNLOAD.into(), owner.clone()).await.status, 404);
    let page = get("/settings/workers".into(), owner).await;
    assert!(page.body.contains("data-worker-program=\"missing\""));
    assert!(page.body.contains("AURORA_WORKER_PROGRAM"));
    assert!(!page.body.contains(&format!("href=\"{DOWNLOAD}\"")));
}
