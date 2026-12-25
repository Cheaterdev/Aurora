//! The one-click connection on the machine that runs the server: a new key,
//! and the client's own settings changed to use it. Claude Code changes its
//! settings itself (`claude mcp add`), because it rewrites that file while it
//! runs; Codex is given an entry in its `config.toml`.

use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use aurora_store::auth::{self as store_auth, Principal, Scope};
use aurora_store::{Rejection, Store, StoreError, fsio, now_millis};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode, Uri, header, uri::Authority};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::Mutex;
use toml_edit::{DocumentMut, InlineTable, Item, Table, value};

use super::super::no_store;
use crate::routes::{ApiError, ApiJson, ApiResult};
use crate::shield::Peer;

mod launch;

/// One change of a client's settings at a time.
static CHANGING: Mutex<()> = Mutex::const_new(());
const PROGRAM_TIME: Duration = Duration::from_secs(20);

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(in crate::pages) enum Client {
    Codex,
    Claude,
}

impl Client {
    /// The key a connection uses. There is one per client on this machine: a
    /// new connection ends the key of the one before.
    pub(super) fn key_name(self) -> &'static str {
        match self {
            Client::Codex => "Codex on the Aurora computer",
            Client::Claude => "Claude Code on the Aurora computer",
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::pages) struct Connect {
    client: Client,
    scope: Scope,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::pages) struct Which {
    client: Client,
}

pub(super) fn is_local(peer: Option<&Extension<ConnectInfo<Peer>>>, headers: &HeaderMap) -> bool {
    if !peer.is_some_and(|Extension(ConnectInfo(Peer(address)))| address.ip().is_loopback())
        || [
            "forwarded",
            "x-forwarded-for",
            "x-forwarded-host",
            "x-forwarded-proto",
        ]
        .iter()
        .any(|name| headers.contains_key(*name))
    {
        return false;
    }
    headers
        .get(header::HOST)
        .and_then(|host| host.to_str().ok())
        .and_then(|host| host.parse::<Authority>().ok())
        .is_some_and(|host| {
            let host = host.host().trim_matches(['[', ']']);
            host.eq_ignore_ascii_case("localhost")
                || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
        })
}

fn rejected(reason: Rejection) -> ApiError {
    StoreError::from(reason).into()
}

fn local_owner(
    principal: &Principal,
    peer: Option<&Extension<ConnectInfo<Peer>>>,
    headers: &HeaderMap,
) -> Result<(), ApiError> {
    if principal.is_owner() && is_local(peer, headers) {
        return Ok(());
    }
    Err(rejected(Rejection::Forbidden(
        "this is available to the owner, in a browser on the computer that runs Aurora".into(),
    )))
}

/// Why a client could not be connected.
#[derive(Debug)]
struct Failed {
    why: String,
    /// The program is not on this machine.
    missing: bool,
}

impl From<&str> for Failed {
    fn from(why: &str) -> Self {
        Failed {
            why: why.into(),
            missing: false,
        }
    }
}

impl IntoResponse for Failed {
    fn into_response(self) -> Response {
        let body = Json(json!({"error": self.why, "missing": self.missing}));
        (StatusCode::CONFLICT, body).into_response()
    }
}

fn unfinished() -> ApiError {
    rejected(Rejection::Conflict("the setup could not finish".into()))
}

/// `POST /mcp-setup/connect`. Pressing it again replaces the connection.
pub(in crate::pages) async fn connect(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    peer: Option<Extension<ConnectInfo<Peer>>>,
    headers: HeaderMap,
    ApiJson(asked): ApiJson<Connect>,
) -> ApiResult<Response> {
    local_owner(&principal, peer.as_ref(), &headers)?;
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|origin| origin.to_str().ok())
        .filter(|origin| origin.starts_with("http://") || origin.starts_with("https://"))
        .ok_or_else(|| {
            rejected(Rejection::Forbidden(
                "the setup requires a browser origin".into(),
            ))
        })?;
    let endpoint = format!("{origin}/mcp");
    // Its own task: a page that is closed half-way must not leave a key that
    // nothing uses, or an entry whose key is gone.
    tokio::spawn(run_connect(store, principal, asked, endpoint))
        .await
        .map_err(|_| unfinished())?
}

