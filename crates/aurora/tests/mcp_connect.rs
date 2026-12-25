//! Connecting an assistant: the one-click connection against a stand-in
//! `claude` program, and the browser sign-in from its metadata to a call with
//! the key it hands out. The server is its own process, so that the settings
//! it changes are those of a throwaway home folder.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use aurora_store::{Store, auth, now_millis};
use serde_json::{Value, json};

use crate::common::harness;

struct Home {
    server: Option<harness::Server>,
    addr: String,
    session: String,
    member: String,
    log: PathBuf,
    folder: PathBuf,
    dir: tempfile::TempDir,
}

impl Drop for Home {
    fn drop(&mut self) {
        if let Some(mut server) = self.server.take() {
            server.kill();
        }
    }
}

struct Resp {
    status: u16,
    head: String,
    body: String,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body)
            .unwrap_or_else(|_| panic!("{}: {}", self.status, self.body))
    }

    fn header(&self, name: &str) -> &str {
        self.head
            .lines()
            .filter_map(|line| line.split_once(": "))
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
            .unwrap_or_default()
    }
}

#[cfg(windows)]
fn fake_claude(bin: &Path) {
    std::fs::write(
        bin.join("claude.cmd"),
        "@echo off\r\n>>\"%FAKE_LOG%\" echo [%CD%] %*\r\nif not \"%2\"==\"add\" exit /b 0\r\nif not exist \"%FAKE_LOG%.fail\" exit /b 0\r\necho refused %*\r\nexit /b 1\r\n",
    )
    .unwrap();
}

#[cfg(unix)]
fn fake_claude(bin: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let program = bin.join("claude");
    std::fs::write(
        &program,
        "#!/bin/sh\necho \"[$(pwd)] $*\" >> \"$FAKE_LOG\"\n[ \"$2\" = add ] || exit 0\n[ -e \"$FAKE_LOG.fail\" ] || exit 0\necho \"refused $*\"\nexit 1\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
}

impl Home {
    fn start() -> Home {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("test.db");
        harness::bootstrap(&db);
        let (session, member) = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(async {
                let store = Store::open(&db).unwrap();
                let tokens = store
                    .write(|tx| {
                        tx.execute(
                            "INSERT INTO user (id, name, kind, role) VALUES (7, 'member', 'human', 'member')",
                            [],
                        )?;
                        let owner = auth::open_session(tx, now_millis(), 1)?.token;
                        Ok((owner, auth::open_session(tx, now_millis(), 7)?.token))
                    })
                    .await
                    .unwrap();
                store.close().await;
                tokens
            });
        let at = |name: &str| dir.path().join(name);
        let (bin, home, folder) = (at("bin"), at("home"), at("folder"));
        for made in [&bin, &home, &folder] {
            std::fs::create_dir(made).unwrap();
        }
        fake_claude(&bin);
        let log = at("claude.log");
        let path = std::env::join_paths(std::iter::once(bin).chain(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        )))
        .unwrap();
        let home = home.to_str().unwrap();
        let mut server = harness::Server::spawn_with(
            &db,
            None,
            &[
                ("PATH", path.to_str().unwrap()),
                ("FAKE_LOG", log.to_str().unwrap()),
                ("HOME", home),
                ("USERPROFILE", home),
                ("APPDATA", home),
                ("CLAUDE_CONFIG_DIR", home),
                ("CODEX_HOME", home),
            ],
        );
        server.wait_ready(Duration::from_secs(30)).unwrap();
        Home {
            addr: server.addr.clone(),
            server: Some(server),
            session,
            member,
            log,
            folder,
            dir,
        }
    }

    fn send(&self, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Resp {
        let host = &self.addr;
        let mut text = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
        for (key, value) in headers {
            text.push_str(&format!("{key}: {value}\r\n"));
        }
        text.push_str(&format!("Content-Length: {}\r\n\r\n{body}", body.len()));
        let mut stream = TcpStream::connect(&self.addr).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(60)))
            .unwrap();
        stream.write_all(text.as_bytes()).unwrap();
        let mut raw = String::new();
        stream.read_to_string(&mut raw).unwrap();
        let (head, body) = raw.split_once("\r\n\r\n").unwrap();
        Resp {
            status: head.split(' ').nth(1).unwrap().parse().unwrap(),
            head: head.to_string(),
            body: body.to_string(),
        }
    }

    fn cookie(token: &str) -> String {
        format!("aurora_session={token}")
    }

    fn get(&self, path: &str) -> Resp {
        self.send("GET", path, &[("Cookie", &Home::cookie(&self.session))], "")
    }

    fn post_as(&self, token: &str, path: &str, kind: &str, body: &str) -> Resp {
        let origin = format!("http://{}", self.addr);
        self.send(
            "POST",
            path,
            &[
                ("Cookie", &Home::cookie(token)),
                ("Origin", &origin),
                ("Content-Type", kind),
            ],
            body,
        )
    }

    fn setup(&self, what: &str, body: Value) -> Resp {
        let path = format!("/mcp-setup/{what}");
        self.post_as(&self.session, &path, "application/json", &body.to_string())
    }

    fn form(&self, path: &str, body: &str) -> Resp {
        self.post_as(&self.session, path, FORM, body)
    }

    /// The status of an MCP call with this key.
    fn call(&self, key: &str) -> u16 {
        self.tool(key, json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}))
            .status
    }

    fn tool(&self, key: &str, message: Value) -> Resp {
        self.send(
            "POST",
            "/mcp",
            &[
                ("Authorization", &format!("Bearer {key}")),
                ("Content-Type", "application/json"),
            ],
            &message.to_string(),
        )
    }

    fn log(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }
}

