//! Where the worker finds its server and key.
//!
//! `aurora-worker pair` writes them to `worker.toml` (on Windows in
//! `%LOCALAPPDATA%\Aurora\worker`): to a temporary name first, readable only
//! by the current user (and SYSTEM) before the key is written, flushed and
//! renamed into place. The commands that talk to the server take, in this
//! order, `--server` / `--key`, then `AURORA_WORKER_SERVER` /
//! `AURORA_WORKER_KEY`, then the file.

use std::fmt;
use std::path::{Path, PathBuf};

use toml_edit::{DocumentMut, value};

use crate::address::ServerAddress;
use crate::platform;

pub const ENV_SERVER: &str = "AURORA_WORKER_SERVER";
pub const ENV_KEY: &str = "AURORA_WORKER_KEY";
pub const FILE_NAME: &str = "worker.toml";

/// What the file holds.
#[derive(Clone, PartialEq, Eq)]
pub struct Saved {
    pub server: String,
    pub key: String,
    /// The owner paired over plain http with `--allow-http`; it applies to
    /// this server only.
    pub allow_http: bool,
    /// The worker's name on the server when it was paired, for `status`;
    /// `None` in files written before it was kept.
    pub name: Option<String>,
}

impl fmt::Debug for Saved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Saved")
            .field("server", &self.server)
            .field("key", &"[redacted]")
            .field("allow_http", &self.allow_http)
            .field("name", &self.name)
            .finish()
    }
}

/// The address and key a command uses.
#[derive(Clone, PartialEq, Eq)]
pub struct Config {
    pub server: ServerAddress,
    pub key: String,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("server", &self.server)
            .field("key", &"[redacted]")
            .finish()
    }
}

/// What the command line gave.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Overrides {
    pub server: Option<String>,
    pub key: Option<String>,
    pub allow_http: bool,
}

impl fmt::Debug for Overrides {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Overrides")
            .field("server", &self.server)
            .field("key", &self.key.as_ref().map(|_| "[redacted]"))
            .field("allow_http", &self.allow_http)
            .finish()
    }
}

/// `worker.toml` in this user's worker folder.
pub fn default_path() -> Result<PathBuf, String> {
    Ok(platform::config_dir()?.join(FILE_NAME))
}

fn check_key(key: &str) -> Result<(), String> {
    if key.is_empty() || key.chars().any(|c| c.is_whitespace() || c.is_control()) {
        Err("the worker key is empty or has spaces in it".into())
    } else {
        Ok(())
    }
}

/// Writes `saved` to `path`, all or nothing, readable only by this user.
pub fn save(path: &Path, saved: &Saved) -> Result<(), String> {
    check_key(&saved.key)?;
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir)
            .map_err(|err| format!("could not create {}: {err}", dir.display()))?;
    }
    let mut doc = DocumentMut::new();
    doc["server"] = value(saved.server.as_str());
    doc["key"] = value(saved.key.as_str());
    if saved.allow_http {
        doc["allow_http"] = value(true);
    }
    if let Some(name) = &saved.name {
        doc["name"] = value(name.as_str());
    }
    let text = format!(
        "# Written by `aurora-worker pair`. The key is a secret: this file is\n\
         # readable only by the account that paired. Revoke the worker on the\n\
         # server's Workers page if it was copied.\n{doc}"
    );
    aurora_exec::fsio::write_atomic_with(path, text.as_bytes(), platform::restrict_to_owner)
        .map_err(|err| format!("could not write {}: {err}", path.display()))
}

/// Reads the file; `None` when there is none.
pub fn load_file(path: &Path) -> Result<Option<Saved>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(format!("could not read {}: {err}", path.display())),
    };
    let bad = |why: &str| format!("{} is not a worker file: {why}", path.display());
    let doc: DocumentMut = text.parse().map_err(|_| bad("not valid TOML"))?;
    let text_of = |name: &str| {
        doc.get(name)
            .and_then(|item| item.as_str())
            .map(str::to_string)
            .ok_or_else(|| bad(&format!("no {name}")))
    };
    let allow_http = match doc.get("allow_http") {
        None => false,
        Some(item) => item
            .as_bool()
            .ok_or_else(|| bad("allow_http is not true or false"))?,
    };
    Ok(Some(Saved {
        server: text_of("server")?,
        key: text_of("key")?,
        allow_http,
        name: doc
            .get("name")
            .and_then(|item| item.as_str())
            .map(str::to_string),
    }))
}

