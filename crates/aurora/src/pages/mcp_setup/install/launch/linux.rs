use std::io;
use std::path::Path;

use tokio::process::Command;

pub(super) fn open(executable: &Path, directory: &Path) -> io::Result<()> {
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return Err(io::ErrorKind::NotConnected.into());
    }
    for (terminal, execute) in [
        ("x-terminal-emulator", "-e"),
        ("gnome-terminal", "--"),
        ("konsole", "-e"),
        ("xterm", "-e"),
    ] {
        if let Some(path) = super::executable(terminal)
            && Command::new(path)
                .arg(execute)
                .arg(executable)
                .current_dir(directory)
                .spawn()
                .is_ok()
        {
            return Ok(());
        }
    }
    Err(io::ErrorKind::NotFound.into())
}