async fn run_connect(
    store: Store,
    principal: Principal,
    asked: Connect,
    endpoint: String,
) -> ApiResult<Response> {
    let _one = CHANGING.lock().await;
    let Connect { client, scope } = asked;
    let program = match client {
        Client::Codex => None,
        Client::Claude => match launch::program(client) {
            Ok(path) => Some(path),
            Err(why) => return Ok(Failed { why, missing: true }.into_response()),
        },
    };
    let made = store
        .write(move |tx| {
            store_auth::create_key(
                tx,
                now_millis(),
                &principal,
                principal.user_id,
                client.key_name(),
                scope,
            )
        })
        .await?;
    let (id, key) = (made.info.id, made.key);
    let changed = match &program {
        Some(program) => add_to_claude(program, &endpoint, &key).await,
        None => {
            let endpoint = endpoint.clone();
            tokio::task::spawn_blocking(move || {
                change_codex(|raw| update_codex(raw, &endpoint, &format!("Bearer {key}")))
            })
            .await
            .map_err(|_| unfinished())?
            .map(|()| 0)
            .map_err(Failed::from)
        }
    };
    let replaced = match changed {
        Ok(replaced) => replaced,
        Err(failed) => {
            store
                .write(move |tx| store_auth::revoke_key(tx, now_millis(), &principal, id))
                .await?;
            return Ok(failed.into_response());
        }
    };
    end_keys(&store, principal, client, Some(id)).await?;
    let mut answered = true;
    if let Some(program) = &program {
        // `claude mcp get` calls the server. Its words may hold the key and
        // change between versions; the key being used says the same.
        run_program(program, &["mcp", "get", "aurora"], &home()?).await?;
        answered = store
            .read(move |c| {
                let keys = store_auth::list_keys(c, &principal, principal.user_id)?;
                Ok(keys
                    .iter()
                    .any(|key| key.id == id && key.last_used.is_some()))
            })
            .await?;
    }
    Ok(no_store(
        Json(json!({"connected": true, "answered": answered, "replaced": replaced}))
            .into_response(),
    ))
}

/// Ends the keys of earlier connections, all but `keep`.
async fn end_keys(
    store: &Store,
    principal: Principal,
    client: Client,
    keep: Option<i64>,
) -> Result<(), StoreError> {
    store
        .write(move |tx| {
            for key in store_auth::list_keys(tx, &principal, principal.user_id)? {
                if key.revoked.is_none() && key.name == client.key_name() && Some(key.id) != keep {
                    store_auth::revoke_key(tx, now_millis(), &principal, key.id)?;
                }
            }
            Ok(())
        })
        .await
}

/// `POST /mcp-setup/disconnect`: the key ends whatever the client says.
pub(in crate::pages) async fn disconnect(
    State(store): State<Store>,
    Extension(principal): Extension<Principal>,
    peer: Option<Extension<ConnectInfo<Peer>>>,
    headers: HeaderMap,
    ApiJson(Which { client }): ApiJson<Which>,
) -> ApiResult<Response> {
    local_owner(&principal, peer.as_ref(), &headers)?;
    let _one = CHANGING.lock().await;
    end_keys(&store, principal, client, None).await?;
    match client {
        Client::Claude => {
            // Without the program there is no entry to remove, and removing
            // one that is not there is a failure that means the same.
            if let Ok(program) = launch::program(client) {
                run_program(&program, &REMOVE, &home()?).await?;
            }
        }
        Client::Codex => {
            tokio::task::spawn_blocking(|| change_codex(remove_codex))
                .await
                .map_err(|_| unfinished())?
                .map_err(|why| rejected(Rejection::Conflict(why.into())))?;
        }
    }
    Ok(Json(json!({"connected": false})).into_response())
}

/// `POST /mcp-setup/open`: the client in a terminal window.
pub(in crate::pages) async fn open(
    Extension(principal): Extension<Principal>,
    peer: Option<Extension<ConnectInfo<Peer>>>,
    headers: HeaderMap,
    ApiJson(Which { client }): ApiJson<Which>,
) -> ApiResult<Response> {
    local_owner(&principal, peer.as_ref(), &headers)?;
    launch::open(client).map_err(|why| rejected(Rejection::Conflict(why)))?;
    Ok(Json(json!({"opened": true})).into_response())
}

// ---- Claude Code ----

const REMOVE: [&str; 5] = ["mcp", "remove", "--scope", "user", "aurora"];

fn home() -> Result<PathBuf, ApiError> {
    launch::home().map_err(|why| rejected(Rejection::Conflict(why)))
}

struct Ran {
    ok: bool,
    text: String,
}

async fn run_program(program: &Path, args: &[&str], directory: &Path) -> Result<Ran, Failed> {
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(directory)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    crate::runner::prepare_command(&mut command);
    let output = tokio::time::timeout(PROGRAM_TIME, command.output())
        .await
        .map_err(|_| Failed::from("Claude Code did not answer in time."))?
        .map_err(|_| Failed::from("Claude Code could not be started."))?;
    let mut text = String::from_utf8_lossy(&output.stderr).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stdout));
    Ok(Ran {
        ok: output.status.success(),
        text,
    })
}

