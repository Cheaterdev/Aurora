use std::io;
use std::path::Path;

use tokio::process::Command;

const SCRIPT: &str = r#"
on run argv
    set shellCommand to "cd " & quoted form of (item 1 of argv) & " && exec " & quoted form of (item 2 of argv)
    tell application "Terminal"
        activate
        do script shellCommand
    end tell
end run
"#;

pub(super) fn open(executable: &Path, directory: &Path) -> io::Result<()> {
    Command::new("/usr/bin/osascript")
        .args(["-e", SCRIPT])
        .arg(directory)
        .arg(executable)
        .spawn()
        .map(drop)
}