/// The address and key to use: each from the command line, else the
/// environment (`env`, normally `std::env::var`), else the file at `path`.
pub fn resolve(
    overrides: &Overrides,
    env: &dyn Fn(&str) -> Option<String>,
    path: &Path,
) -> Result<Config, String> {
    let given = |flag: &Option<String>, name: &str| {
        flag.clone()
            .or_else(|| env(name))
            .filter(|v| !v.trim().is_empty())
    };
    let server = given(&overrides.server, ENV_SERVER);
    let key = given(&overrides.key, ENV_KEY);
    let file = if server.is_some() && key.is_some() {
        None
    } else {
        load_file(path)?
    };
    let (server, allow_http) = match (server, &file) {
        (Some(server), _) => (server, overrides.allow_http),
        (None, Some(saved)) => (
            saved.server.clone(),
            overrides.allow_http || saved.allow_http,
        ),
        (None, None) => {
            return Err(format!(
                "no server address: pair first (`aurora-worker pair <address> <code>`), \
                 or give --server or {ENV_SERVER}"
            ));
        }
    };
    let key = match (key, file) {
        (Some(key), _) => key,
        (None, Some(saved)) => saved.key,
        (None, None) => {
            return Err(format!(
                "no worker key: pair first (`aurora-worker pair <address> <code>`), \
                 or give --key or {ENV_KEY}"
            ));
        }
    };
    check_key(&key)?;
    Ok(Config {
        server: ServerAddress::parse(&server, allow_http)?,
        key,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: BTreeMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect();
        move |name| map.get(name).cloned()
    }

    fn saved(server: &str, allow_http: bool) -> Saved {
        Saved {
            server: server.into(),
            key: "aur_filekey".into(),
            allow_http,
            name: None,
        }
    }

    #[test]
    fn the_file_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join(FILE_NAME);
        assert_eq!(load_file(&path).unwrap(), None);
        let first = saved("https://nas.example:8787", false);
        save(&path, &first).unwrap();
        assert_eq!(load_file(&path).unwrap(), Some(first));
        let second = Saved {
            server: "http://10.0.0.2:8787".into(),
            key: "aur_\"quoted\\key".into(),
            allow_http: true,
            name: Some("Build PC".into()),
        };
        save(&path, &second).unwrap();
        assert_eq!(load_file(&path).unwrap(), Some(second));
        // Only the file itself is left: the temporary name was renamed.
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from(FILE_NAME)]);
    }

    #[test]
    fn a_broken_file_is_an_error_not_an_empty_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        std::fs::write(&path, "server = \"https://x\"\n").unwrap();
        assert!(load_file(&path).unwrap_err().contains("no key"));
        std::fs::write(&path, "not toml [").unwrap();
        assert!(load_file(&path).is_err());
    }

    #[test]
    fn flags_beat_the_environment_which_beats_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let none = env_of(&[]);

        let err = resolve(&Overrides::default(), &none, &path).unwrap_err();
        assert!(err.contains("no server address"), "{err}");

        save(&path, &saved("https://file.example", false)).unwrap();
        let c = resolve(&Overrides::default(), &none, &path).unwrap();
        assert_eq!(
            (c.server.host.as_str(), c.key.as_str()),
            ("file.example", "aur_filekey")
        );

        let env = env_of(&[(ENV_SERVER, "https://env.example"), (ENV_KEY, "aur_envkey")]);
        let c = resolve(&Overrides::default(), &env, &path).unwrap();
        assert_eq!(
            (c.server.host.as_str(), c.key.as_str()),
            ("env.example", "aur_envkey")
        );

        let flags = Overrides {
            server: Some("https://flag.example".into()),
            key: Some("aur_flagkey".into()),
            allow_http: false,
        };
        let c = resolve(&flags, &env, &path).unwrap();
        assert_eq!(
            (c.server.host.as_str(), c.key.as_str()),
            ("flag.example", "aur_flagkey")
        );

        // Each value on its own: the server from the environment, the key from the file.
        let env = env_of(&[(ENV_SERVER, "https://env.example")]);
        let c = resolve(&Overrides::default(), &env, &path).unwrap();
        assert_eq!(
            (c.server.host.as_str(), c.key.as_str()),
            ("env.example", "aur_filekey")
        );

        // Both given: a broken file does not matter.
        std::fs::write(&path, "not toml [").unwrap();
        assert!(resolve(&flags, &none, &path).is_ok());
    }

    #[test]
    fn plain_http_needs_permission_for_the_server_it_was_given_for() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let none = env_of(&[]);
        save(&path, &saved("http://10.0.0.2:8787", true)).unwrap();
        assert!(resolve(&Overrides::default(), &none, &path).is_ok());

        // The file's permission does not carry over to another address.
        let env = env_of(&[(ENV_SERVER, "http://10.0.0.3:8787")]);
        let err = resolve(&Overrides::default(), &env, &path).unwrap_err();
        assert!(err.contains("--allow-http"), "{err}");
        let allowed = Overrides {
            allow_http: true,
            ..Overrides::default()
        };
        assert!(resolve(&allowed, &env, &path).is_ok());

        save(&path, &saved("http://10.0.0.2:8787", false)).unwrap();
        assert!(resolve(&Overrides::default(), &none, &path).is_err());
    }
}