impl From<Failed> for ApiError {
    fn from(failed: Failed) -> Self {
        rejected(Rejection::Conflict(failed.why))
    }
}

/// Adds Aurora for all projects and says how many older entries of single
/// folders were removed; Claude Code would use those first.
async fn add_to_claude(program: &Path, endpoint: &str, key: &str) -> Result<usize, Failed> {
    let home = launch::home().map_err(|why| Failed {
        why,
        missing: false,
    })?;
    run_program(program, &REMOVE, &home).await?;
    let authorization = format!("Authorization: Bearer {key}");
    let added = run_program(
        program,
        &[
            "mcp",
            "add",
            "--scope",
            "user",
            "--transport",
            "http",
            "aurora",
            endpoint,
            "--header",
            &authorization,
        ],
        &home,
    )
    .await?;
    if !added.ok {
        let said = added.text.replace(key, "\u{2026}");
        let line = said.lines().find(|line| !line.trim().is_empty());
        return Err(Failed {
            why: format!("Claude Code refused: {}", line.unwrap_or("no reason given")),
            missing: false,
        });
    }
    let own = endpoint.to_string();
    let folders = tokio::task::spawn_blocking(move || {
        let raw = config_path(Client::Claude).and_then(|path| read_config(&path));
        raw.ok()
            .flatten()
            .map(|raw| folders_with_aurora(&raw, &own))
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default();
    let mut replaced = 0;
    for folder in folders.iter().filter(|folder| folder.is_dir()) {
        let args = ["mcp", "remove", "--scope", "local", "aurora"];
        replaced += usize::from(run_program(program, &args, folder).await?.ok);
    }
    Ok(replaced)
}

/// The same server, whichever name of this machine an address uses.
fn same_server(one: &str, other: &str) -> bool {
    let parts = |url: &str| {
        let uri = url.parse::<Uri>().ok()?;
        let host = uri.host()?.trim_matches(['[', ']']).to_ascii_lowercase();
        let local = host == "localhost" || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
        let host = if local { "localhost".to_string() } else { host };
        let path = uri.path().trim_end_matches('/').to_string();
        Some((host, uri.port_u16(), path))
    };
    parts(one).is_some_and(|one| Some(one) == parts(other))
}

/// The folders for which Claude Code's settings hold their own `aurora`
/// entry that leads to `endpoint`.
fn folders_with_aurora(raw: &str, endpoint: &str) -> Vec<PathBuf> {
    let Ok(settings) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    settings
        .get("projects")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter(|(_, project)| {
            project
                .pointer("/mcpServers/aurora/url")
                .and_then(Value::as_str)
                .is_some_and(|url| same_server(url, endpoint))
        })
        .map(|(folder, _)| PathBuf::from(folder))
        .filter(|folder| folder.is_absolute())
        .collect()
}

// ---- settings files ----

fn config_path(client: Client) -> Result<PathBuf, &'static str> {
    let configured = std::env::var_os(match client {
        Client::Codex => "CODEX_HOME",
        Client::Claude => "CLAUDE_CONFIG_DIR",
    })
    .filter(|path| !path.is_empty());
    let directory = if let Some(directory) = configured {
        PathBuf::from(directory)
    } else {
        let home = std::env::home_dir().ok_or("the account running Aurora has no home folder")?;
        match client {
            Client::Codex => home.join(".codex"),
            Client::Claude => home,
        }
    };
    if !directory.is_absolute() {
        return Err("the client settings directory must be an absolute path");
    }
    Ok(directory.join(match client {
        Client::Codex => "config.toml",
        Client::Claude => ".claude.json",
    }))
}

fn read_config(path: &Path) -> Result<Option<String>, &'static str> {
    match fs::symlink_metadata(path) {
        Ok(info) if info.is_file() => fs::read_to_string(path)
            .map(Some)
            .map_err(|_| "could not read the client settings file"),
        Ok(_) => Err("the client settings path must be a regular file"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err("could not read the client settings file"),
    }
}

fn change_codex(
    change: impl FnOnce(&str) -> Result<String, &'static str>,
) -> Result<(), &'static str> {
    change_file(&config_path(Client::Codex)?, change)
}

fn change_file(
    path: &Path,
    change: impl FnOnce(&str) -> Result<String, &'static str>,
) -> Result<(), &'static str> {
    let before = read_config(path)?;
    let updated = change(before.as_deref().unwrap_or(""))?;
    if before.as_deref().unwrap_or("") == updated {
        return Ok(());
    }
    let parent = path
        .parent()
        .ok_or("could not locate the client settings folder")?;
    fs::create_dir_all(parent).map_err(|_| "could not create the client settings folder")?;
    if read_config(path)? != before {
        return Err("the client settings changed during setup; try again");
    }
    fsio::write_private_atomic(path, updated.as_bytes())
        .map_err(|_| "could not save the client settings file")
}

