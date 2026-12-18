//! `aurora-worker pair <address> <code>`: sends the one-time code with this
//! machine's name and the program's version, and saves the address and the
//! key the server answers with.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::address::ServerAddress;
use crate::client::{self, NoAnswer};
use crate::config::{self, Saved};
use crate::platform;

pub const PAIR_PATH: &str = "/api/v1/worker/pair";
/// Tries when the server cannot be reached; every try carries the same
/// request id, so a pairing the server applied is not applied twice.
const TRIES: u32 = 3;
const PAUSE: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Default)]
pub struct PairOptions {
    /// Permit a plain `http://` address that is not this machine.
    pub allow_http: bool,
    /// The worker's name on the server; the machine name when `None`.
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paired {
    pub worker_id: i64,
    pub worker_name: String,
    pub server: String,
    pub file: PathBuf,
}

fn request_id() -> Result<String, String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|err| format!("no random numbers: {err}"))?;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("pair-{hex}"))
}

fn error_of(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v["error"].as_str().map(str::to_string))
        .unwrap_or_else(|| body.chars().take(200).collect())
}

/// Pairs with the server at `address` and saves the result to `file`.
pub async fn pair(
    address: &str,
    code: &str,
    options: &PairOptions,
    file: &Path,
) -> Result<Paired, String> {
    let server = ServerAddress::parse(address, options.allow_http)?;
    let name = match &options.name {
        Some(name) => name.clone(),
        None => platform::machine_name(),
    };
    let body = json!({
        "code": code.trim(),
        "name": name,
        "version": env!("CARGO_PKG_VERSION"),
    });
    let id = request_id()?;
    let mut tries = 0;
    let (status, answer) = loop {
        tries += 1;
        match client::post_json(&server, PAIR_PATH, &body, Some(&id)).await {
            Ok(answered) => break answered,
            Err(NoAnswer(why)) if tries >= TRIES => return Err(why),
            Err(NoAnswer(_)) => tokio::time::sleep(PAUSE).await,
        }
    };
    if status != 201 {
        return Err(format!(
            "the server refused the pairing (HTTP {status}): {}",
            error_of(&answer)
        ));
    }
    let answer: Value = serde_json::from_str(&answer)
        .map_err(|_| "the server's answer is not JSON; is this an Aurora server?".to_string())?;
    let Some(key) = answer["key"].as_str() else {
        // A repeat the server had already applied: the key was in the answer
        // that did not arrive, and it is not kept.
        return Err(
            "the server paired this worker but its answer with the key was lost; \
             revoke the worker on the Workers page and pair again with a new code"
                .into(),
        );
    };
    let worker_id = answer["worker"]["id"].as_i64().unwrap_or_default();
    let worker_name = answer["worker"]["name"]
        .as_str()
        .unwrap_or(&name)
        .to_string();
    let saved = Saved {
        server: server.to_string(),
        key: key.to_string(),
        allow_http: !server.https && !server.is_loopback(),
        name: Some(worker_name.clone()),
    };
    config::save(file, &saved).map_err(|err| {
        format!(
            "paired as worker {worker_name:?}, but {err}. Revoke the worker on the \
             Workers page and pair again"
        )
    })?;
    Ok(Paired {
        worker_id,
        worker_name,
        server: saved.server,
        file: file.to_path_buf(),
    })
}
