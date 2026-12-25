use std::path::PathBuf;

use super::Client;

#[cfg(target_os = "linux")]
#[path = "launch/linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "launch/macos.rs"]
mod platform;
#[cfg(windows)]
#[path = "launch/windows.rs"]
mod platform;
#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
mod platform {
    pub(super) fn open(_: &std::path::Path, _: &std::path::Path) -> std::io::Result<()> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

pub(super) fn open(client: Client) -> Result<(), String> {
    let path = program(client)?;
    platform::open(&path, &home()?).map_err(|_| "Could not open a terminal window.".to_string())
}

pub(super) fn home() -> Result<PathBuf, String> {
    std::env::home_dir()
        .filter(|dir| dir.is_dir())
        .ok_or_else(|| "The account running Aurora has no accessible home folder.".to_string())
}

pub(super) fn program(client: Client) -> Result<PathBuf, String> {
    let (command, name) = match client {
        Client::Codex => ("codex", "Codex"),
        Client::Claude => ("claude", "Claude Code"),
    };
    executable(command).ok_or_else(|| format!("{name} was not found on this computer."))
}

/// A program on PATH, or where the installers put it: a server started as a
/// service or before the installation has an older PATH.
fn executable(command: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let own = home().ok().map(|home| home.join(".local").join("bin"));
    let npm = std::env::var_os("APPDATA").map(|data| PathBuf::from(data).join("npm"));
    let trusted = std::env::join_paths(
        std::env::split_paths(&path)
            .chain(own)
            .chain(npm)
            .filter(|dir| dir.is_absolute()),
    )
    .ok()?;
    crate::runner::resolve_command(command, Some(trusted), std::env::var("PATHEXT").ok())
        .ok()
        .map(|resolved| resolved.path)
}