fn parse_codex(raw: &str) -> Result<DocumentMut, &'static str> {
    raw.parse::<DocumentMut>()
        .map_err(|_| "Codex config.toml is not valid TOML")
}

fn update_codex(raw: &str, endpoint: &str, auth: &str) -> Result<String, &'static str> {
    let mut document = parse_codex(raw)?;
    let mut headers = InlineTable::new();
    headers.insert("Authorization", auth.into());
    let mut server = Table::new();
    server.insert("url", value(endpoint));
    server.insert("http_headers", value(headers));
    let servers = document
        .entry("mcp_servers")
        .or_insert_with(|| Item::Table(Table::new()));
    servers
        .as_table_like_mut()
        .ok_or("Codex mcp_servers must be a table")?
        .insert("aurora", Item::Table(server));
    Ok(document.to_string())
}

fn remove_codex(raw: &str) -> Result<String, &'static str> {
    let mut document = parse_codex(raw)?;
    if let Some(servers) = document
        .get_mut("mcp_servers")
        .and_then(Item::as_table_like_mut)
    {
        servers.remove("aurora");
    }
    Ok(document.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "http://127.0.0.1:8787/mcp";
    const HEADER: &str = "Bearer test-key";

    #[test]
    fn setup_requires_a_direct_loopback_peer_and_host() {
        let local = Extension(ConnectInfo(Peer("127.0.0.1:1234".parse().unwrap())));
        let remote = Extension(ConnectInfo(Peer("192.0.2.1:1234".parse().unwrap())));
        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, "localhost:8787".parse().unwrap());
        assert!(is_local(Some(&local), &headers));
        assert!(!is_local(Some(&remote), &headers));
        headers.insert("x-forwarded-for", "192.0.2.1".parse().unwrap());
        assert!(!is_local(Some(&local), &headers));
        headers.remove("x-forwarded-for");
        headers.insert(header::HOST, "aurora.example.test:8787".parse().unwrap());
        assert!(!is_local(Some(&local), &headers));
    }

    #[test]
    fn codex_refreshes_aurora_and_keeps_other_settings() {
        let source = "# keep this\nmodel = 'everyday'\n[mcp_servers.aurora]\nurl = 'old'\nbearer_token_env_var = 'OLD'\n[mcp_servers.other]\nurl = 'other'\n";
        let result = update_codex(source, URL, HEADER).unwrap();
        let parsed = result.parse::<DocumentMut>().unwrap();
        assert!(result.contains("# keep this"));
        assert_eq!(parsed["model"].as_str(), Some("everyday"));
        assert_eq!(
            parsed["mcp_servers"]["other"]["url"].as_str(),
            Some("other")
        );
        let aurora = &parsed["mcp_servers"]["aurora"];
        assert_eq!(aurora["url"].as_str(), Some(URL));
        assert_eq!(
            aurora["http_headers"]["Authorization"].as_str(),
            Some(HEADER)
        );
        assert!(aurora.get("bearer_token_env_var").is_none());

        let without = remove_codex(&result).unwrap();
        assert!(!without.contains("aurora"));
        assert!(without.contains("# keep this") && without.contains("[mcp_servers.other]"));
    }

    #[test]
    fn a_broken_settings_file_is_left_as_it_is() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("config.toml");
        fs::write(&file, "[broken").unwrap();
        assert!(change_file(&file, |raw| update_codex(raw, URL, HEADER)).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "[broken");
    }

    #[test]
    fn only_folders_that_lead_to_this_server_are_found() {
        let root = std::env::temp_dir();
        let folder = |name: &str| root.join(name).to_string_lossy().into_owned();
        let entry = |url: &str| json!({"mcpServers": {"aurora": {"type": "http", "url": url}}});
        let settings = json!({
            "mcpServers": {"aurora": {"url": URL}},
            "projects": {
                folder("same"): entry("http://localhost:8787/mcp"),
                folder("port"): entry("http://localhost:9999/mcp"),
                folder("host"): entry("https://aurora.example/mcp"),
                folder("none"): {"mcpServers": {"other": {"url": URL}}},
                "relative": entry(URL),
            }
        });
        assert_eq!(
            folders_with_aurora(&settings.to_string(), URL),
            [root.join("same")]
        );
        assert!(folders_with_aurora("{ broken", URL).is_empty());
    }
}