const FORM: &str = "application/x-www-form-urlencoded";

fn last_key(text: &str) -> String {
    let at = text.rfind("Bearer ").expect("a key") + 7;
    text[at..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

#[test]
fn one_click_adds_aurora_to_claude_code_and_again_ends_the_first_key() {
    let home = Home::start();
    let folder = home.folder.to_str().unwrap();
    std::fs::write(
        home.dir.path().join("home").join(".claude.json"),
        json!({"projects": {folder: {"mcpServers": {"aurora": {
            "type": "http", "url": format!("http://{}/mcp", home.addr)
        }}}}})
        .to_string(),
    )
    .unwrap();

    let page = home.get("/settings/mcp").body;
    assert!(page.contains("Not connected on this computer"), "{page}");
    assert!(page.contains("data-action=\"connect-mcp-client\" data-client=\"claude\""));

    let first = home.setup("connect", json!({"client": "claude", "scope": "write"}));
    assert_eq!(first.status, 200, "{}", first.body);
    let log = home.log();
    let old = last_key(&log);
    assert!(
        !first.body.contains(&old),
        "the key stays out of the answer"
    );
    // The stand-in never calls the server, which is what this says.
    assert_eq!(
        first.json(),
        json!({"connected": true, "answered": false, "replaced": 1})
    );
    for part in [
        "mcp remove --scope user aurora",
        "mcp add --scope user --transport http aurora",
        "/mcp",
        "mcp remove --scope local aurora",
        "mcp get aurora",
    ] {
        assert!(log.contains(part), "{part}: {log}");
    }
    let local = log
        .lines()
        .find(|line| line.contains("--scope local"))
        .unwrap();
    assert!(local.contains("folder]"), "in that folder: {local}");
    assert_eq!(home.call(&old), 200);

    let page = home.get("/settings/mcp?done=replaced").body;
    assert!(page.contains("data-action=\"open-mcp-client\""), "{page}");
    assert!(page.contains("Older Aurora entries"));
    assert!(!page.contains(&old));

    let again = home.setup("connect", json!({"client": "claude", "scope": "read"}));
    assert_eq!(again.status, 200, "{}", again.body);
    let new = last_key(&home.log());
    assert_ne!(old, new);
    assert_eq!(home.call(&old), 401, "the earlier key has ended");
    assert_eq!(home.call(&new), 200);

    // A refusal leaves the working connection and shows no key.
    std::fs::write(format!("{}.fail", home.log.display()), "").unwrap();
    let failed = home.setup("connect", json!({"client": "claude", "scope": "write"}));
    assert_eq!(failed.status, 409, "{}", failed.body);
    let unused = last_key(&home.log());
    assert!(
        failed.body.contains("Claude Code refused"),
        "{}",
        failed.body
    );
    assert!(!failed.body.contains(&unused));
    assert_eq!(home.call(&unused), 401);

    let gone = home.setup("disconnect", json!({"client": "claude"}));
    assert_eq!(gone.status, 200, "{}", gone.body);
    assert_eq!(home.call(&new), 401);
}

#[test]
fn codex_gets_an_entry_in_its_settings_and_loses_it_again() {
    let home = Home::start();
    let file = home.dir.path().join("home").join("config.toml");
    std::fs::write(&file, "model = \"mine\"\n").unwrap();
    let made = home.setup("connect", json!({"client": "codex", "scope": "write"}));
    assert_eq!(made.status, 200, "{}", made.body);
    let config = std::fs::read_to_string(&file).unwrap();
    assert!(config.starts_with("model = \"mine\""), "{config}");
    assert_eq!(home.call(&last_key(&config)), 200);
    let gone = home.setup("disconnect", json!({"client": "codex"}));
    assert_eq!(gone.status, 200, "{}", gone.body);
    assert!(!std::fs::read_to_string(&file).unwrap().contains("aurora"));
    assert_eq!(home.call(&last_key(&config)), 401);
}

#[test]
fn one_click_is_only_for_the_owner_on_this_machine() {
    let home = Home::start();
    let body = json!({"client": "claude", "scope": "write"}).to_string();
    let member = home.post_as(
        &home.member,
        "/mcp-setup/connect",
        "application/json",
        &body,
    );
    assert_eq!(member.status, 403, "{}", member.body);
    let origin = format!("http://{}", home.addr);
    let cookie = Home::cookie(&home.session);
    let base = [
        ("Cookie", cookie.as_str()),
        ("Content-Type", "application/json"),
    ];
    let mut passed_on = base.to_vec();
    passed_on.extend([
        ("Origin", origin.as_str()),
        ("X-Forwarded-For", "192.0.2.1"),
    ]);
    let mut foreign = base.to_vec();
    foreign.push(("Origin", "http://evil.example"));
    for headers in [&passed_on, &foreign, &base.to_vec()] {
        let refused = home.send("POST", "/mcp-setup/connect", headers, &body);
        assert_eq!(refused.status, 403, "{}", refused.body);
    }
    assert_eq!(home.log(), "");
}

#[test]
fn the_script_signs_in_and_holds_no_key() {
    let home = Home::start();
    let script = home.form("/mcp-setup/script", "");
    assert_eq!(script.status, 200, "{}", script.body);
    assert!(
        script
            .header("content-disposition")
            .contains("connect-aurora.cmd")
    );
    assert_eq!(script.header("cache-control"), "no-store");
    assert!(script.body.contains(&format!("http://{}/mcp", home.addr)));
    assert!(script.body.contains("claude mcp login aurora"));
    assert!(!script.body.contains("aur_"));
}

// ---- the browser sign-in ----

const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

fn ask(client: &str, redirect: &str) -> String {
    format!(
        "response_type=code&client_id={client}&redirect_uri={redirect}&state=s%201&code_challenge={CHALLENGE}&code_challenge_method=S256"
    )
}

const REDIRECT: &str = "http%3A%2F%2Flocalhost%3A4567%2Fcallback";

fn register(home: &Home, redirect: &str) -> Resp {
    let body = json!({"client_name": "Claude Code (aurora)", "redirect_uris": [redirect]});
    home.send(
        "POST",
        "/oauth/register",
        &[("Content-Type", "application/json")],
        &body.to_string(),
    )
}

fn client(home: &Home) -> String {
    let made = register(home, "http://localhost:4567/callback");
    assert_eq!(made.status, 201, "{}", made.body);
    made.json()["client_id"].as_str().unwrap().to_string()
}

fn allow(home: &Home, client: &str, extra: &str) -> String {
    let allowed = home.form(
        "/oauth/authorize",
        &format!("{}{extra}&answer=allow", ask(client, REDIRECT)),
    );
    assert_eq!(allowed.status, 200, "{}", allowed.body);
    assert_eq!(allowed.header("cache-control"), "no-store");
    let to = allowed.header("refresh");
    let back = to
        .strip_prefix("0; url=http://localhost:4567/callback?code=")
        .expect(to);
    let (code, state) = back.split_once('&').unwrap();
    assert_eq!(state, "state=s%201");
    code.to_string()
}

fn exchange(home: &Home, client: &str, code: &str, verifier: &str) -> Resp {
    home.send(
        "POST",
        "/oauth/token",
        &[("Content-Type", FORM)],
        &format!(
            "grant_type=authorization_code&code={code}&client_id={client}&redirect_uri={REDIRECT}&code_verifier={verifier}"
        ),
    )
}

#[test]
fn an_app_signs_in_through_the_browser_and_can_be_ended() {
    let home = Home::start();
    let base = format!("http://{}", home.addr);

    // A refused call leads to the sign-in.
    let refused = home.send(
        "POST",
        "/mcp",
        &[("Content-Type", "application/json")],
        "{}",
    );
    assert_eq!(refused.status, 401);
    let place = format!("{base}/.well-known/oauth-protected-resource");
    assert!(refused.header("www-authenticate").contains(&place));
    let resource = home.send("GET", "/.well-known/oauth-protected-resource/mcp", &[], "");
    assert_eq!(resource.json()["resource"], format!("{base}/mcp"));
    assert_eq!(resource.json()["authorization_servers"], json!([base]));
    let facts = home
        .send("GET", "/.well-known/oauth-authorization-server", &[], "")
        .json();
    assert_eq!(facts["issuer"], base);
    assert_eq!(facts["code_challenge_methods_supported"], json!(["S256"]));

    let client = client(&home);
    let path = format!("/oauth/authorize?{}", ask(&client, REDIRECT));
    let anonymous = home.send("GET", &path, &[], "");
    assert_eq!(anonymous.status, 303);
    assert!(
        anonymous
            .header("location")
            .starts_with("/sign-in?next=%2Foauth%2Fauthorize")
    );
    let page = home.get(&path);
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("Allow Claude Code to use Aurora?"));

    let code = allow(&home, &client, "");
    let made = exchange(&home, &client, &code, VERIFIER);
    assert_eq!(made.status, 200, "{}", made.body);
    assert_eq!(made.header("cache-control"), "no-store");
    let key = made.json()["access_token"].as_str().unwrap().to_string();
    assert_eq!(made.json()["token_type"], "Bearer");
    assert_eq!(home.call(&key), 200);
    // Once only.
    assert_eq!(exchange(&home, &client, &code, VERIFIER).status, 400);

    let keys = home.get("/settings/keys").body;
    assert!(keys.contains("Claude Code, signed in"));
    let status = home.get("/mcp-setup/status").json();
    assert!(status["latest"].as_i64().unwrap() > 0);

    let ended = home.send(
        "POST",
        "/oauth/revoke",
        &[("Content-Type", FORM)],
        &format!("token={key}"),
    );
    assert_eq!(ended.status, 200);
    assert_eq!(home.call(&key), 401);
}

#[test]
fn a_read_only_sign_in_cannot_change_anything() {
    let home = Home::start();
    let client = client(&home);
    let code = allow(&home, &client, "&read_only=yes");
    let made = exchange(&home, &client, &code, VERIFIER).json();
    assert_eq!(made["scope"], "read");
    let answer = home.tool(
        made["access_token"].as_str().unwrap(),
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "create_issue", "arguments": {"project": "WEB", "title": "x"}
        }}),
    );
    assert!(answer.body.contains("read-only"), "{}", answer.body);
}

