//! systemd: a unit file in `/etc/systemd/system`, enabled so it starts at boot.

use std::path::PathBuf;
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};

use super::{Plan, RunConfig, render_unit};

fn unit_path(name: &str) -> PathBuf {
    PathBuf::from("/etc/systemd/system").join(format!("{name}.service"))
}

fn systemctl(args: &[&str]) -> Result<()> {
    let status = Command::new("systemctl")
        .args(args)
        .status()
        .context("running systemctl (is this a systemd system?)")?;
    if !status.success() {
        bail!("`systemctl {}` failed: {status}", args.join(" "));
    }
    Ok(())
}

pub fn install(plan: &Plan<'_>) -> Result<String> {
    let name = &plan.install.name;
    let path = unit_path(name);
    if path.exists() {
        bail!(
            "{} already exists; run `aurora service uninstall --name {name}` first",
            path.display()
        );
    }
    let unit = render_unit(
        name,
        &plan.exe,
        &plan.args,
        &plan.cwd,
        plan.install.user.as_deref(),
    );
    aurora_store::fsio::write_atomic(&path, unit.as_bytes()).with_context(|| {
        format!(
            "writing {} (installing a service needs root)",
            path.display()
        )
    })?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", &format!("{name}.service")])?;
    if plan.install.now {
        systemctl(&["start", &format!("{name}.service")])?;
    }
    Ok(format!(
        "installed {}; it starts at boot{} and restarts after a failure (at most {} times in {} minutes). \
         Why it stopped: journalctl -u {name}",
        path.display(),
        if plan.install.now {
            " and is running now"
        } else {
            ""
        },
        super::RESTART_LIMIT,
        super::RESTART_WINDOW_SECS / 60,
    ))
}

pub fn uninstall(name: &str) -> Result<String> {
    let path = unit_path(name);
    if !path.exists() {
        bail!("{} does not exist: nothing to remove", path.display());
    }
    let unit = format!("{name}.service");
    // Stopping is part of removing; a unit that was never started is fine.
    if let Err(err) = systemctl(&["disable", "--now", &unit]) {
        eprintln!("aurora: {err:#}");
    }
    std::fs::remove_file(&path)
        .with_context(|| format!("removing {} (needs root)", path.display()))?;
    systemctl(&["daemon-reload"])?;
    Ok(format!("removed {}", path.display()))
}

/// systemd runs the plain server; there is no wrapper to start.
pub fn run(_run: RunConfig) -> ExitCode {
    eprintln!("aurora: `service run` is only used by the Windows service manager");
    ExitCode::FAILURE
}
