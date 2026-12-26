use std::io;
use std::path::Path;

use tokio::process::Command;
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

/// Through `start`, not by a plain spawn with a new console: a child gets the
/// server's own output handles, and a server that writes to a log file would
/// leave the program without a terminal. `start` gives it those of the window.
pub(super) fn open(executable: &Path, directory: &Path) -> io::Result<()> {
    Command::new("cmd.exe")
        .raw_arg(format!(
            "/d /c start \"Aurora\" \"{}\"",
            executable.display()
        ))
        .current_dir(directory)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map(drop)
}