#[test]
fn a_sign_in_that_cannot_be_trusted_goes_nowhere() {
    let home = Home::start();
    let client = client(&home);
    assert_eq!(register(&home, "https://evil.example/callback").status, 400);

    let evil = "http%3A%2F%2Fevil.example%2Fcallback";
    for query in [
        ask(&client, evil),
        ask("app-zz", REDIRECT),
        ask(&client, REDIRECT).replace("S256", "plain"),
    ] {
        let page = home.get(&format!("/oauth/authorize?{query}"));
        assert_eq!(page.status, 400, "{query}");
        let posted = home.form("/oauth/authorize", &format!("{query}&answer=allow"));
        assert_eq!(posted.status, 400, "{query}");
        assert_eq!(posted.header("refresh"), "");
        assert_eq!(posted.header("location"), "");
    }

    // Another site cannot press Allow.
    let cookie = Home::cookie(&home.session);
    let body = format!("{}&answer=allow", ask(&client, REDIRECT));
    for origin in [Some("http://evil.example"), None] {
        let mut headers = vec![("Cookie", cookie.as_str()), ("Content-Type", FORM)];
        headers.extend(origin.map(|origin| ("Origin", origin)));
        let forged = home.send("POST", "/oauth/authorize", &headers, &body);
        assert_eq!(forged.status, 403, "{}", forged.body);
    }

    // Cancel tells the app, without a code.
    let cancelled = home.form(
        "/oauth/authorize",
        &format!("{}&answer=cancel", ask(&client, REDIRECT)),
    );
    let to = cancelled.header("refresh");
    assert!(
        to.contains("error=access_denied") && !to.contains("code="),
        "{to}"
    );

    // A wrong verifier uses the code up.
    let code = allow(&home, &client, "");
    let wrong = "x".repeat(43);
    assert_eq!(exchange(&home, &client, &code, &wrong).status, 400);
    assert_eq!(exchange(&home, &client, &code, VERIFIER).status, 400);
}
