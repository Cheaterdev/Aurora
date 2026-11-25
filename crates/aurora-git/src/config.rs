//! Settings: a JSON file plus environment variables. The Aurora key and the
//! webhook secret may come from the environment (preferred) or the file; they
//! are never taken from the command line and never printed.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::Deserialize;

/// A value that must not reach a log: its `Debug` output hides it.
#[derive(Clone)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: String) -> Secret {
        Secret(value)
    }

    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<hidden>)")
    }
}

/// What to do with a card when a pull request opens or merges. A value is a
/// column name or a state type (`backlog`, `unstarted`, `started`,
/// `completed`, `canceled`).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Moves {
    pub pr_opened: Option<String>,
    pub pr_merged: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    aurora_url: Option<String>,
    aurora_key: Option<String>,
    listen: Option<String>,
    webhook_secret: Option<String>,
    state_file: Option<PathBuf>,
    #[serde(default)]
    projects: Vec<String>,
    default_branch: Option<String>,
    #[serde(default)]
    moves: BTreeMap<String, Moves>,
}

#[derive(Debug)]
pub struct Config {
    /// `host:port` of Aurora (plain HTTP).
    pub aurora_addr: String,
    pub aurora_key: Secret,
    pub listen: String,
    pub webhook_secret: Secret,
    pub state_file: PathBuf,
    /// Upper-case project keys the extension works on; empty means every
    /// project its key can read.
    pub projects: Vec<String>,
    /// Merges into this branch move cards; empty means the repository's own
    /// default branch, as GitHub reports it.
    pub default_branch: Option<String>,
    /// Per project key (upper case) or `*` for all.
    pub moves: BTreeMap<String, Moves>,
}

impl Config {
    /// Reads `path` (if any) and then lets the environment override it.
    /// `env` is injected so tests need not touch the process environment.
    pub fn load(
        path: Option<&Path>,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Config, String> {
        let file: FileConfig = match path {
            Some(path) => {
                let text = std::fs::read_to_string(path)
                    .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
                serde_json::from_str(&text)
                    .map_err(|e| format!("{} is not valid: {e}", path.display()))?
            }
            None => FileConfig::default(),
        };
        let pick = |name: &str, from_file: Option<String>| {
            env(name).filter(|v| !v.is_empty()).or(from_file)
        };
        let url = pick("AURORA_URL", file.aurora_url)
            .ok_or("set the Aurora address: AURORA_URL or \"aurora_url\" in the config file")?;
        let key = pick("AURORA_EXTENSION_KEY", file.aurora_key).ok_or(
            "set the extension key: AURORA_EXTENSION_KEY or \"aurora_key\" in the config file",
        )?;
        let secret = pick("AURORA_GIT_WEBHOOK_SECRET", file.webhook_secret).ok_or(
            "set the GitHub webhook secret: AURORA_GIT_WEBHOOK_SECRET or \"webhook_secret\" in the config file",
        )?;
        let listen =
            pick("AURORA_GIT_LISTEN", file.listen).unwrap_or_else(|| "127.0.0.1:8788".into());
        let state_file = env("AURORA_GIT_STATE")
            .map(PathBuf::from)
            .or(file.state_file)
            .unwrap_or_else(|| PathBuf::from("aurora-git-state.json"));
        Ok(Config {
            aurora_addr: parse_url(&url)?,
            aurora_key: Secret::new(key),
            listen,
            webhook_secret: Secret::new(secret),
            state_file,
            projects: file
                .projects
                .iter()
                .map(|p| p.to_ascii_uppercase())
                .collect(),
            default_branch: file.default_branch.filter(|b| !b.is_empty()),
            moves: file
                .moves
                .into_iter()
                .map(|(k, v)| (k.to_ascii_uppercase(), v))
                .collect(),
        })
    }

    /// Whether any project is set to move cards.
    pub fn moves_configured(&self) -> bool {
        self.moves
            .values()
            .any(|m| m.pr_opened.is_some() || m.pr_merged.is_some())
    }

    pub fn moves_for(&self, project: &str) -> Option<&Moves> {
        self.moves.get(project).or_else(|| self.moves.get("*"))
    }

    pub fn allows(&self, project: &str) -> bool {
        self.projects.is_empty() || self.projects.iter().any(|p| p == project)
    }
}

/// `http://host:port` (or bare `host:port`) to `host:port`.
fn parse_url(url: &str) -> Result<String, String> {
    if url.starts_with("https://") {
        return Err(
            "https is not supported by this extension: point it at Aurora's plain \
                    HTTP address on the same machine or a private network (see the docs)"
                .into(),
        );
    }
    let rest = url
        .strip_prefix("http://")
        .unwrap_or(url)
        .trim_end_matches('/');
    if rest.is_empty() || rest.contains('/') || rest.contains('@') {
        return Err(format!(
            "the Aurora address must be host:port, got \"{url}\""
        ));
    }
    Ok(if rest.contains(':') {
        rest.to_string()
    } else {
        format!("{rest}:80")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(pairs: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |name| {
            pairs
                .iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| (*v).to_string())
        }
    }

    #[test]
    fn environment_alone_is_enough_and_secrets_stay_hidden() {
        let config = Config::load(
            None,
            &env(&[
                ("AURORA_URL", "http://127.0.0.1:8787/"),
                ("AURORA_EXTENSION_KEY", "aur_secretvalue"),
                ("AURORA_GIT_WEBHOOK_SECRET", "hooksecret"),
            ]),
        )
        .expect("config");
        assert_eq!(config.aurora_addr, "127.0.0.1:8787");
        assert_eq!(config.listen, "127.0.0.1:8788");
        let shown = format!("{config:?}");
        assert!(!shown.contains("aur_secretvalue") && !shown.contains("hooksecret"));
    }

    #[test]
    fn missing_values_and_https_are_refused_with_a_reason() {
        let none = |_: &str| None;
        assert!(Config::load(None, &none).is_err());
        let https = env(&[
            ("AURORA_URL", "https://x"),
            ("AURORA_EXTENSION_KEY", "k"),
            ("AURORA_GIT_WEBHOOK_SECRET", "s"),
        ]);
        let err = Config::load(None, &https).expect_err("https");
        assert!(err.contains("https"), "{err}");
    }

    #[test]
    fn the_file_sets_moves_and_projects_in_upper_case() {
        let dir = tempfile::tempdir().expect("a folder");
        let path = dir.path().join("c.json");
        std::fs::write(
            &path,
            r#"{"aurora_url":"127.0.0.1:1","projects":["trk"],
                "moves":{"trk":{"pr_merged":"completed"}},"bogus":1}"#,
        )
        .expect("write");
        assert!(
            Config::load(Some(&path), &env(&[])).is_err(),
            "unknown fields are refused"
        );
        std::fs::write(
            &path,
            r#"{"aurora_url":"127.0.0.1:1","aurora_key":"k","webhook_secret":"s",
                "projects":["trk"],"moves":{"trk":{"pr_merged":"completed"}}}"#,
        )
        .expect("write");
        let config = Config::load(Some(&path), &env(&[])).expect("config");
        assert!(config.allows("TRK") && !config.allows("OPS"));
        assert!(config.moves_configured());
        assert_eq!(
            config
                .moves_for("TRK")
                .and_then(|m| m.pr_merged.clone())
                .as_deref(),
            Some("completed")
        );
    }
}
