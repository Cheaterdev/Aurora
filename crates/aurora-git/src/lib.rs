//! `aurora-git`: an Aurora extension that attaches GitHub commits and pull
//! requests to the cards they mention. It talks to Aurora only over HTTP with
//! an extension key; see `docs/git-extension.md`.

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex;

pub mod aurora;
pub mod config;
pub mod matching;
pub mod server;
pub mod signature;
pub mod store;
pub mod work;

use aurora::{Aurora, Fail};
use config::Config;

/// The permissions the configured behaviour needs, for the start-up check.
pub fn required_permissions(config: &Config) -> Vec<&'static str> {
    let mut needed = vec!["issues.read", "comments.read", "comments.write"];
    if config.moves_configured() {
        needed.push("issues.write");
    }
    needed
}

/// Asks Aurora who this key is and returns the permissions it is missing
/// (empty when all is well).
pub async fn missing_permissions(aurora: &Aurora, config: &Config) -> Result<Vec<String>, Fail> {
    let me: Value = aurora.ok("GET", "/extensions/self", None, None).await?;
    let granted: Vec<&str> = me["extension"]["permissions"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    Ok(required_permissions(config)
        .into_iter()
        .filter(|p| !granted.contains(p))
        .map(str::to_string)
        .collect())
}

/// Builds the application state from a configuration.
pub fn build(config: Config, failpoint: Option<String>) -> Result<Arc<server::App>, String> {
    let seen = store::Seen::open(&config.state_file)?;
    let aurora = Aurora::new(&config.aurora_addr, config.aurora_key.clone());
    Ok(Arc::new(server::App {
        ctx: work::Ctx::new(config, aurora),
        seen: Mutex::new(seen),
        failpoint,
    }))
}
