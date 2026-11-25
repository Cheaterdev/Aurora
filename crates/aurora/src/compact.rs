//! `aurora compact`: rewrites the data file without its free pages.
//!
//! Deleting rows (retention, purged request ids) leaves free pages inside the
//! file; SQLite reuses them but never gives them back. `VACUUM` does. It runs
//! with the server stopped: the command claims the `.running` marker the way a
//! server does, opens the store (which refuses a database that fails its
//! integrity check) and compacts. SQLite builds the new file beside the old and
//! swaps it in one transaction, so a crash leaves the old or the new file.

use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use aurora_store::{OpenOptions, Store};

use crate::config::CompactConfig;
use crate::passwd::Claim;

pub async fn run(config: &CompactConfig) -> ExitCode {
    match compact(config).await {
        Ok((before, after)) => {
            println!(
                "Compacted {}: {} -> {} bytes ({} bytes returned).",
                config.db_path.display(),
                before,
                after,
                before.saturating_sub(after)
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("aurora: {err:#}");
            ExitCode::FAILURE
        }
    }
}

/// Sizes of the database and its WAL before and after.
pub async fn compact(config: &CompactConfig) -> Result<(u64, u64)> {
    let db_path = &config.db_path;
    if !db_path.is_file() {
        bail!("cannot open {}: no such database file", db_path.display());
    }
    let claim = Claim::take(db_path)?;
    let options = OpenOptions {
        allow_unsafe_location: config.allow_unsafe_location,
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
    let outcome = store.compact().await;
    // Closing removes the marker; a failed close leaves it, as for a server.
    store.close().await;
    outcome.context("compacting the database")
}
