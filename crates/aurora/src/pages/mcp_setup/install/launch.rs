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
    let (command, name) = match client {
        Client::Codex => ("codex", "Codex"),
        Client::Claude => ("claude", "Claude Code"),
    };
    let path = executable(command)
        .ok_or_else(|| format!("{name} was not found on the server account’s PATH."))?;
    let directory = std::env::home_dir()
        .filter(|dir| dir.is_dir())
        .ok_or_else(|| "The account running Aurora has no accessible home folder.".to_string())?;
    platform::open(&path, &directory).map_err(|_| format!("Could not open a terminal for {name}."))
}

fn executable(command: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let trusted =
        std::env::join_paths(std::env::split_paths(&path).filter(|dir| dir.is_absolute())).ok()?;
    crate::runner::resolve_command(command, Some(trusted), std::env::var("PATHEXT").ok())
        .ok()
        .map(|resolved| resolved.path)
}
