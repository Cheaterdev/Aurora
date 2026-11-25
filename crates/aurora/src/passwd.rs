//! `aurora reset-password`: sets a new password for a user straight in the
//! data file, for an owner who forgot theirs or a server with no usable owner.
//!
//! It runs on the server machine with the server stopped. It claims the
//! `.running` marker the way a server does (so it refuses while one is running,
//! and a server started meanwhile sees a marker and runs the full integrity
//! check), then opens the store, which refuses a database that fails its
//! integrity check, and writes the new hash, the end of the user's sessions and
//! the event in one transaction.

use std::io::{BufRead, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use aurora_store::auth::{self, PasswordReset};
use aurora_store::{OpenOptions, Store, StoreError, marker_path, now_millis};

use crate::config::ResetConfig;

#[cfg_attr(windows, path = "passwd/echo_windows.rs")]
#[cfg_attr(not(windows), path = "passwd/echo_other.rs")]
mod echo;

pub async fn run(config: &ResetConfig) -> ExitCode {
    match run_inner(config).await {
        Ok(done) => {
            println!(
                "Password set for {}. {} session(s) ended. API keys are unchanged.",
                done.user.name, done.sessions_ended
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("aurora: {err:#}");
            ExitCode::FAILURE
        }
    }
}

async fn run_inner(config: &ResetConfig) -> Result<PasswordReset> {
    let password = if config.password_stdin {
        read_stdin_password()?
    } else {
        prompt_password()?
    };
    reset(
        &config.db_path,
        &config.user,
        &password,
        config.allow_unsafe_location,
    )
    .await
}

/// The whole operation, separate from reading the password so tests can drive it.
pub async fn reset(
    db_path: &Path,
    user: &str,
    password: &str,
    allow_unsafe_location: bool,
) -> Result<PasswordReset> {
    let hash = {
        let password = password.to_owned();
        tokio::task::spawn_blocking(move || auth::hash_password(&password))
            .await
            .context("hashing the password")??
    };
    // Without this, opening would create an empty database at a mistyped path.
    if !db_path.is_file() {
        bail!("cannot open {}: no such database file", db_path.display());
    }
    let claim = Claim::take(db_path)?;
    let options = OpenOptions {
        allow_unsafe_location,
        marker_claimed: true,
        ..OpenOptions::default()
    };
    let store = match Store::open_with(db_path, &options) {
        Ok(store) => store,
        Err(err) => {
            claim.release();
            return Err(err).with_context(|| format!("opening {}", db_path.display()));
        }
    };
    let name = user.to_owned();
    let outcome = store
        .write(move |tx| auth::reset_password(tx, now_millis(), &name, &hash))
        .await;
    // Closing removes the marker; a failed close leaves it, as for a server.
    store.close().await;
    outcome.map_err(|err| match err {
        StoreError::Rejected(rejection) => anyhow::anyhow!("{rejection}; nothing was changed"),
        other => anyhow::Error::new(other).context("resetting the password"),
    })
}

/// The `.running` marker, created exclusively so two of these (or this and a
/// server) cannot both hold the data file.
pub(crate) struct Claim {
    marker: PathBuf,
}

impl Claim {
    pub(crate) fn take(db_path: &Path) -> Result<Claim> {
        let marker = marker_path(db_path);
        let created = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&marker);
        match created {
            Ok(mut file) => {
                let _ = writeln!(file, "pid {} offline command", std::process::id());
                let _ = file.sync_all();
                Ok(Claim { marker })
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => bail!(
                "{} exists, so a server is holding {} or stopped without closing it.\n\
                 Stop the server and try again. If it crashed, start it once and stop it \
                 normally (that runs the full integrity check and clears the marker).",
                marker.display(),
                db_path.display()
            ),
            Err(err) => Err(err).with_context(|| format!("cannot create {}", marker.display())),
        }
    }

    /// For a failed open, which leaves a marker it did not create in place.
    pub(crate) fn release(self) {
        let _ = std::fs::remove_file(&self.marker);
    }
}

fn read_stdin_password() -> Result<String> {
    let mut line = String::new();
    let read = std::io::stdin()
        .lock()
        .read_line(&mut line)
        .context("reading the password from standard input")?;
    if read == 0 {
        bail!("no password on standard input");
    }
    Ok(strip_newline(line))
}

fn prompt_password() -> Result<String> {
    let first = prompt("New password: ")?;
    let again = prompt("New password again: ")?;
    if first != again {
        bail!("the two passwords differ; nothing was changed");
    }
    Ok(first)
}

fn prompt(text: &str) -> Result<String> {
    let guard = echo::EchoOff::new()
        .context("standard input is not a terminal that can hide typing; use --password-stdin")?;
    print!("{text}");
    std::io::stdout().flush().ok();
    let mut line = String::new();
    let read = std::io::stdin().lock().read_line(&mut line);
    drop(guard);
    println!();
    if read.context("reading the password")? == 0 {
        bail!("no password entered");
    }
    Ok(strip_newline(line))
}

fn strip_newline(mut line: String) -> String {
    while line.ends_with(['\n', '\r']) {
        line.pop();
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_line_ending_is_removed() {
        assert_eq!(strip_newline("  a b \r\n".into()), "  a b ");
        assert_eq!(strip_newline("x".into()), "x");
    }
}
