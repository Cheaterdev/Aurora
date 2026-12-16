use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use aurora_store::{Rejection, Store, StoreError, auth, fsio, now_millis};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, header, uri::Authority};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::{Value, json};
use toml_edit::{DocumentMut, InlineTable, Item, Table, value};

use super::super::no_store;
use crate::routes::{ApiError, ApiJson, ApiResult};
use crate::shield::Peer;

mod launch;

static INSTALL: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Client {
    Codex,
    Claude,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::pages) struct Setup {
    client: Client,
    key: String,
    #[serde(default)]
    open: bool,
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

pub(in crate::pages) async fn install(
    State(store): State<Store>,
    Extension(principal): Extension<auth::Principal>,
    peer: Option<Extension<ConnectInfo<Peer>>>,
    headers: HeaderMap,
    ApiJson(setup): ApiJson<Setup>,
) -> ApiResult<Response> {
    if !principal.is_owner() || !is_local(peer.as_ref(), &headers) {
        return Err(rejected(Rejection::Forbidden(
            "local setup is available to the owner over a direct loopback connection".into(),
        )));
    }
    let origin = headers
        .get(header::ORIGIN)
        .and_then(|origin| origin.to_str().ok())
        .filter(|origin| origin.starts_with("http://") || origin.starts_with("https://"))
        .ok_or_else(|| {
            rejected(Rejection::Forbidden(
                "local setup requires a browser origin".into(),
            ))
        })?;
    let endpoint = format!("{origin}/mcp");
    let key = setup.key;
    let key = store
        .read(move |conn| {
            let own = auth::authenticate_key(conn, now_millis(), &key)?
                .is_some_and(|found| found.principal.user_id == principal.user_id);
            if own {
                Ok(key)
            } else {
                Err(Rejection::Forbidden("use an active key for your account".into()).into())
            }
        })
        .await?;
    let path = config_path(setup.client)
        .map_err(|message| rejected(Rejection::Invalid(message.into())))?;
    tokio::task::spawn_blocking(move || {
        let _lock = INSTALL.lock().map_err(|_| "the local installer is busy")?;
        update_config(&path, setup.client, &endpoint, &key)
    })
    .await
    .map_err(|_| rejected(Rejection::Conflict("local setup could not finish".into())))?
    .map_err(|message| rejected(Rejection::Conflict(message.into())))?;
    let (opened, launch_error) = if setup.open {
        match launch::open(setup.client) {
            Ok(()) => (true, None),
            Err(message) => (false, Some(message)),
        }
    } else {
        (false, None)
    };
    Ok(no_store(
        Json(json!({"installed": true, "opened": opened, "launch_error": launch_error}))
            .into_response(),
    ))
}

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

fn update_config(
    path: &Path,
    client: Client,
    endpoint: &str,
    key: &str,
) -> Result<(), &'static str> {
    let before = read_config(path)?;
    let authorization = format!("Bearer {key}");
    let updated = match client {
        Client::Codex => update_codex(before.as_deref().unwrap_or(""), endpoint, &authorization)?,
        Client::Claude => {
            update_claude(before.as_deref().unwrap_or("{}"), endpoint, &authorization)?
        }
    };
    if before.as_deref() == Some(updated.as_str()) {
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

fn update_codex(raw: &str, endpoint: &str, auth: &str) -> Result<String, &'static str> {
    let mut document = raw
        .parse::<DocumentMut>()
        .map_err(|_| "Codex config.toml is not valid TOML")?;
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

fn update_claude(raw: &str, endpoint: &str, auth: &str) -> Result<String, &'static str> {
    let mut document: Value =
        serde_json::from_str(raw).map_err(|_| "Claude Code settings are not valid JSON")?;
    let root = document
        .as_object_mut()
        .ok_or("Claude Code settings must be a JSON object")?;
    root.entry("mcpServers")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or("Claude Code mcpServers must be a JSON object")?
        .insert(
            "aurora".into(),
            json!({"type": "http", "url": endpoint, "headers": {"Authorization": auth}}),
        );
    serde_json::to_string_pretty(&document)
        .map(|text| format!("{text}\n"))
        .map_err(|_| "could not encode the Claude Code settings")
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
    }

    #[test]
    fn claude_updates_aurora_without_touching_other_entries_or_invalid_files() {
        let original =
            json!({"theme":"dark", "mcpServers":{"other":{"type":"http","url":"other"}}});
        let merged: Value =
            serde_json::from_str(&update_claude(&original.to_string(), URL, HEADER).unwrap())
                .unwrap();
        assert_eq!(merged["theme"], original["theme"]);
        assert_eq!(
            merged["mcpServers"]["other"],
            original["mcpServers"]["other"]
        );
        assert_eq!(
            merged["mcpServers"]["aurora"]["headers"]["Authorization"],
            HEADER
        );

        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join(".claude.json");
        fs::write(&file, "{ broken").unwrap();
        assert!(update_config(&file, Client::Claude, URL, "test-key").is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "{ broken");
    }
}
