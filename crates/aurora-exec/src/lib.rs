//! Running an agent's process on this machine: building the command
//! ([`spawn`]), starting it contained and killing its tree ([`platform`]),
//! capturing its output ([`capture`]) and the git working copy it runs in
//! ([`git`]), behind the provider interface of [`vcs`]. Shared by the server's runner and a remote worker, so nothing
//! here knows about the store, runs or events.

pub mod build;
pub mod capture;
pub mod fsio;
pub mod git;
#[cfg_attr(windows, path = "platform/windows.rs")]
#[cfg_attr(not(windows), path = "platform/other.rs")]
pub mod platform;
pub mod spawn;
pub mod vcs;

use std::path::PathBuf;

/// A command file found by [`platform::resolve_command`].
pub struct Resolved {
    pub path: PathBuf,
    /// A `.cmd` / `.bat` file, run through `cmd.exe`.
    pub shim: bool,
}

/// What the system says is at a pid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inspect {
    /// No such process (or it has exited).
    Gone,
    /// A running process and when it was created: Windows, the 100 ns FILETIME;
    /// Linux, clock ticks since boot. Only ever compared with a value taken the
    /// same way.
    Alive(i64),
    /// The system would not say (no permission, or no way to ask).
    Unreadable,
}

/// `/proc/<pid>/stat` to the process state letter and its start time (field
/// 22, clock ticks since boot). The command name is in parentheses and may
/// contain spaces and parentheses itself, so fields are counted after the
/// *last* closing one. Pure, so it is tested on every platform even though
/// only Linux reads such a file.
pub fn parse_proc_stat(text: &str) -> Option<(char, u64)> {
    let after = &text[text.rfind(')')? + 1..];
    let mut fields = after.split_whitespace();
    let state = fields.next()?.chars().next()?;
    // `after` starts at field 3 (state); starttime is field 22.
    let start = fields.nth(22 - 3 - 1)?.parse().ok()?;
    Some((state, start))
}
