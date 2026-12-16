use std::io;
use std::path::Path;

use tokio::process::Command;
use windows_sys::Win32::System::Threading::CREATE_NEW_CONSOLE;

pub(super) fn open(executable: &Path, directory: &Path) -> io::Result<()> {
    Command::new(executable)
        .current_dir(directory)
        .creation_flags(CREATE_NEW_CONSOLE)
        .spawn()
        .map(drop)
}
