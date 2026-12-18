//! Linux and macOS: the worker folder under the user's configuration folder
//! and a key file only its owner can read.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

/// `$XDG_CONFIG_HOME/aurora/worker`, else `~/.config/aurora/worker`.
pub fn config_dir() -> Result<PathBuf, String> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(dir) if !dir.is_empty() => PathBuf::from(dir),
        _ => match std::env::var_os("HOME") {
            Some(home) if !home.is_empty() => PathBuf::from(home).join(".config"),
            _ => return Err("HOME is not set; give the worker file with --config".into()),
        },
    };
    Ok(base.join("aurora").join("worker"))
}

/// Where tools are usually installed besides `PATH`: `~/.local/bin`, npm's
/// `~/.npm-global/bin`, `/usr/local/bin` and Homebrew's `/opt/homebrew/bin`.
/// `var` reads an environment variable.
pub fn install_dirs(var: &dyn Fn(&str) -> Option<std::ffi::OsString>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = var("HOME").filter(|h| !h.is_empty()).map(PathBuf::from) {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join(".npm-global").join("bin"));
    }
    dirs.push(PathBuf::from("/usr/local/bin"));
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs
}

pub fn machine_name() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "worker".into())
}

/// Read and write for the owner only (`0600`).
pub fn restrict_to_owner(path: &Path) -> io::Result<()> {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}
