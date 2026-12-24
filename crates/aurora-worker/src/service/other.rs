//! Linux and macOS: no Scheduled Task. The commands say so.

/// `aurora-worker setup | install | uninstall | status` here.
pub fn run_command(command: &str, _args: &[String]) -> Result<(), String> {
    Err(format!(
        "`aurora-worker {command}` is not supported here: it manages a Windows Scheduled \
         Task. On Linux or macOS start `aurora-worker run` with the system's own service \
         manager (for example a systemd user unit or launchd)."
    ))
}
